//! The session the screen holds: opened or created at launch, attached to and read, moved to
//! another by `/resume` and `/fork`, driven by what the person types and presses, and let go on the
//! way out. Each command it sends is awaited on a task of its own, which posts the answer to the
//! screen; what the session tells, a reader posts under the generation of the session it reads, so
//! that what a session let go of says late is dropped.

use std::{
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use meka_base::{
    config::{ResolvedConfig, SessionResume},
    conversation::{ContentBlock, InboxClass, PromptRetention},
    error::{MekaError, Result},
    inbox::{InboxItem, InboxOrigin},
    turn::{CancelReason, TurnStatus},
};
use tokio::{sync::oneshot, time::Instant};
use uuid::Uuid;

use super::{commands::SlashCommand, model::Item};
use crate::{
    host::terminal::{
        self, BACKGROUND_EXIT_GRACE, Escalation, Heard, INTERRUPT_DRAIN_GRACE, Interruption,
        Interruptions, Ladder, Leaving, Opening, Rung, SIGNALED_EXIT_BOUND,
        background_cancellation_notice, until,
    },
    runtime::{
        edits::Fork,
        event::{
            Answer, ClosedBecause, Event, ObserverId, PromptId, SessionState, Snapshot, TurnEvent,
        },
        handle::{
            Enqueued, Leave, NewInboxItem, NewTurn, SessionHandle, TurnInput, TurnOrigin,
            Undelivered,
        },
        observer::{ElicitationKinds, Observer, Subscription},
        process::{Runtime, WeakRuntime},
    },
};

/// Who the inbox items the screen leaves say sent them.
const TERMINAL_SOURCE: &str = "terminal";

/// Where the lines the screen's way out says went before it held a session of the runtime, which
/// they keep, so a filter on a target still finds them.
const SCREEN_TARGET: &str = "meka::host::tui";

/// What the screen says of an image sent while a turn runs: the inbox a turn reads carries words.
const AN_IMAGE_WAITS: &str = "An image goes with the next prompt; wait for the turn to end";

/// What the screen says of an answer to a prompt the turn's stop has closed.
const ANSWER_DISCARDED: &str = "Discarded: the turn had already been stopped";

/// What the holder posts to the screen, in the order it happened.
pub(crate) enum Posted {
    /// What the reader of the session held in `generation` read, or said of it. The screen takes
    /// it only while that is the generation it holds.
    Read { generation: u64, read: Read },
    /// A start was admitted as the turn with this id.
    Admitted(Uuid),
    /// Words became the inbox item with this id: a followup, for a start a turn the session opened
    /// an instant earlier took the place of.
    Queued(Uuid),
    /// A press's stop was answered with the turn it found running, if any, which the screen hands
    /// to [`Held::stopped`].
    Stopped(Option<Uuid>),
    /// The holder has answered the last thing the screen asked of it.
    Done,
    /// What an answer says in Meka's voice: a refusal, a failure.
    Reply(String),
    /// What an answer shows as it is.
    Show(String),
    /// A word above the composer, which a question on screen stays under.
    Hint(String),
    /// A row of the transcript.
    Item(Box<Item>),
    /// A switch has ended: on the session it moved to, which the screen hands to
    /// [`Held::switch_ended`], or, refused, on the session held.
    SwitchEnded(Option<Box<Switched>>),
}

/// What a reader posts.
pub(crate) enum Read {
    Event(Arc<Event>),
    /// A note the screen says of what the session told.
    Note(String),
}

/// Where the holder posts: the screen's channel.
pub(crate) type Post = Arc<dyn Fn(Posted) + Send + Sync>;

/// The session a switch moved to.
pub(crate) struct Switched {
    session: SessionHandle,
    observer: ObserverId,
    generation: u64,
    /// The session moved to, as it was when the screen attached.
    pub(crate) snapshot: Box<Snapshot>,
}

/// What a switch is asked to move to.
pub(crate) enum SwitchTo {
    /// The session an id or its prefix names: `/resume <id>`.
    Resume(String),
    /// A copy of the session held: `/fork`.
    Fork,
}

impl SwitchTo {
    /// The command that asks for it, which a refusal of it names.
    fn command(&self) -> &'static str {
        match self {
            Self::Resume(_) => "/resume",
            Self::Fork => "/fork",
        }
    }
}

