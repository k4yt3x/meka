//! The `--oneshot` host: one turn on the runtime, printed, and out. `meka session compact` runs
//! here too, as a run of the other kind: one stored session compacted, and out, heard through the
//! same ladder.
//!
//! The answer a plain run prints is the last text block the model wrote, the one after its last
//! tool call, which is what `claude -p` and `codex exec` print of theirs; `--format json` prints
//! the whole turn as one object instead. Everything else is a log on stderr: `-v` shows the run's
//! signposts.

use std::future::Future;

use meka_base::{
    config::{OutputFormat, ResolvedConfig, SessionResume},
    conversation::{ContentBlock, PromptRetention, Role, StopReason},
    error::MekaError,
    permission::Permission,
    ports::{NoticeLevel, NoticeView},
    sandbox::{SandboxState, WarnContext},
    turn::{TurnStatus, TurnUsage},
};
use meka_host::{
    terminal,
    terminal::{
        BACKGROUND_EXIT_GRACE, Heard, Hearing, Interruption, Interruptions, Leaving, Opening, Rung,
        SIGNALED_EXIT_BOUND, background_cancellation_notice, until,
    },
};
use meka_runtime::{
    edits::Compact,
    event::{
        Event, Notice, NoticeKind, PartDelta, PartEvent, Row, Snapshot, TurnClosing, TurnEvent,
        Unasked,
    },
    handle::{NewTurn, SessionHandle, TurnInput, TurnOrigin, Undelivered},
    observer::{Observer, Subscription},
    process::{OpenOptions, Opened, Runtime, RuntimeSettings, RuntimeSetup, Serves},
    prompt::ClientAnswers,
};
#[cfg(test)]
use meka_runtime::{process::NewSession, process::WriteRow};
use tokio::time::Instant;

/// What the run asks, read off the configuration before the runtime takes it.
#[derive(Clone)]
pub(crate) struct Asked {
    json: bool,
    resume: Option<SessionResume>,
    opening: Opening,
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
        opening: Opening::new(&config),
        background: config.background.enabled,
        announce_resume: config.show_session_id_on_resume,
    };
    let setup = RuntimeSetup {
        one_shot: true,
        ..RuntimeSetup::new(
            config,
            meka_base::clock::Clock::system(),
            Serves::Nothing,
            RuntimeSettings {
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
        )
    };
    (setup, asked)
}

/// What `meka session compact` opens its runtime with: the one-shot's, but for the model being
/// told the run ends with its answer, since the compaction is no answer.
pub(crate) fn compaction_setup(config: ResolvedConfig) -> (RuntimeSetup, Asked) {
    let (mut setup, asked) = setup(config);
    setup.one_shot = false;
    (setup, asked)
}

fn signal_overrun() {
    tracing::warn!(
        "{line}",
        line = terminal::not_left_within(SIGNALED_EXIT_BOUND, "the signal")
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
        hearing: Hearing::default(),
        signal_bound: None,
        pressed_idle: false,
        after: None,
    };
    let leaving = match run.go(&sandbox, opening).await {
        Ok(leaving) => leaving,
        Err(error) => run.let_go(Err(error)).await,
    };
    run.leave(leaving).await
}

/// Compact the stored session `session` names on `opened`'s runtime, with `instructions` for the
/// summary, and shut the runtime down: the whole way to the process's exit, hearing Ctrl+C and a
/// signal throughout, through the one-shot's ladder. Nothing is printed; the compaction is said in
/// the log, as every surface says one a person asked for.
pub(crate) async fn compact(
    opened: Opened,
    asked: Asked,
    session: &str,
    instructions: Option<String>,
    interruptions: Interruptions,
) -> anyhow::Result<()> {
    let mut run = Run {
        runtime: opened.runtime,
        asked,
        session: None,
        held: false,
        interruptions,
        hearing: Hearing::default(),
        signal_bound: None,
        pressed_idle: false,
        after: None,
    };
    let leaving = match run.compact(session, instructions).await {
        Ok(leaving) => leaving,
        Err(error) => run.let_go(Err(error)).await,
    };
    run.leave(leaving).await
}

/// What a run holds as it goes.
struct Run {
    runtime: Runtime,
    asked: Asked,
    session: Option<SessionHandle>,
    /// Whether the run holds its session: from then on every way out lets it go.
    held: bool,
    interruptions: Interruptions,
    hearing: Hearing,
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
    /// Leave as `leaving` says: where the run stands, or once the runtime has shut down, raced as
    /// every wait of the run is.
    async fn leave(mut self, leaving: Leaving) -> anyhow::Result<()> {
        if leaving.now {
            return leaving.result;
        }
        let mut shutdown = std::pin::pin!(self.runtime.clone().shutdown());
        loop {
            match self.race(shutdown.as_mut()).await {
                Raced::Done(_) => break,
                Raced::Interrupted => {}
                Raced::Leave(leaving) => return leaving.result,
            }
        }
        match leaving.result {
            // A signal during the shutdown told the run to leave too.
            Ok(()) if self.signal_bound.is_some() => Err(MekaError::Interrupted.into()),
            result => result,
        }
    }

