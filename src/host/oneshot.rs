//! The `--oneshot` host: one turn on the runtime, printed, and out.
//!
//! The answer a plain run prints is the last text block the model wrote, the one after its last
//! tool call, which is what `claude -p` and `codex exec` print of theirs; `--format json` prints
//! the whole turn as one object instead. Everything else is a log on stderr: `-v` shows the run's
//! signposts.

pub(crate) mod interrupt;

use std::future::Future;

use meka_base::{
    config::{OutputFormat, ResolvedConfig, SessionResume},
    conversation::{ContentBlock, PromptRetention, Role, StopReason},
    error::MekaError,
    frontend::{NoticeLevel, NoticeView},
    permission::Permission,
    sandbox::{SandboxState, WarnContext},
    task::BackgroundTask,
    turn::{CancelReason, TurnStatus, TurnUsage},
};
use tokio::time::Instant;

use self::interrupt::{Interruption, Interruptions};
use super::terminal::{
    BACKGROUND_EXIT_GRACE, Escalation, INTERRUPT_DRAIN_GRACE, SIGNALED_EXIT_BOUND,
    background_cancellation_notice, escalation_for,
};
use crate::runtime::{
    event::{
        Event, Notice, NoticeKind, PartDelta, PartEvent, Row, Snapshot, TurnClosing, TurnEvent,
        Unasked,
    },
    handle::{NewTurn, SessionHandle, TurnInput, TurnOrigin, Undelivered},
    observer::{Observer, Subscription},
    process::{
        NewSession, OpenOptions, Opened, Runtime, RuntimeSettings, RuntimeSetup, Serves, WriteRow,
    },
    prompt::ClientAnswers,
};

/// Where the lines a plain run's turn says went before the run moved onto the runtime, which they
/// keep, so a filter on a target still finds them.
const TURN_TARGET: &str = "meka::host::oneshot::frontend";

/// What the run asks, read off the configuration before the runtime takes it.
#[derive(Clone)]
pub(crate) struct Asked {
    json: bool,
    resume: Option<SessionResume>,
    level: Option<Permission>,
    profile: Option<String>,
    project: Option<String>,
    roots: Vec<std::path::PathBuf>,
    readable_roots: Vec<std::path::PathBuf>,
    /// What a new session starts at.
    permission: Permission,
    approvals: bool,
    background: bool,
    announce_resume: bool,
}

/// What a one-shot process opens its runtime with, and what its run asks: it serves nothing on its
/// own, never lets its session go for idleness, holds an MCP client only for a server configured,
/// tells the model the run ends with its answer, and gives a run it stops at the end the grace the
/// screen gives one.
pub(crate) fn setup(config: ResolvedConfig) -> (RuntimeSetup, Asked) {
    let request = &config.request;
    let asked = Asked {
        json: request.output_format == OutputFormat::Json,
        resume: request.session_resume.clone(),
        level: request.requested_permission,
        profile: request.requested_profile.clone(),
        project: request.requested_project.clone(),
        roots: request.additional_workspace_directories.clone(),
        readable_roots: request.additional_readable_directories.clone(),
        permission: config.permission,
        approvals: config.approvals,
        background: config.background.enabled,
        announce_resume: config.show_session_id_on_resume,
    };
    let setup = RuntimeSetup {
        config,
        clock: meka_base::clock::Clock::system(),
        serves: Serves::Nothing,
        settings: RuntimeSettings {
            idle_release: None,
            delete_when_idle: false,
            max_concurrent_turns: None,
            // Read by turns the process opens on items, and a one-shot opens none.
            inbox_retry_ceiling: BACKGROUND_EXIT_GRACE,
            // Its one observer is attached for the whole run; nobody comes back.
            reattach_grace: BACKGROUND_EXIT_GRACE,
            shutdown_grace: BACKGROUND_EXIT_GRACE,
            replay_events: 0,
            default_directory: None,
        },
        serving: None,
        item_error_text: None,
        item_reason_text: None,
        one_shot: true,
        mcp_without_servers: false,
        #[cfg(test)]
        providers: None,
        #[cfg(test)]
        tools: Vec::new(),
    };
    (setup, asked)
}