/// What the screen opens a turn on.
pub(crate) enum Typed {
    /// Words alone: held while a switch is under way, and a followup when a turn the session
    /// opened itself takes the start's place.
    Words(String),
    /// Words with the images attached to them.
    Images(TurnInput),
    /// A skill's or an MCP prompt's invocation, typed as `line`.
    Invocation { input: TurnInput, line: String },
}

/// What a start does when a turn the session opened itself an instant earlier refuses it.
enum IfBusy {
    Queue(String),
    Refuse(String),
}

/// What the run asks of the sessions the screen opens, read off the configuration before the
/// runtime takes it.
#[derive(Clone)]
pub(crate) struct Asked {
    /// Where the shell was: a new session's directory, and where one opens whose recorded
    /// directory is gone.
    launch_directory: PathBuf,
    resume: Option<SessionResume>,
    opening: Opening,
    announce_resume: bool,
    announce_exit: bool,
}

impl Asked {
    /// What `config` asks, for a screen launched in `launch_directory`.
    pub(crate) fn new(config: &ResolvedConfig, launch_directory: PathBuf) -> Self {
        Self {
            launch_directory,
            resume: config.request.session_resume.clone(),
            opening: Opening::new(config),
            announce_resume: config.show_session_id_on_resume,
            announce_exit: config.show_session_id_on_exit,
        }
    }
}

/// The session the screen holds, and what it holds of it: the screen task's alone.
pub(crate) struct Held {
    runtime: Runtime,
    session: SessionHandle,
    /// The observer the screen attached as, which answers the session's prompts.
    observer: ObserverId,
    /// Bumped as the screen takes a switch that moved; see [`Posted::Read`].
    generation: u64,
    asked: Arc<Asked>,
    post: Post,
    /// A switch is under way: the words said meanwhile, for the session it ends on.
    switching: Option<Vec<String>>,
    ladder: Ladder,
    /// The turn whose start a reader read last, which the ladder's count starts over for.
    started: Arc<Mutex<Option<Uuid>>>,
    /// What the last press's task says once it has posted its answer, which the next one posts
    /// after.
    last_press: Option<oneshot::Receiver<()>>,
    /// Past this the way out leaves where it stands, with the grace that set it and what it was
    /// set by: the ladder's last press and a signal each bound it.
    bound: Option<(Instant, Duration, &'static str)>,
    /// The ladder's last press, a signal or a terminal found gone told the screen to leave.
    interrupted: bool,
}

impl Held {
    /// Open the session the run asks for, or create one whose row its first turn writes; attach to
    /// it as the screen; and sweep what has expired once it is held, whose lock is what spares it.
    /// Answers the session as it was when the screen attached; what it tells after that is posted.
    pub(crate) async fn open(
        runtime: Runtime,
        asked: Asked,
        post: Post,
    ) -> anyhow::Result<(Self, Box<Snapshot>)> {
        let (session, _) = asked
            .opening
            .open(
                &runtime,
                asked.resume.as_ref(),
                asked.launch_directory.clone(),
            )
            .await?;
        let (subscription, snapshot) = attach(&session).await?;
        runtime.sweep_expired().await?;
        let held = Self {
            runtime,
            session,
            observer: subscription.id(),
            generation: 0,
            asked: Arc::new(asked),
            post,
            switching: None,
            ladder: Ladder::default(),
            started: Arc::default(),
            last_press: None,
            bound: None,
            interrupted: false,
        };
        held.read(held.session.clone(), subscription, held.generation);
        Ok((held, snapshot))
    }

    /// The session held, which every read of it without a command reads.
    pub(crate) fn session(&self) -> &SessionHandle {
        &self.session
    }