    /// Open the session `session` names, its prompts this run's to answer, which nobody here
    /// can: one its checkpoint asks is refused at once rather than left waiting for a client that
    /// cannot reach a session this process holds. Then compact it, unless a press or a signal
    /// came while it opened, and let it go. A compaction a stop did not cut is recorded and said.
    async fn compact(
        &mut self,
        session: &str,
        instructions: Option<String>,
    ) -> anyhow::Result<Leaving> {
        self.interruptions.listen();
        let id = self.runtime.resolve(session).await?;
        let session = self.runtime.session_with(id, OpenOptions {
            answers: Some(ClientAnswers::default()),
            ..OpenOptions::default()
        });
        self.session = Some(session.clone());
        let mut opening = std::pin::pin!(session.status());
        loop {
            match self.race(opening.as_mut()).await {
                Raced::Done(status) => {
                    status?;
                    break;
                }
                Raced::Interrupted => {}
                Raced::Leave(leaving) => return Ok(leaving),
            }
        }
        self.held = true;
        // Nothing has begun: a press so far found no turn to stop, whether or not its stop has
        // been answered yet, so it stops the run.
        if self.pressed_idle || self.hearing.is_awaiting_a_stop() || self.signal_bound.is_some() {
            tracing::warn!("interrupted");
            return Ok(self.let_go(Err(MekaError::Interrupted.into())).await);
        }
        let mut compacting = std::pin::pin!(self.runtime.catalog().compact(id, Compact {
            instructions,
            keep_recent: None,
            unless_changed: None,
        }));
        let compacted = loop {
            match self.race(compacting.as_mut()).await {
                Raced::Done(compacted) => break compacted,
                Raced::Interrupted => {}
                Raced::Leave(leaving) => return Ok(leaving),
            }
        };
        let result = match compacted {
            Ok(compacted) => {
                if let Row::Compaction { record, .. } = &compacted.compaction.row {
                    tracing::info!("{note}", note = record.note());
                }
                // A signal told the run to leave, whatever the compaction made of its stop.
                match self.signal_bound {
                    Some(_) => Err(MekaError::Interrupted.into()),
                    None => Ok(()),
                }
            }
            Err(MekaError::Interrupted) => {
                tracing::warn!("interrupted");
                Err(MekaError::Interrupted.into())
            }
            Err(error) => Err(error.into()),
        };
        Ok(self.let_go(result).await)
    }