/// How the run leaves: what the process answers with, and whether the runtime is shut down first.
struct Leaving {
    result: anyhow::Result<()>,
    /// The ladder's last press, or a signal's bound overrun: the process leaves where it stands.
    now: bool,
}

impl Leaving {
    /// An interrupted run that leaves where it stands.
    fn now() -> Self {
        Self {
            result: Err(MekaError::Interrupted.into()),
            now: true,
        }
    }
}

fn signal_overrun() {
    tracing::warn!(
        "the run did not leave within {bound} of the signal; exiting",
        bound = meka_base::text::format_duration_words(SIGNALED_EXIT_BOUND)
    );
}

/// Run the one turn of `--oneshot` on `opened`'s runtime, opening on `opening`, print it, and shut
/// the runtime down: the whole way to the process's exit, hearing Ctrl+C and a signal throughout.
pub(crate) async fn run(
    opened: Opened,
    asked: Asked,
    opening: ContentBlock,
    interruptions: Interruptions,
) -> anyhow::Result<()> {
    let Opened {
        runtime, sandbox, ..
    } = opened;
    let mut run = Run {
        runtime,
        asked,
        session: None,
        held: false,
        interruptions,
        ladder: Ladder::default(),
        signal_bound: None,
        pressed_idle: false,
        after: None,
    };
    let leaving = match run.go(&sandbox, opening).await {
        Ok(leaving) => leaving,
        Err(error) => run.let_go(Err(error)).await,
    };
    if leaving.now {
        return leaving.result;
    }
    let mut shutdown = std::pin::pin!(run.runtime.clone().shutdown());
    loop {
        match run.race(shutdown.as_mut()).await {
            Raced::Done(_) => break,
            Raced::Interrupted => {}
            Raced::Leave(leaving) => return leaving.result,
        }
    }
    match leaving.result {
        // A signal during the shutdown told the run to leave too.
        Ok(()) if run.signal_bound.is_some() => Err(MekaError::Interrupted.into()),
        result => result,
    }
}

/// What a run holds as it goes.
struct Run {
    runtime: Runtime,
    asked: Asked,
    session: Option<SessionHandle>,
    /// Whether the run holds its session: from then on every way out lets it go.
    held: bool,
    interruptions: Interruptions,
    ladder: Ladder,
    /// When a hangup or a termination arrived, the run leaves by this however far it got.
    signal_bound: Option<Instant>,
    /// A press found no turn: a wait at exit after it ends at once, as one it lands in does.
    pressed_idle: bool,
    /// What the session tells once its turn has ended, which a plain run goes on saying.
    after: Option<Subscription>,
}

/// What a wait raced against the outside ended with.
enum Raced<T> {
    Done(T),
    /// A press or a signal was heard, and the run goes on.
    Interrupted,
    /// The run leaves now.
    Leave(Leaving),
}