    /// The generation of the session held: what the screen takes a [`Posted::Read`] under.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Start a turn on what the screen typed, posting what became of it, then [`Posted::Done`]:
    /// the turn admitted; words a turn the session opened itself took the place of, queued as a
    /// followup; or the refusal. Words said while a switch is under way wait for the session it
    /// ends on, and anything else is refused then as it is while a turn runs.
    pub(crate) fn start(&mut self, typed: Typed) {
        self.start_then(typed, Vec::new());
    }

    /// [`Self::start`], then `followups` left for the session once the start has been answered,
    /// in their order.
    fn start_then(&mut self, typed: Typed, followups: Vec<String>) {
        let (input, if_busy) = match typed {
            Typed::Words(words) => {
                let block = ContentBlock::Text {
                    text: words.clone(),
                    provider_fields: None,
                };
                match TurnInput::sent(vec![block], Vec::new()) {
                    Ok(input) => (input, IfBusy::Queue(words)),
                    Err(empty) => {
                        (self.post)(Posted::Item(Box::new(Item::Error(empty.to_string()))));
                        (self.post)(Posted::Done);
                        return;
                    }
                }
            }
            Typed::Images(input) => (input, IfBusy::Refuse(AN_IMAGE_WAITS.to_string())),
            Typed::Invocation { input, line } => {
                (input, IfBusy::Refuse(SlashCommand::busy_refusal(&line)))
            }
        };
        if let Some(said) = &mut self.switching {
            match if_busy {
                IfBusy::Queue(words) => said.push(words),
                IfBusy::Refuse(sentence) => {
                    (self.post)(Posted::Reply(sentence));
                    (self.post)(Posted::Done);
                }
            }
            return;
        }
        // Sent now, so a command the screen sends after this one is served after it.
        let started = self.session.start(NewTurn {
            input,
            origin: TurnOrigin::Person,
            if_unanswered: PromptRetention::Keep,
            held: true,
        });
        let session = self.session.clone();
        let post = Arc::clone(&self.post);
        tokio::spawn(async move {
            let _owed = Owed::done(&post);
            match started.await {
                Ok(admitted) => post(Posted::Admitted(admitted.turn_id)),
                // The session opened a turn of its own an instant earlier, on what waited: words go
                // where words typed during a turn go.
                Err(MekaError::TurnInFlight { .. }) => match if_busy {
                    IfBusy::Queue(words) => {
                        let queued = session.enqueue(item_typed(InboxClass::Followup, words));
                        say_queued(queued.await, &post);
                    }
                    IfBusy::Refuse(sentence) => post(Posted::Reply(sentence)),
                },
                Err(error) => {
                    if let Some(sentence) = refusal(&error, "") {
                        post(Posted::Item(Box::new(Item::Error(sentence))));
                    }
                }
            }
            for words in followups {
                let queued = session.enqueue(item_typed(InboxClass::Followup, words));
                say_queued(queued.await, &post);
            }
        });
    }

    /// Leave words for the session of `class`, as Enter does while a turn runs: posts the item they
    /// became, or the refusal. Words said while a switch is under way wait for the session it ends
    /// on, as a start's do.
    pub(crate) fn enqueue(&mut self, class: InboxClass, words: String) {
        if let Some(said) = &mut self.switching {
            said.push(words);
            return;
        }
        let queued = self.session.enqueue(item_typed(class, words));
        let post = Arc::clone(&self.post);
        tokio::spawn(async move { say_queued(queued.await, &post) });
    }

    /// Answer the session's prompt `prompt` as the screen: posts why the answer was not taken.
    pub(crate) fn answer_prompt(&self, prompt: PromptId, answer: Answer) {
        let answered = self.session.answer(self.observer, prompt, answer);
        let post = Arc::clone(&self.post);
        tokio::spawn(async move {
            match answered.await {
                Ok(()) => {}
                Err(MekaError::PromptGone { .. }) => {
                    post(Posted::Hint(ANSWER_DISCARDED.to_string()))
                }
                Err(error) => {
                    if let Some(sentence) = refusal(&error, "") {
                        post(Posted::Reply(sentence));
                    }
                }
            }
        });
    }