    async fn go(
        &mut self,
        sandbox: &SandboxState,
        opening: ContentBlock,
    ) -> anyhow::Result<Leaving> {
        let asked = &self.asked;
        // Ahead of every side effect: a run refused for an empty prompt opens no session.
        let input = TurnInput::sent(vec![opening], Vec::new())?;
        let launch_directory = meka_base::workspace::launch_directory()?;
        let (session, resumed) = asked
            .opening
            .open(&self.runtime, asked.resume.as_ref(), launch_directory)
            .await?;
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
        if let Some(id) = resumed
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
                Event::Closed => anyhow::bail!("the session closed before its turn ended"),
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
                told.print_answer(stop_reason, closing.explanation.as_deref())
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
            meka_base::streams::write_stderr(meka_runtime::tree::render_outcomes(
                &released.outcomes,
            ));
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
                heard = self.hearing.answered(&self.runtime) => {
                    if let Some(raced) = self.climbed(vec![heard]) {
                        return raced;
                    }
                }
                heard = self.interruptions.next() => {
                    if let Some(raced) = self.hear(heard) {
                        return raced;
                    }
                }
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

    /// What a press or a signal asks of the runtime, asked now and said as it is climbed: what the
    /// wait it came in ends with, or none while the press waits on its stop's answer.
    fn hear<T>(&mut self, heard: Interruption) -> Option<Raced<T>> {
        let Some(session) = self.session.clone() else {
            return Some(Raced::Interrupted);
        };
        if heard == Interruption::Signal && self.signal_bound.is_none() {
            self.signal_bound = Some(Instant::now() + SIGNALED_EXIT_BOUND);
        }
        let climbed = self.hearing.hear(&self.runtime, &session, heard);
        self.climbed(climbed)
    }

    /// Say what presses and signals climbed, oldest first: what the wait they came in ends with,
    /// none for nothing climbed.
    fn climbed<T>(&mut self, climbed: Vec<Heard>) -> Option<Raced<T>> {
        let mut raced = None;
        for heard in climbed {
            raced = Some(Raced::Interrupted);
            let Heard::Press { found, rung } = heard else {
                continue;
            };
            self.pressed_idle |= found.is_none();
            match rung {
                Rung::Turn => {}
                // Read off the path that hears the next press, which a session stuck in a call
                // would otherwise hold.
                Rung::Tasks(stopping) => {
                    tokio::spawn(async move {
                        match stopping.await {
                            Ok(stopped) => {
                                if let Some(notice) = background_cancellation_notice(stopped) {
                                    tracing::warn!(
                                        "{line}",
                                        line = meka_base::text::as_log_line(&notice)
                                    );
                                }
                            }
                            Err(error) => {
                                tracing::warn!("failed to stop the background tasks: {error}");
                            }
                        }
                    });
                }
                // Nothing is waited for: a third press is for a turn that ignores its stop, and
                // what the second stopped was recorded as it was stopped, its process tree killed
                // as the process's exit drops it.
                Rung::Leave => {
                    tracing::warn!("{line}", line = meka_base::text::as_log_line("Interrupted"));
                    return Some(Raced::Leave(Leaving::now()));
                }
            }
        }
        raced
    }
}

/// The next event the session tells once its turn has ended; never, in a run that says none.
async fn told_after(after: &mut Option<Subscription>) -> Option<std::sync::Arc<Event>> {
    match after {
        Some(after) => after.next().await.map(|published| published.event),
        None => std::future::pending().await,
    }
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
    compactions: Vec<meka_runtime::view::CompactionView>,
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
                    tracing::info!("created session {id}");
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
                        tracing::info!("calling tool '{name}'");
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
                        tracing::info!("{note}", note = record.note());
                    }
                    self.boundary();
                    self.compactions
                        .push(meka_runtime::view::CompactionView::new(record, *generation));
                }
                _ => {}
            },
            Event::Notice(notice) => {
                let text = notice_text(notice, self.json);
                if self.json {
                    self.notices.push(
                        match notice.level {
                            NoticeLevel::Warn => meka_base::ports::Notice::warn(text),
                            NoticeLevel::Info => meka_base::ports::Notice::info(text),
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

    /// Print the plain answer, and what a reader of it alone would miss of how the turn stopped,
    /// with the `explanation` its provider gave for the stop, which says why a reply that
    /// answered nothing did.
    fn print_answer(
        &self,
        stop_reason: Option<StopReason>,
        explanation: Option<&str>,
    ) -> anyhow::Result<()> {
        let written = print_answer(self.answer.last_block());
        if self.answer.answered_nothing && explanation.is_none() {
            tracing::warn!("the model returned no answer");
        }
        let stopped = match stop_reason {
            Some(StopReason::MaxTokens) => {
                Some("the answer stopped at the model's output limit and may be cut short")
            }
            Some(StopReason::ContextWindow) => {
                Some("the answer stopped at the model's context window and may be cut short")
            }
            Some(StopReason::Refusal) => Some("the model declined to answer"),
            Some(StopReason::ContentFilter) => {
                Some("a content filter stopped the answer, which may be cut short")
            }
            Some(StopReason::Unknown) => {
                Some("the answer stopped for a reason Meka does not recognize")
            }
            Some(StopReason::EndTurn | StopReason::ToolUse) | None => None,
        };
        match (stopped, explanation) {
            (Some(stopped), Some(explanation)) => tracing::warn!("{stopped}: {explanation}"),
            (Some(stopped), None) => tracing::warn!("{stopped}"),
            (None, _) => {}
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
            stop_explanation: closing.explanation.clone(),
            text: self.text,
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
            meka_base::ports::Notice::elicitation_declined(server, reason).text
        }
        _ => notice.text.clone(),
    }
}

/// A notice as a plain run says it: a log line at its own level.
fn say_notice(level: NoticeLevel, text: &str) {
    match level {
        NoticeLevel::Warn => tracing::warn!("{text}"),
        NoticeLevel::Info => tracing::info!("{text}"),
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
    /// What the provider said about that stop for a person to read; omitted when it said nothing
    /// of the kind, when the reply ended as an answer, and for an interrupted turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_explanation: Option<String>,
    /// The assistant's text, the rounds joined by a blank line.
    text: String,
    tool_calls: Vec<ToolCallReport>,
    /// What the turn spent, an interrupted one included.
    usage: TurnUsage,
    /// Provider advisories raised during the turn, in order; the same shape the HTTP API's turn
    /// response carries them in.
    notices: Vec<NoticeView>,
    /// The compactions the turn ran, in order, in the shape the `context.compacted` event has.
    compactions: Vec<meka_runtime::view::CompactionView>,
}

/// `line` on stdout. A stdout that would not take it reaches the exit code, or `meka -p … >
/// out.txt` against a full disk reports success over an empty file. A reader that hung up is
/// excluded: it stopped reading on purpose, and every tool in a pipeline is entitled to do that.
fn write_stdout(line: &str, what: &'static str) -> anyhow::Result<()> {
    match meka_host::render::write_stdout_line(line) {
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
        &meka_host::render::text_for_stdout(answer, std::io::stdout().is_terminal()),
        "the answer",
    )
}

#[cfg(test)]
mod tests;