impl Run {
    async fn go(
        &mut self,
        sandbox: &SandboxState,
        opening: ContentBlock,
    ) -> anyhow::Result<Leaving> {
        let asked = &self.asked;
        // Ahead of every side effect: a run refused for an empty prompt opens no session.
        let input = TurnInput::sent(vec![opening], Vec::new())?;
        let launch_directory = meka_base::workspace::launch_directory()?;
        // A pick needs the screen; a scripted run has to say which session it means.
        if asked.resume == Some(SessionResume::Pick) {
            anyhow::bail!("`--oneshot` cannot pick a session; name one with `-r <SESSION>`");
        }
        let project = asked.project.as_deref();
        if project == Some("") {
            anyhow::bail!("`--project` needs a project name; leave it out for a session on none");
        }
        // `-r` names the session and `--project` moves it; with `-c` the project chose it.
        let resumed = match &asked.resume {
            Some(SessionResume::Id(prefix)) => Some((self.runtime.resolve(prefix).await?, true)),
            Some(SessionResume::Last) => self
                .runtime
                .catalog()
                .latest(project)
                .await?
                .map(|id| (id, false)),
            _ => None,
        };
        let session = match resumed {
            Some((id, named)) => self.runtime.session_with(id, OpenOptions {
                level: asked.level,
                profile: asked.profile.clone(),
                project: asked.project.clone().filter(|_| named),
                workspace: None,
                fallback_directory: Some(launch_directory),
                roots: Some(asked.roots.clone()),
                run_roots: Vec::new(),
                readable_roots: Some(asked.readable_roots.clone()),
                answers: Some(ClientAnswers::default()),
            }),
            None => {
                self.runtime
                    .create(NewSession {
                        level: asked.permission,
                        approvals: asked.approvals,
                        profile: asked.profile.clone(),
                        project: asked.project.clone(),
                        directory: launch_directory,
                        roots: asked.roots.clone(),
                        run_roots: Vec::new(),
                        readable_roots: asked.readable_roots.clone(),
                        answers: ClientAnswers::default(),
                        write_row: WriteRow::AtFirstTurn,
                        token_id: None,
                    })
                    .await?
            }
        };
        self.session = Some(session.clone());
        // Never behind: nothing a run prints can be read again, so a gap would cost it its answer,
        // and a session streams a round's deltas faster than any reader is sure to take them.
        let mut subscription = session
            .attach(Observer {
                misses_nothing: true,
                ..Observer::default()
            })
            .await?;
        self.held = true;
        let attached = subscription.next().await;
        let Some(Event::Attached(snapshot)) = attached.as_ref().map(|published| &*published.event)
        else {
            anyhow::bail!("the session closed as the run attached to it");
        };
        let snapshot = Snapshot::clone(snapshot);
        if let Some(id) = resumed.map(|(id, _)| id)
            && self.asked.announce_resume
        {
            tracing::info!("resuming session {id}");
        }
        // Once the session is held, whose lock is what spares it.
        self.runtime.sweep_expired().await?;
        self.warn_as_it_starts(sandbox, &snapshot);
        self.interruptions.listen();
        // Raced as every wait of the run is: a press during the admission stops the turn admitted.
        let mut start = std::pin::pin!(session.start(NewTurn {
            input,
            origin: TurnOrigin::Person,
            if_unanswered: PromptRetention::Keep,
            held: true,
        }));
        let turn_id = loop {
            match self.race(start.as_mut()).await {
                Raced::Done(admitted) => break admitted?.turn_id,
                Raced::Interrupted => {}
                Raced::Leave(leaving) => return Ok(leaving),
            }
        };
        let mut told = Told::new(
            self.asked.json,
            snapshot.session.row.is_some(),
            snapshot.session.settings.profile.clone(),
        );
        let closing = loop {
            let event = match self.race(subscription.next()).await {
                Raced::Done(Some(published)) => published.event,
                Raced::Done(None) => anyhow::bail!("the session closed before its turn ended"),
                Raced::Interrupted => continue,
                Raced::Leave(leaving) => return Ok(leaving),
            };
            match &*event {
                Event::Turn(TurnEvent::Ended(closing)) if closing.turn_id == turn_id => {
                    break closing.clone();
                }
                Event::Closed(_) => anyhow::bail!("the session closed before its turn ended"),
                event => told.take(event),
            }
        };
        if !self.asked.json {
            self.after = Some(subscription);
        }
        self.finish(&session, told, closing).await
    }