    /// Await `answering`, a command of the screen's, on a task of its own: posts what it answers,
    /// then [`Posted::Done`].
    pub(crate) fn answer(&self, answering: impl Future<Output = Vec<Posted>> + Send + 'static) {
        let post = Arc::clone(&self.post);
        tokio::spawn(async move {
            let _owed = Owed::done(&post);
            for posted in answering.await {
                post(posted);
            }
        });
    }

    /// Move the screen to another session, as `/resume <id>` and `/fork` ask, on a task of its own:
    /// the session moved to is opened first and the one held let go after, and a switch refused
    /// anywhere leaves the session held as it was. Posts what refused it, [`Posted::SwitchEnded`],
    /// the row that names the session moved to, then [`Posted::Done`] once the one left is let go.
    /// Words said meanwhile wait for the session the switch ends on; a second switch asked
    /// meanwhile is refused.
    pub(crate) fn switch(&mut self, to: SwitchTo) {
        if self.switching.is_some() {
            (self.post)(Posted::Reply(SlashCommand::busy_refusal(to.command())));
            (self.post)(Posted::Done);
            return;
        }
        self.switching = Some(Vec::new());
        let runtime = self.runtime.clone();
        let held = self.session.clone();
        let asked = Arc::clone(&self.asked);
        let post = Arc::clone(&self.post);
        let started = Arc::clone(&self.started);
        let generation = self.generation + 1;
        tokio::spawn(async move {
            let mut owed = Owed::switch(&post);
            match moved_to(&runtime, &held, to, &asked).await {
                Err(reply) => {
                    if let Some(reply) = reply {
                        post(Posted::Reply(reply));
                    }
                }
                Ok(Moved {
                    session,
                    subscription,
                    snapshot,
                    said,
                }) => {
                    owed.switch_ended = false;
                    post(Posted::SwitchEnded(Some(Box::new(Switched {
                        session: session.clone(),
                        observer: subscription.id(),
                        generation,
                        snapshot,
                    }))));
                    if let Some(said) = said {
                        post(Posted::Item(Box::new(said)));
                    }
                    read(
                        runtime.downgrade(),
                        session,
                        subscription,
                        generation,
                        Arc::clone(&post),
                        started,
                    );
                    // Stopped as a shutdown stops it, so a turn the session opened on what waited
                    // since leaves it waiting, and given up on if it ignores its stop.
                    let leave = Leave {
                        reason: CancelReason::ServerShutdown,
                        closed: ClosedBecause::Released,
                        give_up_after: Some(BACKGROUND_EXIT_GRACE),
                    };
                    if let Err(error) = held.release_for(leave, Undelivered::Stay).await {
                        tracing::debug!("the session left went as it was let go: {error}");
                    }
                }
            }
        });
    }

    /// Take what a switch posted as it ended: the session it moved to, held from now on under the
    /// next generation, or none for a switch refused. The words said meanwhile then start on the
    /// session held: the first as a turn, the rest as followups once its start is answered, which
    /// a turn reads once the one before it has ended. Answers whether a start was asked, which
    /// posts its [`Posted::Done`].
    pub(crate) fn switch_ended(&mut self, moved: Option<Box<Switched>>) -> bool {
        if let Some(moved) = moved {
            let Switched {
                session,
                observer,
                generation,
                ..
            } = *moved;
            self.session = session;
            self.observer = observer;
            self.generation = generation;
        }
        let mut said = self.switching.take().unwrap_or_default().into_iter();
        let Some(first) = said.next() else {
            return false;
        };
        self.start_then(Typed::Words(first), said.collect());
        true
    }