    /// Print the turn, wait for the work it left running, and let the session go.
    async fn finish(
        &mut self,
        session: &SessionHandle,
        told: Told,
        closing: TurnClosing,
    ) -> anyhow::Result<Leaving> {
        told.lost()?;
        let ending = &closing.ending;
        let interrupted = ending.status == TurnStatus::Canceled;
        let turn_error = match ending.status {
            TurnStatus::Succeeded => None,
            TurnStatus::Canceled => {
                tracing::warn!("interrupted");
                Some(MekaError::Interrupted)
            }
            TurnStatus::Failed => Some(closing.failure.as_deref().cloned().unwrap_or_else(|| {
                MekaError::Internal("the turn failed without saying why".to_string())
            })),
        };
        // The answer and the report go out for a turn that ended, an interrupt included; a failed
        // turn is told on stderr and by the exit code alone, since an answer beside it would read
        // as one. A stdout that would not take them is the run's error once the rest is done.
        let mut write_error = None;
        if turn_error.is_none() || interrupted {
            let stop_reason =
                (!interrupted).then(|| ending.stop_reason.unwrap_or(StopReason::Unknown));
            let written = if self.asked.json {
                let report = told.report(session.id(), &closing, stop_reason);
                write_stdout(&serde_json::to_string(&report)?, "the report")
            } else {
                told.print_answer(stop_reason)
            };
            write_error = written.err();
        }
        let mut wait_interrupted = false;
        // The run exits with the turn, so it waits for what the turn sent to the background: the
        // outcome has no later turn to arrive in. Not after a stop, which means the run is over.
        let hands_back = self.asked.background && !interrupted && session.id().is_some();
        let outstanding = session.live().tasks_running;
        if hands_back && outstanding > 0 {
            tracing::info!(
                "waiting for {outstanding} background task(s) before exiting; a one-shot run has \
                 no later turn to report them in"
            );
            let mut live = session.watch_live();
            let all_ended = async move {
                if let Err(error) = live.wait_for(|live| live.tasks_running == 0).await {
                    tracing::debug!("the session went as its tasks were waited for: {error}");
                }
            };
            let waited = if std::mem::take(&mut self.pressed_idle) {
                Raced::Interrupted
            } else {
                self.race(all_ended).await
            };
            match waited {
                Raced::Done(()) => {}
                Raced::Interrupted => {
                    if self.signal_bound.is_none() {
                        tracing::warn!("stopped waiting for background tasks");
                        wait_interrupted = true;
                    }
                }
                Raced::Leave(leaving) => return Ok(leaving),
            }
        }
        let undelivered = if hands_back {
            Undelivered::HandBack
        } else {
            Undelivered::Stay
        };
        let stopping = session.live().tasks_running;
        let leaving_line = || {
            if let Some(id) = session.id() {
                tracing::info!("leaving session {id}");
            }
        };
        if stopping > 0 {
            leaving_line();
            // A warning, not a signpost: the tasks are stopped short and their results are not
            // coming.
            tracing::warn!(
                "stopping {tasks}",
                tasks = meka_base::text::counted(
                    stopping as u64,
                    "background task",
                    "background tasks"
                )
            );
        }
        let mut release = std::pin::pin!(session.release(undelivered));
        let released = loop {
            match self.race(release.as_mut()).await {
                Raced::Done(released) => break released?,
                Raced::Interrupted => continue,
                Raced::Leave(leaving) => return Ok(leaving),
            }
        };
        if !released.outcomes.is_empty() {
            // Printed rather than delivered as a turn: the answer has been given and the process
            // is on its way out, so this is for the person reading the output.
            meka_base::streams::write_stderr(render_outcomes(&released.outcomes));
        }
        if stopping == 0 {
            leaving_line();
        }
        if released.runs_given_up > 0 {
            tracing::warn!(
                "background tasks did not stop in time; their rows are swept on the next open"
            );
        }
        let result = match (turn_error, write_error) {
            (Some(error), _) => Err(error.into()),
            (None, Some(error)) => Err(error),
            // A press that ended the wait, or a signal at any point, told the run to leave.
            (None, None) if wait_interrupted || self.signal_bound.is_some() => {
                Err(MekaError::Interrupted.into())
            }
            (None, None) => Ok(()),
        };
        Ok(Leaving { result, now: false })
    }