    /// Ctrl+C while the screen runs: the stop is sent now and its answer awaited off the screen's
    /// task, posted as [`Posted::Stopped`] in the order the presses were made, which the screen
    /// hands to [`Self::stopped`].
    pub(crate) fn press(&mut self) {
        let stopping = self.session.stop(None, CancelReason::Client);
        let (posted, after) = oneshot::channel();
        let before = self.last_press.replace(after);
        let post = Arc::clone(&self.post);
        tokio::spawn(async move {
            let found = terminal::stopped(stopping.await);
            if let Some(before) = before
                && before.await.is_err()
            {
                tracing::debug!("a press before this one went without posting its answer");
            }
            post(Posted::Stopped(found));
            if posted.send(()).is_err() {
                tracing::trace!("no press waits behind this one");
            }
        });
    }

    /// Climb the ladder on what a press's stop found, as [`Posted::Stopped`] hands it back: on the
    /// second rung every background task is asked to stop, off the screen's task, and its note
    /// posted; past the ladder the way out is bounded by the drain's grace from now. Answers the
    /// rung, which the screen goes on from.
    pub(crate) fn stopped(&mut self, found: Option<Uuid>) -> Escalation {
        self.catch_up_with_starts();
        let rung = self.ladder.press(found);
        match rung {
            Escalation::CancelTurn => {}
            Escalation::CancelBackgroundTasks => {
                let stopping = self.runtime.stop_every_background_task();
                let post = Arc::clone(&self.post);
                tokio::spawn(async move { say_tasks_stopped(&stopping.await, &post) });
            }
            Escalation::Leave => self.leave_within(INTERRUPT_DRAIN_GRACE, "the last press"),
        }
        rung
    }

    /// What a press or a signal asks of the session held and the runtime, awaited: what the way
    /// out hears, and what a signal, or a terminal found gone, which is one, calls as the screen
    /// leaves. A signal begins leaving first and bounds the way out; the second rung's note is
    /// posted; past the ladder the way out is bounded by the drain's grace.
    pub(crate) async fn hear(&mut self, heard: Interruption) -> Heard {
        if heard == Interruption::Signal {
            self.runtime.begin_leaving();
            self.leave_within(SIGNALED_EXIT_BOUND, "the signal");
        }
        self.catch_up_with_starts();
        let answered = terminal::hear(&self.runtime, &self.session, &mut self.ladder, heard).await;
        match &answered {
            Heard::Press {
                rung: Rung::Tasks(stopped),
                ..
            } => say_tasks_stopped(stopped, &self.post),
            Heard::Press {
                rung: Rung::Leave, ..
            } => self.leave_within(INTERRUPT_DRAIN_GRACE, "the last press"),
            Heard::Press {
                rung: Rung::Turn, ..
            }
            | Heard::Signal => {}
        }
        answered
    }

    /// Start the ladder's count over for a turn a reader has read start since the last press,
    /// whatever the screen has drawn of it.
    fn catch_up_with_starts(&mut self) {
        if let Some(turn) = *meka_base::sync::lock(&self.started) {
            self.ladder.started(turn);
        }
    }

    /// Bound the way out by `grace` from now, as `set_by` sets it, unless an earlier bound stands,
    /// and leave it as an interrupted run.
    fn leave_within(&mut self, grace: Duration, set_by: &'static str) {
        let bound = Instant::now() + grace;
        if self.bound.is_none_or(|(earlier, ..)| bound < earlier) {
            self.bound = Some((bound, grace, set_by));
        }
        self.interrupted = true;
    }