    /// Let the session go on a way out that is not the turn's own, as the run's end lets it go,
    /// its outcomes left for its next turn, once the run holds it; and leave with `result`.
    async fn let_go(&mut self, result: anyhow::Result<()>) -> Leaving {
        if let Some(session) = self.session.clone().filter(|_| self.held) {
            if let Some(id) = session.id() {
                tracing::info!("leaving session {id}");
            }
            let mut release = std::pin::pin!(session.release(Undelivered::Stay));
            loop {
                match self.race(release.as_mut()).await {
                    Raced::Done(Ok(_)) => break,
                    Raced::Done(Err(error)) => {
                        tracing::debug!("the session went as it was let go: {error}");
                        break;
                    }
                    Raced::Interrupted => {}
                    Raced::Leave(leaving) => return leaving,
                }
            }
        }
        Leaving { result, now: false }
    }

    /// The warnings a run gives as its session starts: the sandbox's, and approvals nobody can
    /// answer, at the level and with the switch the session starts at.
    fn warn_as_it_starts(&self, sandbox: &SandboxState, snapshot: &Snapshot) {
        meka_base::sandbox::warn_if_sandbox_issues(sandbox, WarnContext::Startup);
        let settings = &snapshot.session.settings;
        if settings.level == Permission::Read {
            meka_base::sandbox::warn_if_sandbox_issues(sandbox, WarnContext::InitialReadLevel);
        }
        if settings.approvals && settings.level != Permission::Unrestricted {
            tracing::warn!(
                "approvals are on but a one-shot run cannot prompt, so every call above the level \
                 is refused; run at the `--permission` it needs"
            );
        }
    }

    /// Wait for `future`, hearing Ctrl+C and a signal first, leaving at the signal's bound, and
    /// in a plain run saying what the session tells after its turn.
    async fn race<T>(&mut self, future: impl Future<Output = T>) -> Raced<T> {
        let mut future = std::pin::pin!(future);
        loop {
            let bound = self.signal_bound;
            tokio::select! {
                biased;
                heard = self.interruptions.next() => return self.hear(heard).await,
                () = until(bound), if bound.is_some() => {
                    signal_overrun();
                    return Raced::Leave(Leaving::now());
                }
                output = &mut future => return Raced::Done(output),
                Some(event) = told_after(&mut self.after) => {
                    if let Event::Notice(notice) = &*event {
                        say_notice(notice.level, &notice_text(notice, false));
                    }
                }
            }
        }
    }

    /// What a press or a signal asks of the runtime, said as it is asked.
    async fn hear<T>(&mut self, heard: Interruption) -> Raced<T> {
        let Some(session) = self.session.clone() else {
            return Raced::Interrupted;
        };
        if heard == Interruption::Signal {
            if self.signal_bound.is_none() {
                self.signal_bound = Some(Instant::now() + SIGNALED_EXIT_BOUND);
            }
            stop(&session, CancelReason::ServerShutdown).await;
            return Raced::Interrupted;
        }
        let found = stop(&session, CancelReason::Client).await;
        self.pressed_idle |= !found;
        match self.ladder.press(found) {
            Escalation::CancelTurn => {}
            Escalation::CancelBackgroundTasks => {
                match self.runtime.stop_every_background_task().await {
                    Ok(stopped) => {
                        if let Some(notice) = background_cancellation_notice(stopped) {
                            tracing::warn!("{line}", line = meka_base::text::as_log_line(&notice));
                        }
                    }
                    Err(error) => tracing::warn!("failed to stop the background tasks: {error}"),
                }
            }
            Escalation::Leave => {
                tracing::warn!("{line}", line = meka_base::text::as_log_line("Interrupted"));
                // The background tasks get their moment to unwind and the turn none: a third press
                // is for a turn that ignores its stop.
                let mut live = session.watch_live();
                let unwound = live.wait_for(|live| live.tasks_running == 0);
                if tokio::time::timeout(INTERRUPT_DRAIN_GRACE, unwound)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        target: "meka::host::terminal",
                        "background tasks did not unwind within {INTERRUPT_DRAIN_GRACE:?}; exiting \
                         anyway"
                    );
                }
                return Raced::Leave(Leaving::now());
            }
        }
        Raced::Interrupted
    }
}