    /// The way out, once the screen has given the terminal back: no turn starts from here on; the
    /// lines the screen's way out says; the session let go, its outcomes left for its next turn,
    /// and its background runs waited for up to their grace; and the runtime shut down. All of it
    /// hears what reaches the process meanwhile, and past the bound a press or a signal set the
    /// process leaves where it stands.
    pub(crate) async fn leave(mut self, interruptions: &mut Interruptions) -> Leaving {
        self.runtime.begin_leaving();
        if self.asked.announce_exit
            && let Some(id) = self.session.id()
        {
            crate::render::render_session_id("Leaving session", &id.to_string());
        }
        if let Some(notice) = background_cancellation_notice(self.session.live().tasks_running) {
            crate::render::render_annotation(&notice);
        }
        let release = self.session.release(Undelivered::Stay);
        let Some(released) = self.race(interruptions, release).await else {
            return self.overrun();
        };
        match released {
            Ok(released) if released.runs_given_up > 0 => tracing::warn!(
                target: SCREEN_TARGET,
                "background task(s) still running after {seconds}s; leaving them to the next \
                 session open",
                seconds = BACKGROUND_EXIT_GRACE.as_secs()
            ),
            Ok(_) => {}
            Err(error) => tracing::debug!("the session went as it was let go: {error}"),
        }
        let shutdown = self.runtime.clone().shutdown();
        if self.race(interruptions, shutdown).await.is_none() {
            return self.overrun();
        }
        Leaving {
            result: match self.interrupted {
                true => Err(MekaError::Interrupted.into()),
                false => Ok(()),
            },
            now: false,
        }
    }

    /// `future`, hearing what reaches the process meanwhile: none once the bound has passed.
    async fn race<T>(
        &mut self,
        interruptions: &mut Interruptions,
        future: impl Future<Output = T>,
    ) -> Option<T> {
        let mut future = std::pin::pin!(future);
        loop {
            let bound = self.bound.map(|(bound, ..)| bound);
            tokio::select! {
                biased;
                heard = interruptions.next() => {
                    self.hear(heard).await;
                }
                () = until(bound), if bound.is_some() => return None,
                output = &mut future => return Some(output),
            }
        }
    }

    /// Leave where the way out stands, its bound passed.
    fn overrun(&self) -> Leaving {
        if let Some((_, grace, set_by)) = self.bound {
            tracing::warn!(
                target: SCREEN_TARGET,
                "{line}",
                line = terminal::not_left_within(grace, set_by)
            );
        }
        Leaving::now()
    }

    /// Hand what `subscription` reads of `session` to the screen under `generation`.
    fn read(&self, session: SessionHandle, subscription: Subscription, generation: u64) {
        read(
            self.runtime.downgrade(),
            session,
            subscription,
            generation,
            Arc::clone(&self.post),
            Arc::clone(&self.started),
        );
    }
}

/// What a task of the holder's owes the screen as it ends, however it ends, a panic included:
/// [`Posted::SwitchEnded`] for a switch that has not said where it ended, then [`Posted::Done`].
struct Owed {
    post: Post,
    switch_ended: bool,
}

impl Owed {
    fn done(post: &Post) -> Self {
        Self {
            post: Arc::clone(post),
            switch_ended: false,
        }
    }

    fn switch(post: &Post) -> Self {
        Self {
            post: Arc::clone(post),
            switch_ended: true,
        }
    }
}

impl Drop for Owed {
    fn drop(&mut self) {
        if self.switch_ended {
            (self.post)(Posted::SwitchEnded(None));
        }
        (self.post)(Posted::Done);
    }
}

/// A session a switch opened and attached to, and the row that says where the screen went.
struct Moved {
    session: SessionHandle,
    subscription: Subscription,
    snapshot: Box<Snapshot>,
    said: Option<Item>,
}

/// Open the session `to` names, once the session held stops nothing by being let go: the session
/// opened and attached to, or what refuses the move, said as the screen says it (none for what it
/// says nothing of).
async fn moved_to(
    runtime: &Runtime,
    held: &SessionHandle,
    to: SwitchTo,
    asked: &Asked,
) -> std::result::Result<Moved, Option<String>> {
    let command = to.command();
    let (id, forked) = match to {
        SwitchTo::Resume(prefix) => {
            let id = runtime
                .resolve(&prefix)
                .await
                .map_err(|error| refusal(&error, command))?;
            if held.id() == Some(id) {
                return Err(Some("Already on this session".to_string()));
            }
            what_a_switch_would_stop(held, command).await?;
            (id, false)
        }
        SwitchTo::Fork => {
            if held.id().is_none() {
                return Err(Some("No active session to fork".to_string()));
            }
            what_a_switch_would_stop(held, command).await?;
            let copy = held
                .fork(Fork::default())
                .await
                .map_err(|error| match error {
                    MekaError::ChildrenAtWork { .. } => refusal(&error, command),
                    error => Some(format!("Failed to fork session: {error}")),
                })?;
            let id = copy.id().ok_or_else(|| {
                Some(format!(
                    "Failed to fork session: {}",
                    MekaError::SessionNotStored
                ))
            })?;
            (id, true)
        }
    };
    let session = runtime.session_with(id, asked.opening.options(&asked.launch_directory));
    match attach(&session).await {
        Ok((subscription, snapshot)) => Ok(Moved {
            session,
            subscription,
            snapshot,
            said: match forked {
                true => Some(session_row("Forked session", id)),
                false => asked
                    .announce_resume
                    .then(|| session_row("Resuming session", id)),
            },
        }),
        // The copy stays, as a copy whose lock could not be taken does: it is named so it can be
        // found.
        Err(error) if forked => Err(Some(format!(
            "{error}\nStaying in the original. The copy exists: {id}"
        ))),
        Err(error) => Err(refusal(&error, command)),
    }
}

/// What of the session held a switch would stop by letting it go, refused, as `status()` says it
/// behind every command sent before it: a turn in flight or another work, then its sub-agents at
/// work, then its background tasks. The one place a switch's reach is read. `command` is the
/// switch's, which the refusal while the session is busy names.
async fn what_a_switch_would_stop(
    held: &SessionHandle,
    command: &str,
) -> std::result::Result<(), Option<String>> {
    let status = held
        .status()
        .await
        .map_err(|error| refusal(&error, command))?;
    if matches!(status.state, SessionState::Busy(_)) {
        return Err(Some(SlashCommand::busy_refusal(command)));
    }
    if status.children_at_work > 0 {
        return Err(Some(subagents_still_running(status.children_at_work)));
    }
    if status.tasks_running > 0 {
        return Err(Some(format!(
            "{running} background task(s) still running; stop them with `/task cancel --all` \
             before switching sessions",
            running = status.tasks_running
        )));
    }
    Ok(())
}

/// The refusal of a switch while sub-agents run.
fn subagents_still_running(running: usize) -> String {
    format!(
        "{running} sub-agent(s) still running; press Ctrl+C twice to stop them before switching \
         sessions"
    )
}

/// The row that names the session the screen now shows.
fn session_row(label: &str, id: Uuid) -> Item {
    Item::SessionId {
        label: label.to_string(),
        id: id.to_string(),
    }
}

/// The screen as an observer: a person, who answers approvals and lets none expire, is shown both
/// kinds of elicitation and the reasoning as it streams, keeps the session loaded, and is handed
/// every event, since nothing the screen draws can be read again.
fn the_screen() -> Observer {
    Observer {
        attends: Some(None),
        elicits: Some(ElicitationKinds::BOTH),
        shows_reasoning: true,
        keeps_loaded: true,
        misses_nothing: true,
        ..Observer::default()
    }
}

/// Attach to `session` as the screen, and take the snapshot every subscription opens with.
async fn attach(session: &SessionHandle) -> Result<(Subscription, Box<Snapshot>)> {
    let mut subscription = session.attach(the_screen()).await?;
    let attached = subscription.next().await;
    match attached.as_ref().map(|published| &*published.event) {
        Some(Event::Attached(snapshot)) => Ok((subscription, snapshot.clone())),
        _ => Err(MekaError::SessionClosed),
    }
}

/// Hand what `subscription` reads of `session` to the screen under `generation`, on a task of its
/// own, to the subscription's end, and keep in `started` the turn it read start last. After a turn
/// that was stopped it says what the stop left running; and after one the person stopped, with a
/// followup of the screen's waiting, it wakes the session, which opens nothing after a stop on its
/// own.
fn read(
    runtime: WeakRuntime,
    session: SessionHandle,
    mut subscription: Subscription,
    generation: u64,
    post: Post,
    started: Arc<Mutex<Option<Uuid>>>,
) {
    tokio::spawn(async move {
        while let Some(published) = subscription.next().await {
            let event = published.event;
            if let Event::Turn(TurnEvent::Started(opening)) = &*event {
                *meka_base::sync::lock(&started) = Some(opening.turn_id);
            }
            post(Posted::Read {
                generation,
                read: Read::Event(Arc::clone(&event)),
            });
            let Event::Turn(TurnEvent::Ended(closing)) = &*event else {
                continue;
            };
            if closing.ending.status != TurnStatus::Canceled {
                continue;
            }
            // A stop reaches the turn, not the work it detached, which the person may not know of.
            let running = session.live().tasks_running;
            if running > 0 {
                post(Posted::Read {
                    generation,
                    read: Read::Note(format!(
                        "{running} background task(s) still running; stop them with `/task \
                         cancel --all`"
                    )),
                });
            }
            if closing.ending.reason == Some(CancelReason::Client)
                && a_followup_waits(&runtime, &session).await
            {
                session.wake();
            }
        }
    });
}

/// Whether a followup the screen left waits in `session`'s inbox.
async fn a_followup_waits(runtime: &WeakRuntime, session: &SessionHandle) -> bool {
    let (Some(runtime), Some(id)) = (runtime.upgrade(), session.id()) else {
        return false;
    };
    match runtime.catalog().inbox(id).await {
        Ok(items) => items.iter().any(left_by_the_screen_to_follow),
        Err(error) => {
            tracing::warn!("failed to read the inbox of session {id}: {error}");
            false
        }
    }
}

/// Whether `item` is a followup the screen left.
fn left_by_the_screen_to_follow(item: &InboxItem) -> bool {
    item.class == InboxClass::Followup
        && matches!(
            &item.origin,
            InboxOrigin::Sent { source: Some(source) } if source == TERMINAL_SOURCE
        )
}

/// Words the screen leaves for a session, of `class`.
fn item_typed(class: InboxClass, words: String) -> NewInboxItem {
    NewInboxItem {
        class,
        source: Some(TERMINAL_SOURCE.to_string()),
        body: words,
        key: None,
    }
}

/// Post what an enqueue answered: the item, or the refusal.
fn say_queued(queued: Result<Enqueued>, post: &Post) {
    match queued {
        Ok(enqueued) => post(Posted::Queued(enqueued.item.id)),
        Err(error) => {
            if let Some(sentence) = refusal(&error, "") {
                post(Posted::Reply(sentence));
            }
        }
    }
}

/// Post what the second rung's stop of every background task answered: its note, or the failure.
fn say_tasks_stopped(stopped: &Result<usize>, post: &Post) {
    match stopped {
        Ok(stopped) => {
            if let Some(notice) = background_cancellation_notice(*stopped) {
                post(Posted::Item(Box::new(Item::note(notice))));
            }
        }
        Err(error) => tracing::warn!("failed to stop the background tasks: {error}"),
    }
}

/// The sentence the screen says for a refusal the runtime answers one of its commands with, as the
/// screen said it before it held a session of the runtime; none for one it says nothing of. `line`
/// is the command line refused, which the refusal of a command while a turn runs names.
pub(crate) fn refusal(error: &MekaError, line: &str) -> Option<String> {
    Some(match error {
        MekaError::TurnInFlight { .. } => SlashCommand::busy_refusal(line),
        MekaError::SessionNotStored => "No active session yet".to_string(),
        MekaError::ScheduleNotFound { id } => format!("No schedule matching '{id}'"),
        MekaError::UnknownMcpServer { known, .. } if known.is_empty() => {
            "No MCP servers".to_string()
        }
        MekaError::ChildrenAtWork { children } => subagents_still_running(*children),
        // What the process refuses once it is leaving, the screen with it: nothing is said.
        MekaError::Leaving => return None,
        other => other.to_string(),
    })
}

#[cfg(test)]
mod tests;