/// Stop the turn `session` runs, if any: whether one ran.
async fn stop(session: &SessionHandle, reason: CancelReason) -> bool {
    match session.stop(None, reason).await {
        Ok(stopped) => stopped.turn.is_some(),
        Err(error) => {
            tracing::debug!("the stop found no session to ask: {error}");
            false
        }
    }
}

/// The next event the session tells once its turn has ended; never, in a run that says none.
async fn told_after(after: &mut Option<Subscription>) -> Option<std::sync::Arc<Event>> {
    match after {
        Some(after) => after.next().await.map(|published| published.event),
        None => std::future::pending().await,
    }
}

/// Until `deadline`; never, without one.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The ladder of Ctrl+C: what the nth press means, counted per turn. A ladder a turn started ends
/// with the turn: the next press that finds none starts a new one instead of being its next rung.
#[derive(Default)]
struct Ladder {
    presses: usize,
    had_turn: bool,
}

impl Ladder {
    /// Count a press that found a turn running, or none.
    fn press(&mut self, found_turn: bool) -> Escalation {
        if !found_turn && std::mem::take(&mut self.had_turn) {
            self.presses = 0;
        }
        self.had_turn |= found_turn;
        self.presses += 1;
        escalation_for(self.presses)
    }
}

/// `render_outcomes` from the tools' crate, until the background report's wording moves to the
/// runtime.
fn render_outcomes(outcomes: &[BackgroundTask]) -> String {
    meka_tools::background::render_outcomes(outcomes)
}

/// What the turn has told so far, folded for the answer, the report and the run's log.
struct Told {
    json: bool,
    /// Whether the session's row was announced: one this run creates is said as it is.
    announced: bool,
    profile: String,
    answer: Answer,
    text: String,
    /// Set by a tool call, a message appended or a compaction, so the next round's text starts a
    /// paragraph rather than running on from the sentence before.
    round_boundary: bool,
    tool_calls: Vec<ToolCallReport>,
    notices: Vec<NoticeView>,
    compactions: Vec<crate::view::CompactionView>,
    /// The subscription fell behind and was not handed some of the turn's events.
    lost: bool,
}

/// The turn's text blocks as they arrive, kept to the last one with words in it.
#[derive(Default)]
struct Answer {
    /// The block being written: every delta since the last tool call or appended message.
    current: String,
    /// The last block that ended with words in it, for a turn whose final block has none.
    settled: String,
    /// Whether the latest reply answered nothing: no words and no call.
    answered_nothing: bool,
}

impl Answer {
    fn boundary(&mut self) {
        if self.current.trim().is_empty() {
            self.current.clear();
        } else {
            self.settled = std::mem::take(&mut self.current);
        }
    }

    fn last_block(&self) -> &str {
        if self.current.trim().is_empty() {
            &self.settled
        } else {
            &self.current
        }
    }
}

impl Told {
    /// What a turn tells, on a session whose row was `announced` already, on `profile`.
    fn new(json: bool, announced: bool, profile: String) -> Self {
        Self {
            json,
            announced,
            profile,
            answer: Answer::default(),
            text: String::new(),
            round_boundary: false,
            tool_calls: Vec::new(),
            notices: Vec::new(),
            compactions: Vec::new(),
            lost: false,
        }
    }

    fn boundary(&mut self) {
        self.round_boundary = true;
        self.answer.boundary();
    }

    fn take(&mut self, event: &Event) {
        match event {
            Event::Session(record) => {
                self.profile.clone_from(&record.settings.profile);
                if let Some(id) = record.id()
                    && !std::mem::replace(&mut self.announced, true)
                    && !self.json
                {
                    tracing::info!(target: TURN_TARGET, "created session {id}");
                }
            }
            Event::Part(PartEvent::Delta {
                delta: PartDelta::Text(delta),
                ..
            }) => {
                if std::mem::take(&mut self.round_boundary) && !self.text.is_empty() {
                    self.text.push_str("\n\n");
                }
                self.text.push_str(delta);
                self.answer.current.push_str(delta);
                self.answer.answered_nothing = false;
            }
            Event::Part(PartEvent::Completed { block, .. }) => match &**block {
                ContentBlock::ToolUse {
                    name,
                    input,
                    unparsed,
                    id,
                    ..
                } => {
                    if !self.json {
                        tracing::info!(target: TURN_TARGET, "calling tool '{name}'");
                    }
                    self.boundary();
                    self.answer.answered_nothing = false;
                    self.tool_calls.push(ToolCallReport {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        unparsed: unparsed.clone(),
                        is_error: false,
                    });
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => {
                    if let Some(call) = self
                        .tool_calls
                        .iter_mut()
                        .find(|call| call.id == *tool_use_id)
                    {
                        call.is_error = *is_error;
                    }
                }
                _ => {}
            },
            Event::Recorded(recorded) => match &recorded.row {
                Row::Message { body, .. } if body.role == Role::User => self.boundary(),
                Row::Message {
                    body,
                    reply: Some(reply),
                } if reply.cut.is_none() => self.answer.answered_nothing = body.holds_no_answer(),
                Row::Compaction { record, generation } => {
                    if !self.json {
                        tracing::info!(target: TURN_TARGET, "{note}", note = record.note());
                    }
                    self.boundary();
                    self.compactions
                        .push(crate::view::CompactionView::new(record, *generation));
                }
                _ => {}
            },
            Event::Notice(notice) => {
                let text = notice_text(notice, self.json);
                if self.json {
                    self.notices.push(
                        match notice.level {
                            NoticeLevel::Warn => meka_base::frontend::Notice::warn(text),
                            NoticeLevel::Info => meka_base::frontend::Notice::info(text),
                        }
                        .into(),
                    );
                } else {
                    say_notice(notice.level, &text);
                }
            }
            Event::Gap { .. } => self.lost = true,
            _ => {}
        }
    }

    /// Refused when the subscription fell behind: the answer and the report would miss part of
    /// the turn.
    fn lost(&self) -> anyhow::Result<()> {
        if self.lost {
            anyhow::bail!("the run fell behind its turn's events and lost part of its answer");
        }
        Ok(())
    }

    /// Print the plain answer, and what a reader of it alone would miss of how the turn stopped.
    fn print_answer(&self, stop_reason: Option<StopReason>) -> anyhow::Result<()> {
        let written = print_answer(self.answer.last_block());
        if self.answer.answered_nothing {
            tracing::warn!("the model returned no answer");
        }
        match stop_reason {
            Some(StopReason::MaxTokens) => tracing::warn!(
                "the answer stopped at the model's output limit and may be cut short"
            ),
            Some(StopReason::ContextWindow) => tracing::warn!(
                "the answer stopped at the model's context window and may be cut short"
            ),
            Some(StopReason::Refusal) => tracing::warn!("the model declined to answer"),
            Some(StopReason::ContentFilter) => {
                tracing::warn!("a content filter stopped the answer, which may be cut short");
            }
            Some(StopReason::Unknown) => {
                tracing::warn!("the answer stopped for a reason Meka does not recognize");
            }
            Some(StopReason::EndTurn | StopReason::ToolUse) | None => {}
        }
        written
    }

    fn report(
        self,
        session_id: Option<uuid::Uuid>,
        closing: &TurnClosing,
        stop_reason: Option<StopReason>,
    ) -> TurnReport {
        TurnReport {
            session_id,
            profile: self.profile,
            stop_reason: stop_reason.map_or("interrupted", |stop_reason| stop_reason.name()),
            text: self.text,
            refusal_text: closing.refusal_text.clone(),
            tool_calls: self.tool_calls,
            usage: closing.ending.usage,
            notices: self.notices,
            compactions: self.compactions,
        }
    }
}

/// What a notice says in a one-shot. An elicitation nobody can show is worded here: a one-shot has
/// nowhere to show one, whoever might have.
fn notice_text(notice: &Notice, json: bool) -> String {
    match &notice.kind {
        NoticeKind::NobodyToAsk {
            unasked: Unasked::Form { server } | Unasked::Url { server },
            ..
        } => {
            let reason = if json {
                "nothing here can show a prompt"
            } else {
                "no interactive prompt is available here"
            };
            meka_base::frontend::Notice::elicitation_declined(server, reason).text
        }
        _ => notice.text.clone(),
    }
}

/// A notice as a plain run says it: a log line at its own level.
fn say_notice(level: NoticeLevel, text: &str) {
    match level {
        NoticeLevel::Warn => tracing::warn!(target: TURN_TARGET, "{text}"),
        NoticeLevel::Info => tracing::info!(target: TURN_TARGET, "{text}"),
    }
}

/// One tool call as the JSON report lists it.
#[derive(serde::Serialize)]
struct ToolCallReport {
    /// What the call's result is found by; not reported.
    #[serde(skip)]
    id: String,
    name: String,
    input: serde_json::Value,
    /// What the model sent as the arguments when it was not a JSON object; `input` is `{}` then.
    #[serde(skip_serializing_if = "Option::is_none")]
    unparsed: Option<meka_base::conversation::UnparsedArguments>,
    is_error: bool,
}

/// The object a `--oneshot --format json` run prints: the whole turn, once, on stdout.
#[derive(serde::Serialize)]
struct TurnReport {
    /// Omitted for a turn interrupted before the session existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<uuid::Uuid>,
    profile: String,
    /// The class the turn's last reply stopped on (`end_turn`, `tool_use`, `max_tokens`,
    /// `context_window`, `refusal`, `content_filter`, `unknown`), or `interrupted`.
    stop_reason: &'static str,
    /// The assistant's text, the rounds joined by a blank line.
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    refusal_text: Option<String>,
    tool_calls: Vec<ToolCallReport>,
    /// What the turn spent, an interrupted one included.
    usage: TurnUsage,
    /// Provider advisories raised during the turn, in order; the same shape the HTTP API's turn
    /// response carries them in.
    notices: Vec<NoticeView>,
    /// The compactions the turn ran, in order, in the shape the `context.compacted` event has.
    compactions: Vec<crate::view::CompactionView>,
}

/// `line` on stdout. A stdout that would not take it reaches the exit code, or `meka -p … >
/// out.txt` against a full disk reports success over an empty file. A reader that hung up is
/// excluded: it stopped reading on purpose, and every tool in a pipeline is entitled to do that.
fn write_stdout(line: &str, what: &'static str) -> anyhow::Result<()> {
    match crate::render::write_stdout_line(line) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => {
            Err(anyhow::Error::new(error).context(format!("{what} did not reach stdout")))
        }
    }
}

/// The answer on stdout, as the model wrote it: markdown source with one newline at the end,
/// terminal or pipe alike, because a one-shot is what gets piped into the next tool and a rendering
/// would hand that tool escapes. Nothing for a turn that wrote none.
fn print_answer(answer: &str) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    let answer = answer.trim_end_matches('\n');
    if answer.trim().is_empty() {
        return Ok(());
    }
    write_stdout(
        &answer_for_stdout(answer, std::io::stdout().is_terminal()),
        "the answer",
    )
}

/// The answer as it goes to stdout. A terminal executes what a model may have copied from what it
/// read, an escape that clears the screen or sets the clipboard, so it gets the text with every
/// control but a newline and a tab taken out, as the screen draws it; a pipe gets the bytes.
fn answer_for_stdout(answer: &str, terminal: bool) -> std::borrow::Cow<'_, str> {
    if terminal {
        std::borrow::Cow::Owned(meka_base::text::sanitize_stream_text(answer))
    } else {
        std::borrow::Cow::Borrowed(answer)
    }
}

#[cfg(test)]
mod tests;
