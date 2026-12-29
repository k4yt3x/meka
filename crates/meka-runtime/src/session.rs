//! The session's task, the one writer of a session's state and the one code that runs a turn's
//! life, for every origin: admit, enter busy, run the turn on a task of its own, take its result
//! however the task ended, settle, return to idle and give the turn's slot back, then say the turn
//! has ended.
//!
//! The session owns the conversation and lends it to the turn's task by moving it in; it comes back
//! in the task's result. "Busy" is that one fact. The engine speaks through the session's sink,
//! over a bounded channel that only this task reads, so this task never makes an engine call that
//! can emit or write: such a call runs on a task of its own, which the loop joins while it goes on
//! reading the channel.

use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use meka_agent::{
    Agent, Arrived, InboxTaken, TurnCancellation, TurnLedger, TurnOutcome, TurnSettlement,
};
use meka_base::{
    checklist::ChecklistItem,
    config::ResolvedConfig,
    conversation::{CompactionTrigger, Conversation, InboxClass, PromptRetention, Role},
    error::{MekaError, Result},
    inbox::{InboxItem, InboxState},
    permission::{EnabledPermissions, Permission},
    task::{BackgroundTask, Canceled, TaskStatus},
    turn::{CancelReason, TurnEnding, TurnSource, TurnStatus, TurnUsage},
};
use meka_provider::ResolvedProfile;
use meka_store::{
    SessionPatch, SessionSummary, SourceLock, Store, SubAgentLocks, export::SessionExport,
    inbox::Withdrawal as StoreWithdrawal,
};
use meka_tools::subagent::{ChildEnding, ChildStop};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{JoinError, JoinHandle},
    time::Instant,
};
use uuid::Uuid;

use super::{
    arrivals::{SessionArrivals, Take},
    assembly::{refuse_a_spawned_session, release_what_the_deleted_held},
    edits::{self, Compact, Compacted, Fork, ForkedCopy, RewindTo, Rewound, Transcript},
    event::{
        Answer as PromptAnswer, Asked, ChildEvent, CompactionEvent, Event, EventId, HighWaterMark,
        InboxChange, Numbered, ObserverId, OpenedOn, PartDelta, PartEvent, PartRef, Preview,
        ProfileFit, Prompt, PromptEvent, PromptId, PromptOutcome, Publisher, Recorded, Row,
        RowPosition, SessionRecord, SessionSettings, SessionState, Snapshot, TurnClosing,
        TurnEvent, TurnInFlight, TurnOpening, Withdrawal, Work,
    },
    handle::{
        Answer, Command, ContextGauge, Enqueued, Leave, LetGoBy, Live, NewInboxItem, NewTurn,
        Released, Renaming, SessionHandle, SessionStatus, SettingChange, Stopped, ToolEntry,
        TurnAdmitted, TurnOrigin, Undelivered, reply,
    },
    observer::{Observer, Subscription},
    process::{ItemErrorText, settings_of},
    prompt::{self, Ask, ClientAnswers, CurrentTurn, Desk, Due, Prompts},
    sink::{EngineFact, Intake, Report, Taken},
    stream::Tee,
    tree::{
        ChildNews, ChildTurn, Children, RUNNING_ITS_TURN, RunRequest, RunTable, RunsStopped,
        record_stopped, says_the_same,
    },
};

// What the process lends a turn.

/// The turns the process may run at once, which a session asks for one before it starts a turn.
pub(crate) trait TurnSlots: Send + Sync {
    /// A slot for one turn, held until the turn has ended: [`MekaError::Leaving`] while the
    /// process is leaving, then [`MekaError::TooManyTurns`] while every slot is taken, `waiter`
    /// then woken once one is given back. A session whose own work asks names itself; a person's
    /// turn waits for nothing.
    fn take(&self, waiter: Option<&SessionHandle>) -> Result<TurnSlot>;

    /// Whether the process is leaving: a release from then on is the shutdown's.
    fn is_leaving(&self) -> bool;
}

/// One turn's slot, given back when it is dropped.
pub(crate) struct TurnSlot(Option<Box<dyn FnOnce() + Send + Sync>>);

impl TurnSlot {
    /// A slot that `give_back` returns to whatever lent it.
    pub(crate) fn new(give_back: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(give_back)))
    }
}

impl Drop for TurnSlot {
    fn drop(&mut self) {
        if let Some(give_back) = self.0.take() {
            give_back();
        }
    }
}

// What the installation says of a setting.

/// The installation's profiles, as configured now: what a session moving to a profile by name is
/// moved onto.
#[async_trait]
pub(crate) trait Profiles: Send + Sync {
    /// The profile `name`, ready to serve: [`MekaError::ProfileNotConfigured`] when the
    /// configuration has none by that name, or why it cannot serve (a credential that is missing).
    async fn resolve(&self, name: &str) -> Result<ResolvedProfile>;

    /// Whether the profile `name` reads images as configured now, said without resolving it: what
    /// a session's record says of its profile.
    fn fit(&self, name: &str) -> ProfileFit;
}

// Where it is resident.

/// What the process a session is resident in is told of it. That it is leaving, once a release
/// has been asked: whoever asks the process for it from then on is handed a successor, which
/// opens once this one is gone. And, as the value is dropped when the session has given up its
/// lock and closed, or its opening failed, that it is gone.
pub(crate) trait Residency: Send + Sync {
    fn leaving(&self);

    /// Mark the session leaving for idleness, unless it was handed out within `idle_for`, or
    /// `unasked` says a command waits in its mailbox. One step for the process, so a handle
    /// handed out a moment before, and a command sent to the session as it was found, are never
    /// answered [`MekaError::SessionClosed`] for it.
    fn leave_if_idle(
        &self,
        idle_for: Duration,
        unasked: &dyn Fn() -> bool,
    ) -> std::result::Result<(), Stays>;

    /// The session has given up its lock and closed: a sub-agent's parent is told, ahead of the
    /// answer to the call that ran it. Nothing for a root, whose process is told as this is
    /// dropped.
    fn ended(&self) {}

    /// The session `session` resident here and not leaving, read without activity: what a root
    /// tells of a prompt it holds for one of its sub-agents.
    fn reach(&self, _session: Uuid) -> Option<SessionHandle> {
        None
    }

    /// What claims a fork's copy for the session's own task, so the copy is held from its id's
    /// minting until whoever continues in it opens it: none where nothing registers the session.
    fn claimant(&self) -> Option<super::process::Claimant> {
        None
    }
}

/// Why a session that asked to be let go for idleness stays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stays {
    /// The process handed it out at this instant, from which its idle clock runs again.
    HandedOut(Instant),
    /// A command waits in its mailbox: it is served first.
    Asked,
}

// Opening.

/// A session that is open: what its task is given.
pub(crate) struct SessionParts {
    /// The engine, built on the sink whose channel `reports` reads, with its cells holding
    /// `settings`.
    pub(crate) agent: Arc<Agent>,
    pub(crate) store: Store,
    pub(crate) conversation: Conversation,
    /// The settings the session was opened with, which it holds from here on.
    pub(crate) settings: SessionSettings,
    pub(crate) profiles: Arc<dyn Profiles>,
    /// How long a held turn runs on once no observer whose attachment holds it is attached.
    pub(crate) reattach_grace: Duration,
    /// How long an inbox item is tried again for after a turn on it failed, from its enqueue.
    pub(crate) inbox_retry_ceiling: Duration,
    /// How the process states an error on an inbox item it puts off or gives up on.
    pub(crate) item_error_text: Option<ItemErrorText>,
    /// How the process words the error in the reason an item keeps once it is given up on for
    /// that error: none, the error's own sentence.
    pub(crate) item_reason_text: Option<ItemErrorText>,
    /// Whether the session opens turns on its own for the work that waits for it: the process
    /// serves it.
    pub(crate) opens_turns: bool,
    pub(crate) intake: Intake,
    pub(crate) reports: mpsc::Receiver<Report>,
    /// Whether an attached observer is shown reasoning as it streams: the flag the sink was built
    /// with, which only the session writes.
    pub(crate) shows_reasoning: Arc<AtomicBool>,
    pub(crate) slots: Arc<dyn TurnSlots>,
    pub(crate) mark: HighWaterMark,
    /// How many events are kept for an observer that comes back.
    pub(crate) replay_events: usize,
    /// Who answers the session's prompts, as it was created.
    pub(crate) answers: ClientAnswers,
    /// What the session posts for the asker its sink was built with.
    pub(crate) desk: Arc<Desk>,
    /// The process it is resident in, told when it leaves, and as this is dropped that it is gone.
    pub(crate) residency: Box<dyn Residency>,
    /// How long after its last activity the session is let go, while nothing holds it: none,
    /// never for idleness.
    pub(crate) idle_release: Option<Duration>,
    /// A session let go for idleness is deleted, when nothing in its tree is pinned, scheduled or
    /// waiting in its inbox.
    pub(crate) delete_when_idle: bool,
    /// How long a closing session waits for its background runs to end once it has told them to
    /// stop, when its release names no grace of its own.
    pub(crate) run_grace: Duration,
    /// Whether the session follows the MCP client's listings itself, its registry attached to the
    /// client as it was built: a sub-agent's registry is its parent's listing and follows nothing.
    pub(crate) follows_the_client: bool,
    /// The interrupts the session knows wait, which its turn's request in flight is cut for: the
    /// cell its engine's arrivals read, which only the session's task writes.
    pub(crate) interrupts: watch::Sender<Vec<Uuid>>,
    /// The write order its sink holds across each write the store answers with the inbox items it
    /// changed and the report of it, which the session's own withdrawal of an item takes too.
    pub(crate) write_order: Arc<tokio::sync::Mutex<()>>,
    /// What the session shares with the process stream of what it publishes.
    pub(crate) tee: Tee,
    /// The configuration the process runs on, by which a record read from a row is judged.
    pub(crate) config: Arc<ResolvedConfig>,
    /// The session's side of its engine's arrivals, which a turn's opening asks for the outcomes
    /// it carries.
    pub(crate) arrivals: Arc<SessionArrivals>,
    /// The session's children at work, as their channel tells them.
    pub(crate) children: Children,
    /// For a sub-agent's session, the call of its parent's that runs its one turn.
    pub(crate) parent_call: Option<ParentCall>,
    /// The observers that waited for the session to open, each attached before it serves or
    /// hears anything.
    pub(crate) waiting: Vec<WaitingObserver>,
}

/// An observer that waits for a session to open, and where its attach is answered.
pub(crate) struct WaitingObserver {
    pub(crate) observer: Observer,
    pub(crate) answer: Answer<Subscription>,
}

/// What a sub-agent's session holds of the call of its parent's that runs its one turn: the turn,
/// until it arrives, and then what the call is owed, which is answered as the session closes,
/// after its lock is given up and its parent is told it ended.
pub(crate) struct ParentCall {
    parent: Uuid,
    /// The sub-agent's own id, its row's.
    child: Uuid,
    turn: Option<oneshot::Receiver<ChildTurn>>,
    /// What closes once the call goes without its answer, from the turn's arrival until heard.
    call_gone: Option<oneshot::Receiver<std::convert::Infallible>>,
    owed: Option<Owed<ChildEnding>>,
    ending: Option<ChildEnding>,
    /// The prompts its root holds open for its work, as the root told them: a late observer's.
    prompts: Vec<Prompt>,
    /// Where the session's task waits as it begins to close, and once the call is answered, for a
    /// test.
    #[cfg(any(test, feature = "testing"))]
    holds: super::tree::ChildHolds,
}

impl ParentCall {
    /// The call of `parent`'s whose turn arrives on `turn`, for the sub-agent `child`.
    pub(crate) fn new(
        parent: Uuid,
        child: Uuid,
        turn: oneshot::Receiver<ChildTurn>,
        #[cfg(any(test, feature = "testing"))] holds: super::tree::ChildHolds,
    ) -> Self {
        Self {
            parent,
            child,
            turn: Some(turn),
            call_gone: None,
            owed: None,
            ending: None,
            prompts: Vec::new(),
            #[cfg(any(test, feature = "testing"))]
            holds,
        }
    }

    /// Answer the call with how the turn ended; a turn that never ended answers it as its task's
    /// death does.
    fn answer(self) {
        if let (Some(owed), Some(ending)) = (self.owed, self.ending) {
            owed.answer(Ok(ending));
        }
    }
}

/// What the call of its parent's that runs a sub-agent's turn tells its session.
enum FromTheCall {
    /// The turn it sent, or none once it went without sending it.
    Turn(Option<Box<ChildTurn>>),
    /// It went without its answer, the turn sent.
    Gone,
}

/// What the call tells next: its turn, then that it went without its answer; never for a root's
/// session, nor once both were heard.
async fn from_the_call(call: &mut Option<ParentCall>) -> FromTheCall {
    let Some(call) = call else {
        return std::future::pending().await;
    };
    if let Some(turn) = &mut call.turn {
        let arrived = turn.await.ok().map(Box::new);
        call.turn = None;
        return FromTheCall::Turn(arrived);
    }
    let Some(gone) = &mut call.call_gone else {
        return std::future::pending().await;
    };
    let Err(_) = gone.await;
    call.call_gone = None;
    FromTheCall::Gone
}

/// How a sub-agent's session lets itself go once its one turn has ended, or its parent's call went
/// without sending it.
const ITS_TURN_ENDED: Leave = Leave {
    by: LetGoBy::Parent,
    give_up_after: None,
};

/// How a sub-agent's session lets itself go once the call that runs its turn went without its
/// answer: the turn given up on at once.
const ITS_CALL_GONE: Leave = Leave {
    give_up_after: Some(Duration::ZERO),
    ..ITS_TURN_ENDED
};

/// Start a session's task on what `opening` yields, and answer with its handle at once, and the
/// task: commands sent before it has opened wait in the mailbox, and are served in the order they
/// were sent. An opening that fails answers each of them with its failure, and the session is
/// gone. `known` is the session's id when its row is written already.
pub(crate) fn open(
    known: Option<Uuid>,
    opening: impl Future<Output = Result<SessionParts>> + Send + 'static,
) -> (SessionHandle, JoinHandle<()>) {
    let (sender, mailbox) = mpsc::unbounded_channel();
    let (shown, live) = watch::channel(Live::OPENING);
    let id = Arc::new(OnceLock::new());
    if let Some(known) = known
        && id.set(known).is_err()
    {
        tracing::debug!("a session's id was set before it was opened");
    }
    let itself = sender.downgrade();
    let handle = SessionHandle::new(sender, Arc::clone(&id), live);
    let task = tokio::spawn({
        let failed = handle.failed();
        async move {
            match opening.await {
                Ok(parts) => {
                    Session::new(parts, Mailbox::new(mailbox, itself), id, shown)
                        .run()
                        .await;
                }
                Err(failure) => {
                    // The last a gone session shows is that it is going, whether it opened or not.
                    shown.send_modify(|live| live.state = SessionState::Closing);
                    // Ahead of the close: a command sent once the mailbox is closed is answered
                    // with why the session never opened, not that it is gone.
                    if failed.set(failure.clone()).is_err() {
                        tracing::debug!("a session's opening failed twice");
                    }
                    refuse_every_command(mailbox, &failure).await;
                }
            }
        }
    });
    (handle, task)
}

/// The session's mailbox, and the way to hand itself out to whatever wakes it.
struct Mailbox {
    receiver: mpsc::UnboundedReceiver<Command>,
    /// The mailbox's sending side, which does not keep it open.
    itself: mpsc::WeakUnboundedSender<Command>,
}

impl Mailbox {
    fn new(
        receiver: mpsc::UnboundedReceiver<Command>,
        itself: mpsc::WeakUnboundedSender<Command>,
    ) -> Self {
        Self { receiver, itself }
    }
}

/// Answer every command sent to a session whose opening failed with that `failure`, and take no
/// more: a release has nothing to stop, and a wake nobody waits on is dropped.
async fn refuse_every_command(mut mailbox: mpsc::UnboundedReceiver<Command>, failure: &MekaError) {
    mailbox.close();
    while let Some(command) = mailbox.recv().await {
        match command {
            Command::Start { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Stop { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Status { answer } => reply(answer, Err(failure.clone())),
            Command::Attach { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Answer { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Set { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Tools { answer } => reply(answer, Err(failure.clone())),
            Command::Enqueue { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Withdraw { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Compact { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Rewind { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Fork { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Export { answer } => reply(answer, Err(failure.clone())),
            Command::Transcript { answer } => reply(answer, Err(failure.clone())),
            Command::Delete { answer } => reply(answer, Err(failure.clone())),
            Command::Release { answer, .. } => reply(answer, Ok(Released::nothing())),
            Command::CancelRun { answer, .. } => reply(answer, Err(failure.clone())),
            Command::StopRuns { answer } => reply(answer, Err(failure.clone())),
            Command::CancelSchedule { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Arrived { answer, .. } => reply(answer, Err(failure.clone())),
            Command::Wake
            | Command::ToolsChanged
            | Command::InterruptsWaiting { .. }
            | Command::Renamed(_)
            | Command::RenamesServed
            | Command::Refit
            | Command::Swept
            | Command::Mirror(_) => {}
            #[cfg(test)]
            Command::AbortTurn
            | Command::AbortAfterTheTake
            | Command::HoldAtForTest { .. }
            | Command::HoldChildrenForTest { .. } => {}
            #[cfg(any(test, feature = "testing"))]
            Command::StallForTest { .. } | Command::HoldFlightForTest { .. } => {}
        }
    }
}

// The state.

/// What the session is doing: the only answer to whether it is busy.
enum State {
    /// The conversation is here. None when the task it was lent to died with it, a turn's or an
    /// edit's, and it could not be read again: the next turn's task reads it first.
    Idle { conversation: Option<Conversation> },
    /// The conversation is lent to the flight's task.
    Busy { flight: Box<Flight> },
    /// A release was asked: the flight, when one runs, is seen to its end, a turn stopped first and
    /// an edit left to run, and then the session is let go.
    Closing {
        flight: Option<Box<Flight>>,
        release: Release,
    },
}

/// The releases waiting for the session to close, and what becomes of the outcomes not delivered
/// yet.
struct Release {
    answers: Vec<Answer<Released>>,
    /// The session let itself go for idleness, which may delete it.
    idle: bool,
    /// The delete the session closes for, once nothing of it runs any more.
    deletes: Option<Deleting>,
    /// The turn it stopped outlived the grace it was given, and was aborted.
    abandoned: bool,
    undelivered: Undelivered,
    /// How many runs the releases told to stop, and how many of them outlived their grace.
    runs_stopped: usize,
    runs_given_up: usize,
    /// The tasks whose rows the releases recorded stopped: none is handed back, so the session's
    /// next opening reports each.
    stopped_tasks: Vec<String>,
}

/// A delete a session admitted: where it is answered, once the session's rows are gone and it has
/// closed, and the locks it asked for as it was admitted.
struct Deleting {
    answer: Answer<()>,
    /// The locks of the sub-agents nothing here ran as the delete was admitted, held until the
    /// rows go, so no other holder takes one in between.
    held: SubAgentLocks,
}

impl Release {
    /// The first release.
    fn new(answers: Vec<Answer<Released>>, undelivered: Undelivered) -> Self {
        Self {
            answers,
            idle: false,
            deletes: None,
            abandoned: false,
            undelivered,
            runs_stopped: 0,
            runs_given_up: 0,
            stopped_tasks: Vec::new(),
        }
    }
}

/// What is in flight: a turn, a compaction between turns among them, or an edit of the session's
/// rows.
#[allow(
    clippy::large_enum_variant,
    reason = "it lives boxed in the session's state, where an edit's is the rare flight"
)]
enum Flight {
    Turn(TurnFlight),
    Edit(EditFlight),
}

impl Flight {
    /// Whether it is shown: a turn once it is announced, since the engine may refuse it until then;
    /// an edit at once, since only its own checks can refuse it and they publish nothing.
    fn shown(&self) -> bool {
        match self {
            Self::Turn(flight) => flight.turn.announced,
            Self::Edit(_) => true,
        }
    }
}

/// A turn in flight, and the task the session waits for.
struct TurnFlight {
    turn: Turn,
    task: Task,
}

/// An edit in flight: what its caller is owed, and the task the conversation is lent to.
struct EditFlight {
    owing: Owing,
    task: EditTask,
    /// The highest row published as it began: a rewind's rows lie above it.
    from: RowPosition,
}

/// An edit's task, which does not outlive the session it is in flight on, as a turn's does not.
struct EditTask(JoinHandle<Edited>);

impl Drop for EditTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What an edit's task answers: the conversation handed back, and what the edit did.
type Edited = (Option<Conversation>, Box<Done>);

/// What an edit did.
enum Done {
    Rewound(Result<Rewound>),
    Forked(Result<edits::Forked>),
    Exported(Result<SessionExport>),
    Transcribed(Result<Transcript>),
}

/// Where an edit in flight is answered. An export and a transcript write nothing, so one whose
/// session dies under it is not owed: its caller is told the session closed, and makes it again
/// from the rows.
enum Owing {
    Rewind(Owed<Rewound>),
    Fork(Owed<ForkedCopy>),
    Export(Answer<SessionExport>),
    Transcript(Answer<Transcript>),
}

impl Owing {
    /// The edit's task died: it is told so.
    fn died(self) {
        match self {
            Self::Export(answer) => reply(answer, Err(edit_died("export the session"))),
            Self::Transcript(answer) => reply(answer, Err(edit_died("export the session"))),
            // Answered so as it is let go.
            owed @ (Self::Rewind(_) | Self::Fork(_)) => drop(owed),
        }
    }
}

/// The answer to work the session began, given on every path: with its outcome, or, when it is
/// dropped unanswered as the session's task dies with it, as work that did not end. Nothing is
/// awaited between taking the command and holding this.
struct Owed<T> {
    answer: Option<Answer<T>>,
    /// What the work does, as its caller is told it did not end.
    doing: &'static str,
}

impl<T> Owed<T> {
    fn new(answer: Answer<T>, doing: &'static str) -> Self {
        Self {
            answer: Some(answer),
            doing,
        }
    }

    fn answer(mut self, result: Result<T>) {
        if let Some(answer) = self.answer.take() {
            reply(answer, result);
        }
    }
}

impl<T> Drop for Owed<T> {
    fn drop(&mut self) {
        if let Some(answer) = self.answer.take() {
            reply(answer, Err(edit_died(self.doing)));
        }
    }
}

/// Where the task of the next edit or compaction waits once its work is done, for a test.
#[cfg(any(test, feature = "testing"))]
struct Hold {
    reached: tokio::sync::oneshot::Sender<()>,
    until: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(any(test, feature = "testing"))]
impl Hold {
    async fn here(self) {
        if self.reached.send(()).is_err() {
            tracing::debug!("nobody waits for a held task to get there");
        }
        if self.until.await.is_err() {
            tracing::debug!("a test let a held task go by dropping its hold");
        }
    }
}

/// Where the session's task is held once for a test, in what it does with inbox items.
#[cfg(any(test, feature = "testing"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldAt {
    /// After an enqueue's write, before what it wrote is published.
    Enqueued,
    /// After a turn's items are put off, before what that wrote is published.
    PutOff,
    /// As a withdrawal finds the write order held, before it waits for it.
    OrderHeld,
    /// As a tool's cancel of a run is taken, before it is served.
    CancelTaken,
}

/// The engine's work on a task of its own.
enum Task {
    /// The turn itself, which hands the conversation back in its result.
    Running(JoinHandle<Ran>),
    /// The settle of a turn whose task died.
    Settling(JoinHandle<Settled>),
}

/// A turn does not outlive the session it is in flight on: a task dropped before it has ended, as
/// it is when the session's own task is aborted, is aborted with it.
impl Drop for Task {
    fn drop(&mut self) {
        match self {
            Self::Running(task) => task.abort(),
            Self::Settling(task) => task.abort(),
        }
    }
}

/// What a turn's task answers: the conversation (none when it could not be read before the turn)
/// and the turn's result.
type Ran = (Option<Conversation>, Result<TurnOutcome>);

/// What the settle of a dead turn answers: what it recorded, the conversation read again, and the
/// outcomes the turn's last write delivered with nobody told.
struct Settled {
    settlement: Option<TurnSettlement>,
    conversation: Result<Conversation>,
    delivered: Vec<BackgroundTask>,
}

/// What a turn was opened for, which its end settles.
enum Origin {
    /// A person's prompt, whose fate is the engine's by its retention. The items its opening
    /// carried and a withdrawal put back wait for a turn like any others.
    Person,
    /// Inbox items that waited: the ones it was offered, and where its opening says which it took.
    Inbox {
        offered: Vec<InboxItem>,
        taken: InboxTaken,
    },
    /// Outcomes that were ready, which its task reads: those no message of the turn carried stay
    /// ready.
    Outcomes,
    /// A compaction its caller asked for between turns, answered as it ends: nothing waits on it.
    Compaction,
    /// A sub-agent's one turn, which its parent's call waits on: answered as the session closes.
    Parent,
}

/// What a turn's task opens the turn on.
enum Prepared {
    /// An input built already, which the outcomes ready to ride with it join on the task.
    Input(meka_agent::TurnInput),
    /// The outcomes ready, read on the task, as a turn of their own.
    Outcomes,
    /// A compaction between turns, as a turn of its own.
    Compaction(Compact),
}

/// What a wake may open a turn on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WakeOn {
    /// The items that wait, or, when none does, the outcomes that are ready.
    ItemsOrOutcomes,
    /// The items that wait and nothing else: the wake at the end of a turn that failed, died or was
    /// stopped. Outcomes that its failed save or its settle put back are ready again at once, and a
    /// turn on them would fail the same way with nothing to pace it; after a stop, a turn on what
    /// is ready would undo the stop; its own items are put off, given up on or taken back, so they
    /// cannot open turn after turn, and when the store refuses that write no wake is sent.
    Items,
}

/// A turn to admit: what it opens on, how it is announced, and what its end settles.
struct Opening {
    prepared: Prepared,
    source: TurnSource,
    opened_on: OpenedOn,
    origin: Origin,
    held: bool,
    /// What stops it and whose work it is, when its caller says: a sub-agent's turn's are the call
    /// that runs it.
    called: Option<(TurnCancellation, prompt::Work)>,
}

/// What the session knows of the turn in flight.
struct Turn {
    id: Uuid,
    /// What the session opened it as; the row says what the engine recorded.
    source: TurnSource,
    opened_on: OpenedOn,
    origin: Origin,
    /// Whether its caller holds it: the absence rules read it.
    held: bool,
    cancellation: TurnCancellation,
    /// What the engine records of the turn as it goes, read however its task ends.
    ledger: TurnLedger,
    /// Given back to the process as the turn is dropped: held for that alone.
    _slot: TurnSlot,
    /// Where `start` is answered, until the engine's admission has answered.
    admitted: Option<Answer<TurnAdmitted>>,
    /// Where a compaction between turns is answered, once it has ended.
    compacted: Option<Owed<Compacted>>,
    /// The row's facts, once the engine has written it.
    row: Option<RowOpened>,
    /// Whether `Turn(Started)` has been published.
    announced: bool,
    /// How the engine says the turn ended, which the session keeps to itself.
    ended: Option<TurnEnding>,
    /// A shutdown gave up on it and aborted its task.
    given_up: bool,
    /// What the session's tree had spent as the turn was admitted.
    spent: TurnUsage,
}

/// A turn's row as the engine wrote it.
struct RowOpened {
    source: TurnSource,
    permission: Permission,
    started_at: DateTime<Utc>,
}

/// How a turn's task ended, as the session settles it.
enum Outcome {
    /// It returned: the engine saw the turn to its own end, or refused it.
    Returned(Result<TurnOutcome>),
    /// It died. `settled` is whether the settle saw its own end, and `settlement` what it
    /// recorded: none for a turn whose row was never begun, and for one the settle died on.
    Died {
        settlement: Option<TurnSettlement>,
        settled: bool,
    },
}

/// What one pass of the loop found ended.
enum Landed {
    Ran(std::result::Result<Ran, JoinError>),
    Settled(std::result::Result<Settled, JoinError>),
    Edited(std::result::Result<Edited, JoinError>),
}

// The session.

struct Session {
    agent: Arc<Agent>,
    store: Store,
    intake: Intake,
    publisher: Publisher,
    tee: Tee,
    reports: mpsc::Receiver<Report>,
    mailbox: mpsc::UnboundedReceiver<Command>,
    /// The mailbox's sending side, for handing the session out to what wakes it.
    itself: mpsc::WeakUnboundedSender<Command>,
    /// What anything reads of the session without its mailbox, which only this task writes.
    live: watch::Sender<Live>,
    /// Whether a handle is left to send: once every one is dropped, nothing more arrives.
    mailbox_open: bool,
    state: State,
    /// What the session runs as: the one value every change replaces, which the cells a turn reads
    /// follow and the row records once there is one.
    settings: SessionSettings,
    profiles: Arc<dyn Profiles>,
    /// The session's id, which its handles read.
    id: Arc<OnceLock<Uuid>>,
    slots: Arc<dyn TurnSlots>,
    shows_reasoning: Arc<AtomicBool>,
    observers: HashMap<ObserverId, Observer>,
    reattach_grace: Duration,
    inbox_retry_ceiling: Duration,
    item_error_text: Option<ItemErrorText>,
    item_reason_text: Option<ItemErrorText>,
    opens_turns: bool,
    /// When the held turn in flight is stopped as abandoned, while no observer whose attachment
    /// holds it is attached.
    abandon_at: Option<Instant>,
    /// Whether a title has been told: the row the session started with had one, or the last record
    /// published did. What a read of the row finds moves it not: only what observers were told.
    title_told: bool,
    /// The row of a turn's opening message was published while no title had been told: the
    /// store derives one from the first prompt once its row is written.
    title_owed: bool,
    /// A rename changed the settings and the record is not told yet: it is once the rename is
    /// served.
    rename_untold: bool,
    /// A rename gave the session the profile it holds, and the session has not seen that name
    /// resolve since: a turn admitted on it is refused as one whose row another process moved is.
    /// Kept apart from `rename_untold`, which a project's rename sets too and the telling of any
    /// rename clears.
    profile_unserved: bool,
    /// What its profile serves, as the last record handed out said it: a refit tells the record
    /// again when the installation says otherwise now.
    fit_told: ProfileFit,
    /// The turn in flight as a late joiner is told it, kept as the session publishes.
    in_flight: Option<InFlight>,
    last_turn: Option<Numbered<TurnClosing>>,
    checklist: Vec<ChecklistItem>,
    /// The prompts open and the answers kept for the session.
    prompts: Prompts,
    /// The process the session is resident in, dropped once it has closed.
    residency: Box<dyn Residency>,
    idle_release: Option<Duration>,
    /// When the session is let go for idleness, if nothing holds it then: its last activity and
    /// the idle time.
    idle_deadline: Instant,
    delete_when_idle: bool,
    /// When the turn a shutdown stopped is given up on, if it has not ended by then.
    give_up_at: Option<Instant>,
    /// When the row is read again for a change that was written and whose row could not be read
    /// after it: its record went out without the row, which a feed that tells a record by its row
    /// tells nobody, so the record is owed once more, with the row, once the row reads.
    record_owed_at: Option<Instant>,
    /// The session's detached calls, from each one's slot to its run's end.
    runs: RunTable,
    run_grace: Duration,
    /// When a closing session aborts the runs it told to stop that have not ended by then.
    runs_give_up_at: Option<Instant>,
    follows_the_client: bool,
    /// What follows the MCP client's listings for the registry, onto its stage, once the session
    /// serves; the client stops telling it when the session closes.
    following: Option<meka_tools::mcp_adapter::McpSubscription>,
    interrupts: watch::Sender<Vec<Uuid>>,
    /// The interrupts let go of in this flight, which a report read before that does not put
    /// back: every one the cell held at a boundary's take, whatever the read then answered, every
    /// one a take answered, which the cell may never have held, and every one withdrawn.
    dropped_interrupts: Vec<Uuid>,
    write_order: Arc<tokio::sync::Mutex<()>>,
    config: Arc<ResolvedConfig>,
    /// The session's side of its engine's arrivals, handed to each turn's task, which asks it for
    /// the outcomes its opening carries.
    arrivals: Arc<SessionArrivals>,
    children: Children,
    parent_call: Option<ParentCall>,
    /// The observers that waited for the session to open, until it attaches them.
    waiting: Vec<WaitingObserver>,
    /// The prompts held open for a sub-agent's work, by the sub-agent that asked: told to it as
    /// each opens and closes.
    mirrored: HashMap<PromptId, Uuid>,
    /// Abort the running turn's task once the next take, or opening's claim, is answered.
    #[cfg(any(test, feature = "testing"))]
    abort_after_the_take: bool,
    #[cfg(any(test, feature = "testing"))]
    hold: Option<Hold>,
    #[cfg(any(test, feature = "testing"))]
    held: Vec<(HeldAt, Hold)>,
}

impl Session {
    fn new(
        parts: SessionParts,
        mailbox: Mailbox,
        id: Arc<OnceLock<Uuid>>,
        live: watch::Sender<Live>,
    ) -> Self {
        let SessionParts {
            agent,
            store,
            conversation,
            settings,
            profiles,
            reattach_grace,
            inbox_retry_ceiling,
            item_error_text,
            item_reason_text,
            opens_turns,
            intake,
            reports,
            shows_reasoning,
            slots,
            mark,
            replay_events,
            answers,
            desk,
            residency,
            idle_release,
            delete_when_idle,
            run_grace,
            follows_the_client,
            interrupts,
            write_order,
            tee,
            config,
            arrivals,
            children,
            parent_call,
            waiting,
        } = parts;
        let publisher = Publisher::new(store.clock(), &mark, replay_events);
        let fit_told = profiles.fit(&settings.profile);
        let session = Self {
            agent,
            store,
            intake,
            publisher,
            tee,
            reports,
            mailbox: mailbox.receiver,
            itself: mailbox.itself,
            live,
            mailbox_open: true,
            state: State::Idle {
                conversation: Some(conversation),
            },
            settings,
            profiles,
            id,
            slots,
            shows_reasoning,
            observers: HashMap::new(),
            reattach_grace,
            inbox_retry_ceiling,
            item_error_text,
            item_reason_text,
            opens_turns,
            abandon_at: None,
            title_told: false,
            title_owed: false,
            rename_untold: false,
            profile_unserved: false,
            fit_told,
            in_flight: None,
            last_turn: None,
            checklist: Vec::new(),
            prompts: Prompts::new(answers, reattach_grace, desk),
            residency,
            idle_deadline: Instant::now() + idle_release.unwrap_or_default(),
            idle_release,
            delete_when_idle,
            give_up_at: None,
            record_owed_at: None,
            runs: RunTable::default(),
            run_grace,
            runs_give_up_at: None,
            follows_the_client,
            following: None,
            interrupts,
            dropped_interrupts: Vec::new(),
            write_order,
            config,
            arrivals,
            children,
            parent_call,
            waiting,
            mirrored: HashMap::new(),
            #[cfg(any(test, feature = "testing"))]
            abort_after_the_take: false,
            #[cfg(any(test, feature = "testing"))]
            hold: None,
            #[cfg(any(test, feature = "testing"))]
            held: Vec::new(),
        };
        if let Some(id) = session.agent.session_id() {
            session.know_id(id);
        }
        session.show();
        // As the engine's cells hold it, seeded from the row by the build: an observer of a
        // session opened again is told what its last round measured.
        session.show_gauge();
        session
    }

    /// The loop: one `select` serves the mailbox, the sink's channel, the children's, the flight's
    /// task and the observers that leave, until the session is let go and what it runs, in the
    /// background and as its children, has ended. A sub-agent's session reads neither its mailbox
    /// nor its children's channel until its one turn has arrived and been admitted.
    async fn run(mut self) {
        self.follow_the_client().await;
        self.read_the_row_at_open().await;
        // Taken before anything is served: the first observer's snapshot holds what the opening
        // said, the checklist a stored conversation left among it, and not an event behind it.
        self.drain().await;
        // Told resident once what the opening said is taken, so a record read from then on is what
        // only a session held here shows, its checklist among it.
        self.tee.opened();
        // Ahead of the loop, which reads a sub-agent's mailbox only once its turn is announced:
        // each one's snapshot is the session as it opened, and its turn is told to it whole.
        for WaitingObserver { observer, answer } in std::mem::take(&mut self.waiting) {
            reply(answer, self.attach(observer).await);
        }
        while !matches!(self.state, State::Closing { flight: None, .. })
            || self.runs.is_running()
            || self.children.count() > 0
        {
            // Not read while a turn waits for the engine's admission, so commands are served in the
            // order they were sent and nobody is shown a turn the engine may still refuse. What
            // bounds the wait is the read of the outcomes that ride with the turn, then the
            // engine's admission (the catch-up after a failed save, the MCP grace, the session's
            // row and the turn's), and for a turn whose task died meanwhile, the settle of it.
            let serving = self.mailbox_open && !self.awaits_the_engine() && !self.awaits_its_turn();
            let hears_children = !self.awaits_its_turn();
            let idle_at = self.idle_at();
            let runs_give_up_at = self.runs_give_up_at.filter(|_| self.runs.is_running());
            tokio::select! {
                command = self.mailbox.recv(), if serving => match command {
                    Some(command) => self.serve(command).await,
                    // Every handle is gone: the session goes on, with nothing more to read there.
                    None => self.mailbox_open = false,
                },
                Some(report) = self.reports.recv() => self.take(report).await,
                Some(news) = self.children.next(), if hears_children => self.child_news(news),
                heard = from_the_call(&mut self.parent_call) => match heard {
                    FromTheCall::Turn(turn) => self.turn_arrived(turn).await,
                    FromTheCall::Gone => self.call_went(),
                },
                landed = landing(&mut self.state) => self.land(landed).await,
                observer = self.publisher.next_detached() => self.detached(observer),
                () = absence(self.abandon_at) => self.abandon(),
                due = self.prompts.due() => self.prompt_due(due),
                () = absence(idle_at) => self.idle_check().await,
                () = absence(self.give_up_at) => self.give_up_on_the_stopped_turn(),
                () = absence(self.record_owed_at) => self.tell_the_record_owed().await,
                task = self.runs.next_end(), if self.runs.is_running() => self.run_ended(task).await,
                () = absence(runs_give_up_at) => self.give_up_on_the_runs(),
            }
        }
        self.close().await;
    }

    async fn serve(&mut self, command: Command) {
        if is_activity(&command) {
            self.active();
        }
        match command {
            Command::Start { turn, answer } => self.start(turn, answer).await,
            Command::Stop {
                turn,
                reason,
                answer,
            } => reply(answer, self.stop(turn, reason)),
            Command::Answer {
                by,
                prompt,
                given,
                answer,
            } => reply(answer, self.answer_prompt(by, prompt, given)),
            Command::Status { answer } => reply(answer, self.status().await),
            Command::Attach {
                observer, answer, ..
            } => reply(answer, self.attach(observer).await),
            Command::Set { changes, answer } => reply(answer, self.change(changes).await),
            Command::Tools { answer } => reply(answer, self.tools()),
            Command::Enqueue { item, answer } => {
                let enqueued = self.enqueue(item).await;
                let opened = enqueued.is_ok();
                reply(answer, enqueued);
                if opened {
                    self.wake(WakeOn::ItemsOrOutcomes).await;
                }
            }
            Command::Withdraw { item, answer } => reply(answer, self.withdraw(item).await),
            Command::Compact { compact, answer } => {
                let doing = "compact the conversation";
                if let Some(answer) = self.idle_for(answer, doing) {
                    self.compact(compact, Owed::new(answer, doing)).await;
                }
            }
            Command::Rewind {
                to,
                unless_changed,
                answer,
            } => {
                let doing = "rewind the conversation";
                if let Some(answer) = self.idle_for(answer, doing) {
                    self.rewind(Owed::new(answer, doing), to, unless_changed);
                }
            }
            Command::Fork { fork, answer } => {
                let doing = "fork the session";
                if let Some(answer) = self.idle_for(answer, doing) {
                    self.fork(Owed::new(answer, doing), fork);
                }
            }
            Command::Export { answer } => {
                if let Some(answer) = self.idle_for(answer, "export the session") {
                    self.export(answer);
                }
            }
            Command::Transcript { answer } => {
                if let Some(answer) = self.idle_for(answer, "export the session") {
                    self.transcript(answer);
                }
            }
            Command::Delete { answer } => {
                if let Some(answer) = self.idle_for(answer, "delete the session") {
                    self.delete(answer).await;
                }
            }
            Command::Wake => self.wake(WakeOn::ItemsOrOutcomes).await,
            Command::Arrived { item, answer } => self.arrived(item, answer).await,
            Command::ToolsChanged => self.tools_changed(),
            Command::InterruptsWaiting { items } => self.interrupts_wait(&items),
            Command::Renamed(renaming) => self.renamed(renaming),
            Command::RenamesServed => self.renames_served().await,
            Command::Refit => self.refit().await,
            Command::Swept => self.swept().await,
            Command::Mirror(event) => self.mirrored(event),
            Command::Release {
                leave,
                undelivered,
                answer,
            } => {
                self.release(leave, undelivered, Some(answer));
                // What runs in the background is stopped with the turn, and waited for as the turn
                // is, so a shutdown's sessions end within its one grace.
                self.stop_runs_released().await;
            }
            Command::CancelRun { task, answer } => reply(answer, self.cancel_run(task).await),
            Command::CancelSchedule { id, answer } => {
                reply(answer, self.cancel_schedule(id).await);
            }
            Command::StopRuns { answer } => reply(answer, Ok(self.cancel_every_run().await)),
            #[cfg(test)]
            Command::AbortTurn => match self.flight() {
                Some(Flight::Turn(TurnFlight {
                    task: Task::Running(task),
                    ..
                })) => task.abort(),
                Some(Flight::Edit(edit)) => edit.task.0.abort(),
                _ => {}
            },
            #[cfg(test)]
            Command::AbortAfterTheTake => self.abort_after_the_take = true,
            #[cfg(any(test, feature = "testing"))]
            Command::StallForTest { until } => {
                if until.await.is_err() {
                    tracing::debug!("a test let a stalled session go by dropping its stall");
                }
            }
            #[cfg(any(test, feature = "testing"))]
            Command::HoldFlightForTest { reached, until } => {
                self.hold = Some(Hold { reached, until });
            }
            #[cfg(test)]
            Command::HoldAtForTest { at, reached, until } => {
                self.held.push((at, Hold { reached, until }));
            }
            #[cfg(test)]
            Command::HoldChildrenForTest { until } => self.children.hold_for_test(until),
        }
    }

    // The commands.

    /// Admit a turn, in this order: the session must be idle, the process must lend it a slot,
    /// the session's profile and project must resolve, and the engine's own admission, which is
    /// the first thing the turn's task does, must pass. `start` is answered once the engine has:
    /// with the turn's id when it announces the turn, with its refusal when its task ends before
    /// that.
    async fn start(&mut self, turn: NewTurn, answer: Answer<TurnAdmitted>) {
        match &self.state {
            State::Busy { .. } => return reply(answer, Err(self.busy("start a turn"))),
            State::Closing { .. } => return reply(answer, Err(MekaError::SessionClosed)),
            State::Idle { .. } => {}
        }
        let NewTurn {
            input,
            origin,
            if_unanswered,
            held,
        } = turn;
        let (source, opened_on) = match origin {
            TurnOrigin::Person => (TurnSource::Client, OpenedOn::Nothing),
        };
        let opening = Opening {
            prepared: Prepared::Input(input.into_engine().retaining(if_unanswered)),
            source,
            opened_on,
            origin: Origin::Person,
            held,
            called: None,
        };
        // A person's turn refused at the cap waits for nothing: the person is told.
        match self.admit(opening, None).await {
            Ok(()) => {
                if let Some(flight) = self.turn_flight() {
                    flight.turn.admitted = Some(answer);
                }
            }
            Err(refused) => reply(answer, Err(refused)),
        }
    }

    /// Take a slot, resolve what the turn runs on, and run `opening` on a task of its own, the
    /// session idle: the engine's own admission is the task's first act. A refusal comes before
    /// the turn's task exists, gives the slot back, and is told to nobody but the caller.
    /// `waiter` is the session, when a slot is all its own work lacks.
    async fn admit(&mut self, opening: Opening, waiter: Option<&SessionHandle>) -> Result<()> {
        if !matches!(self.state, State::Idle { .. }) {
            return Err(self.busy("start a turn"));
        }
        let slot = self.slots.take(waiter)?;
        // A sub-agent's profile is the one its parent's call resolved as it built it.
        if !matches!(opening.origin, Origin::Parent) {
            self.resolve_at_admission().await?;
        }
        let State::Idle { conversation } = &mut self.state else {
            return Err(self.busy("start a turn"));
        };
        let conversation = conversation.take();
        let Opening {
            prepared,
            source,
            opened_on,
            origin,
            held,
            called,
        } = opening;
        #[cfg(any(test, feature = "testing"))]
        let hold = match prepared {
            Prepared::Compaction(_) => self.hold.take(),
            Prepared::Input(_) | Prepared::Outcomes => None,
        };
        let id = Uuid::new_v4();
        let ledger = TurnLedger::default();
        let (cancellation, work) = match called {
            Some((cancellation, work)) => (cancellation, Some(work)),
            None => (TurnCancellation::new(), None),
        };
        let task = tokio::spawn(run_turn(
            Arc::clone(&self.agent),
            Arc::clone(&self.arrivals),
            self.store.clone(),
            conversation,
            Begun {
                prepared,
                id,
                held,
                work,
                ledger: ledger.clone(),
                #[cfg(any(test, feature = "testing"))]
                hold,
            },
            cancellation.clone(),
        ));
        self.state = State::Busy {
            flight: Box::new(Flight::Turn(TurnFlight {
                turn: Turn {
                    id,
                    source,
                    opened_on,
                    origin,
                    held,
                    cancellation,
                    ledger,
                    _slot: slot,
                    admitted: None,
                    compacted: None,
                    row: None,
                    announced: false,
                    ended: None,
                    given_up: false,
                    spent: tree_spend(&self.agent),
                },
                task: Task::Running(task),
            })),
        };
        // Shown busy once it is announced: the engine may still refuse it.
        self.active();
        Ok(())
    }

    /// The session's profile and project as its row names them now (the row is the carrier: what
    /// a turn runs on is what its row bills, and another process may move a resident row, as a
    /// rename does), resolved against the installation as it is configured now and applied to what
    /// the turn reads: an edit of the profile reaches the session here. A session with no row yet
    /// resolves what it holds. The one place a turn's profile is resolved; a turn whose profile
    /// its caller has resolved already, a child's, goes around it.
    async fn resolve_at_admission(&mut self) -> Result<()> {
        let (profile, project) = match self.id.get().copied() {
            Some(id) => {
                let gone = || MekaError::SessionNotFound(id);
                let profile = self.store.recorded_profile(id).await?.ok_or_else(gone)?;
                let project = self.store.recorded_project(id).await?.ok_or_else(gone)?;
                (profile, (!project.is_empty()).then_some(project))
            }
            None => (self.settings.profile.clone(), self.settings.project.clone()),
        };
        let resolved = match self.profiles.resolve(&profile).await {
            // The row names a profile this process has not read from the file: another process's
            // act moved the row under the session, or a rename made here moved the row and the
            // session together and was not served. Either way only reading the file again
            // serves the name.
            Err(MekaError::ProfileNotConfigured { name, .. })
                if name == profile
                    && (profile != self.settings.profile || self.profile_unserved) =>
            {
                return Err(MekaError::ProfileNotServed { name });
            }
            resolved => resolved?,
        };
        self.profile_unserved = false;
        if let Some(name) = &project {
            self.store.require_project(name).await?;
        }
        self.agent.set_provider(resolved);
        self.show_gauge();
        self.agent.set_project(project.clone());
        if self.settings.profile == profile && self.settings.project == project {
            return Ok(());
        }
        // Shown with the turn's start, which follows.
        self.settings.profile = profile;
        self.settings.project = project;
        match self.record().await {
            Ok(record) => self.publish(Event::Session(Box::new(record))),
            Err(error) => tracing::warn!("failed to read the session's row after a move: {error}"),
        }
        Ok(())
    }

    /// Take `renaming`, made in the installation and on the rows, where the session holds the old
    /// name: in its engine's cell, which only this task writes, wherever the cell holds it, a
    /// fallback serving the turn included; and in its settings, its record told once the rename is
    /// served ([`Self::renames_served`]), never before: until then the process may not serve the
    /// name it holds. Busy or not, as the row moved under it: what a reply records names the
    /// profile from now on, and the turn in flight keeps the provider it was admitted on.
    fn renamed(&mut self, renaming: Renaming) {
        if let Renaming::Profile { from, to } = &renaming {
            self.agent.cells().profile.rename_profile(from, to);
        }
        match renaming {
            Renaming::Profile { from, to } if self.settings.profile == from => {
                self.settings.profile = to;
                self.profile_unserved = true;
            }
            Renaming::Project { from, to }
                if self.settings.project.as_deref() == Some(from.as_str()) =>
            {
                self.agent.set_project(Some(to.clone()));
                self.settings.project = Some(to);
            }
            Renaming::Profile { .. } | Renaming::Project { .. } => return,
        }
        self.show();
        self.rename_untold = true;
    }

    /// The installation may have been served again: the record is told when what its profile
    /// serves is no longer what the last record handed out said, so a host that holds the record
    /// refuses an attachment by what is served now. A rename taken and not served yet is told
    /// once a serving serves the name it holds, its own or a later one: until then the record
    /// would name a profile the process may not serve. A name a rename gave the session is unserved
    /// only until a serving knows it, whether or not a turn ran since: lost after that, it is not
    /// configured, which reading the file again does not change. A name the session holds that the
    /// configuration lost to a rename another process made is replaced by the one its row holds
    /// ([`Self::take_the_name_its_row_holds`]), and the record told.
    async fn refit(&mut self) {
        if self.rename_untold || self.profile_unserved {
            // The configuration served now knows the name or not, whichever serving it came from.
            let unserved = matches!(
                self.profiles.resolve(&self.settings.profile).await,
                Err(MekaError::ProfileNotConfigured { .. })
            );
            if !unserved {
                self.profile_unserved = false;
            }
            if self.rename_untold {
                if !unserved {
                    self.renames_served().await;
                }
                return;
            }
        }
        let renamed = self.take_the_name_its_row_holds().await;
        if !renamed && self.profiles.fit(&self.settings.profile) == self.fit_told {
            return;
        }
        match self.record().await {
            Ok(record) => self.publish(Event::Session(Box::new(record))),
            Err(error) => {
                tracing::warn!("failed to read the session's row after a serving: {error}")
            }
        }
    }

    /// Take the name the session's row holds for its profile, where the configuration served now
    /// has that one and not the one the session holds: another process renamed the profile, which
    /// moves the rows and tells no session here, and this process has read the file since. Taken
    /// as a rename made here is ([`Self::renamed`]), in the settings and wherever the engine's
    /// cell holds the old name, so the turn in flight keeps the provider it was admitted on and
    /// the next admission resolves the name both now hold. Whether it took one.
    ///
    /// Never for a name a rename made here gave the session: its row holds that name too, and a
    /// serving that does not know it yet is no sign the row moved.
    async fn take_the_name_its_row_holds(&mut self) -> bool {
        let serves = |fit: ProfileFit| fit.reads_images.is_some();
        if self.profile_unserved || serves(self.profiles.fit(&self.settings.profile)) {
            return false;
        }
        let Some(id) = self.id.get().copied() else {
            return false;
        };
        let recorded = match self.store.recorded_profile(id).await {
            Ok(Some(recorded)) => recorded,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!("failed to read the profile session {id}'s row names: {error}");
                return false;
            }
        };
        if recorded == self.settings.profile || !serves(self.profiles.fit(&recorded)) {
            return false;
        }
        self.agent
            .cells()
            .profile
            .rename_profile(&self.settings.profile, &recorded);
        self.settings.profile = recorded;
        self.show();
        true
    }

    /// A retention sweep the process ran took rows of the session's history: told to the
    /// observers as the session's own sweep at a turn's start tells it.
    async fn swept(&mut self) {
        if let Some(session) = self.id.get().copied() {
            self.take(Report::Swept { session }).await;
        }
    }

    /// The renames taken are served: the record, which they changed, is told, once.
    async fn renames_served(&mut self) {
        if !std::mem::take(&mut self.rename_untold) {
            return;
        }
        match self.record().await {
            Ok(record) => self.publish(Event::Session(Box::new(record))),
            Err(error) => {
                tracing::warn!("failed to read the session's row after a rename: {error}")
            }
        }
    }

    /// Stop the turn in flight for `reason`: a dead one being settled has nothing left to stop,
    /// and is the turn that was running all the same.
    fn stop(&mut self, named: Option<Uuid>, reason: CancelReason) -> Result<Stopped> {
        let Some(flight) = self.turn_flight() else {
            return Ok(Stopped { turn: None });
        };
        let running = flight.turn.id;
        if let Some(named) = named
            && named != running
        {
            return Err(MekaError::TurnMismatch { named, running });
        }
        flight.turn.cancellation.cancel(reason);
        Ok(Stopped {
            turn: Some(running),
        })
    }

    /// The session as it is now, its row read from the store.
    async fn status(&mut self) -> Result<SessionStatus> {
        let record = self.record().await?;
        Ok(SessionStatus {
            record,
            state: self.state(),
            tasks_running: self.runs.unstopped(),
            children_at_work: self.children.count(),
            spend: self.agent.session_stats_snapshot(),
            effort: self.agent.resolved_effort(),
        })
    }

    /// A subscription whose first event is the session as it is now, built in the same step as the
    /// reader it puts in front of, so nothing is published between the two. The row is read ahead
    /// of that step: only this task publishes, so nothing is published while it waits either.
    async fn attach(&mut self, observer: Observer) -> Result<Subscription> {
        // Where every attach converges: a sub-agent's prompts and files are its root's, and its
        // residency its parent's, so an observer of it may only watch.
        if let Some(call) = &self.parent_call
            && !observer.only_watches()
        {
            let terms = meka_store::SpawnTerms {
                parent: Some(call.parent),
            };
            return Err(MekaError::SessionNotDrivable(format!(
                "{}; an observer of it only watches",
                terms.describe(call.child)
            )));
        }
        self.prompts.may_attach(&observer)?;
        let record = self.record().await?;
        let snapshot = self.snapshot(record, self.publisher.last_issued());
        let reader = self.publisher.attach(observer.reads_from);
        // In the step the reader is attached in, so nothing is published to it bounded.
        let reader = if observer.misses_nothing {
            reader.missing_nothing()
        } else {
            reader
        };
        let subscription = Subscription::new(snapshot, reader);
        let holds_no_turn = observer.holds_no_turn;
        self.observers.insert(subscription.id(), observer);
        self.prompts.attached(subscription.id(), &self.observers);
        self.show_reasoning_if_anyone_does();
        if !holds_no_turn {
            self.abandon_at = None;
        }
        Ok(subscription)
    }

    fn detached(&mut self, observer: ObserverId) {
        self.observers.remove(&observer);
        self.prompts.detached(observer, &self.observers);
        self.show_reasoning_if_anyone_does();
        self.abandon_if_nobody_is_attached();
        // Said here, once the leave is served, never where the reader drops: until this step the
        // session acts as if the observer were still attached.
        if let Some(session) = self.id.get() {
            let holding = self
                .observers
                .values()
                .filter(|observer| !observer.holds_no_turn)
                .count();
            tracing::debug!("session {session}: an observer left; {holding} still hold its turn");
        }
    }

    // Prompts.

    /// Take a question the session's work asks: answered at once, or its prompt opened, as
    /// [`Prompts::ask`] decides. One asked off every work's own task is the turn in flight's once
    /// that turn is announced: one still waiting for the engine's admission has run no call, so
    /// the question cannot be its own, and the engine may yet refuse it.
    fn asked(&mut self, ask: Ask) {
        let current = self
            .turn_flight()
            .filter(|flight| flight.turn.announced)
            .map(|flight| CurrentTurn {
                turn: flight.turn.id,
                held: flight.turn.held,
                stop: flight.turn.cancellation.token().clone(),
            });
        let closing = matches!(self.state, State::Closing { .. });
        let now = self.store.clock().now();
        if let Some(event) = self
            .prompts
            .ask(ask, now, current, closing, &self.observers)
        {
            self.publish(event);
        }
    }

    /// Answer `prompt` with `given`, as the observer `by`, or on the client's behalf for none.
    fn answer_prompt(
        &mut self,
        by: Option<ObserverId>,
        prompt: PromptId,
        given: PromptAnswer,
    ) -> Result<()> {
        let (answered, closed) = match by {
            Some(by) => self.prompts.answer(by, prompt, given, &self.observers),
            None => self.prompts.answer_for_the_client(prompt, given),
        };
        if let Some(event) = closed {
            self.publish(event);
        }
        answered
    }

    fn prompt_due(&mut self, due: Due) {
        for event in self.prompts.settle(due) {
            self.publish(event);
        }
    }

    /// The tools the session's turns may call, as its registry lists them now.
    fn tools(&self) -> Result<Vec<ToolEntry>> {
        if matches!(self.state, State::Closing { .. }) {
            return Err(MekaError::SessionClosed);
        }
        Ok(self
            .agent
            .tool_registry()
            .tool_catalog()
            .into_iter()
            .map(|(name, description, permission, deferred)| ToolEntry {
                name,
                description,
                permission,
                deferred,
            })
            .collect())
    }

    /// Have the MCP client's listings staged on the registry from now on, wherever they arrive and
    /// whatever the session is doing, in place of the client writing the registry, which it did
    /// while the session was built, so the servers' tools are in it before anything is served.
    /// Done ahead of everything else the session does; the listings the client hands over as it
    /// subscribes are what the registry holds already.
    async fn follow_the_client(&mut self) {
        let registry = self.agent.tool_registry();
        if !self.follows_the_client {
            return;
        }
        let Some(manager) = registry.mcp_manager() else {
            return;
        };
        let (stage, itself) = (registry.clone(), self.itself.clone());
        // On whatever task tells it, this one as it subscribes, under what the client holds while
        // it tells its observers: a stage held for a push, and a send, which never waits and to a
        // session that is gone is nothing.
        let forward = move |server: &str, tools: &meka_mcp::ServerTools| {
            meka_tools::mcp_adapter::stage_listing(&stage, server, tools);
            if let Some(mailbox) = itself.upgrade()
                && mailbox.send(Command::ToolsChanged).is_err()
            {
                tracing::debug!("a server's tools reached a session that is gone");
            }
        };
        self.following = Some(
            meka_tools::mcp_adapter::attach_session_follower(&manager, registry, forward).await,
        );
    }

    /// Take what the servers listed into the registry while the session is idle. A busy session
    /// leaves it staged, for the engine's next take or the flight's end; a leaving one, to nobody.
    fn tools_changed(&self) {
        if matches!(self.state, State::Idle { .. }) {
            self.agent.tool_registry().take_staged();
        }
    }

    // What waits for the session.

    /// Leave `item` for the session, published as the store has it. A key the same sender used
    /// before on this session answers the earlier item and publishes nothing.
    async fn enqueue(&mut self, item: NewInboxItem) -> Result<Enqueued> {
        if matches!(self.state, State::Closing { .. }) {
            return Err(MekaError::SessionClosed);
        }
        // An item is a row that names its session's.
        let Some(session) = self.id.get().copied() else {
            return Err(MekaError::SessionNotStored);
        };
        let enqueued = leave_item(&self.store, session, item).await?;
        #[cfg(any(test, feature = "testing"))]
        self.held_at(HeldAt::Enqueued).await;
        let item = &enqueued.item;
        if !enqueued.replayed {
            self.publish(Event::Inbox(InboxChange::arrived(item.clone(), None)));
        }
        // Left through the handle: the turn in flight is cut for it at once.
        if item.class == InboxClass::Interrupt && item.state() == InboxState::Pending {
            self.interrupts_wait(&[item.id]);
        }
        Ok(enqueued)
    }

    /// Take back `item`, one of this session's that still waits, answered as it is after; refused
    /// as the store answers for one that is not open here and for one already in the
    /// conversation.
    async fn withdraw(&mut self, item: Uuid) -> Result<InboxItem> {
        if matches!(self.state, State::Closing { .. }) {
            return Err(MekaError::SessionClosed);
        }
        // Ahead of every read, so the turn in flight is not cut for it meanwhile: one that is
        // not this session's, or no longer waits, is in no cut either, and a withdrawal that fails
        // leaves a waiting one to the next boundary's take.
        self.interrupts_dropped(&[item]);
        let Some(session) = self.id.get().copied() else {
            return Err(MekaError::InboxItemNotOpen { item });
        };
        owned_item(&self.store, session, item).await?;
        // A turn's write of the item holds the order across its write and its report, so the
        // withdrawal is told after what that write did and never between the two; what the
        // channel holds is taken meanwhile, since the turn's side may be waiting to send it.
        let _order = self.in_the_write_order().await;
        let after = take_back_item(&self.store, item).await?;
        self.publish(Event::Inbox(InboxChange::withdrawn(
            after.clone(),
            Withdrawal::Asked,
        )));
        Ok(after)
    }

    /// Take the sink's write order, reading the channel while waiting for it, since the turn's side
    /// may be waiting to send what it holds it for; then take what the channel holds, so a change
    /// the session makes now is told after every write the order was held for.
    async fn in_the_write_order(&mut self) -> tokio::sync::OwnedMutexGuard<()> {
        let order = Arc::clone(&self.write_order);
        #[cfg(any(test, feature = "testing"))]
        if order.try_lock().is_err() {
            self.held_at(HeldAt::OrderHeld).await;
        }
        let order = loop {
            tokio::select! {
                biased;
                held = Arc::clone(&order).lock_owned() => break held,
                Some(report) = self.reports.recv() => self.take(report).await,
            }
        };
        self.drain().await;
        order
    }

    /// Cancel schedule `id`, one of this session's, with the fires it had waiting: in the write
    /// order, so each fire is told after any change a turn's write made to it, and told once, as
    /// the cancel left it. A schedule gone by then is [`MekaError::ScheduleNotFound`].
    async fn cancel_schedule(
        &mut self,
        id: String,
    ) -> Result<meka_store::schedule::CanceledSchedule> {
        if matches!(self.state, State::Closing { .. }) {
            return Err(MekaError::SessionClosed);
        }
        let id = owned_schedule(&self.store, self.id.get().copied(), id).await?;
        let _order = self.in_the_write_order().await;
        let canceled = self
            .store
            .schedule_store()
            .delete_schedule(&id)
            .await?
            .ok_or(MekaError::ScheduleNotFound { id })?;
        for changed in canceled.withdrawn.iter().cloned() {
            if let Some(change) = InboxChange::when_its_state_changed(changed) {
                self.publish(Event::Inbox(change));
            }
        }
        Ok(canceled)
    }

    // The edits, and a compaction.

    /// `answer`, when the session may begin an edit or a compaction now: refused at once as closed
    /// while it closes, which its caller routes again behind the session's end, and as busy with
    /// `doing` while anything runs ([`Self::busy`]).
    fn idle_for<T>(&self, answer: Answer<T>, doing: &'static str) -> Option<Answer<T>> {
        let refused = match &self.state {
            State::Idle { .. } => return Some(answer),
            State::Busy { .. } => self.busy(doing),
            State::Closing { .. } => MekaError::SessionClosed,
        };
        reply(answer, Err(refused));
        None
    }

    /// What the session refuses `doing` with while something is in flight: a sub-agent's, that it
    /// is at work, since nothing outside its parent's call can stop its turn and a cancel is no
    /// remedy; an edit, that it runs, since no stop reaches it either; a turn, that it is to be
    /// stopped first.
    fn busy(&self, doing: &'static str) -> MekaError {
        match &self.parent_call {
            Some(call) => MekaError::SubagentAtWork { id: call.child },
            None if matches!(&self.state, State::Busy { flight } if matches!(**flight, Flight::Edit(_))) => {
                MekaError::EditInFlight { doing }
            }
            None => MekaError::TurnInFlight { doing },
        }
    }

    /// Compact the conversation between turns: a turn of its own, on a session whose row is
    /// written, admitted as a turn is, told only to its caller when it is refused before its row,
    /// and answered once it has ended.
    async fn compact(&mut self, compact: Compact, owed: Owed<Compacted>) {
        if self.id.get().is_none() {
            return owed.answer(Err(MekaError::SessionNotStored));
        }
        let opening = Opening {
            prepared: Prepared::Compaction(compact),
            source: TurnSource::Compaction,
            opened_on: OpenedOn::Nothing,
            origin: Origin::Compaction,
            held: false,
            called: None,
        };
        // Refused at the cap as a person's turn is: it waits for nothing.
        match self.admit(opening, None).await {
            Ok(()) => {
                if let Some(flight) = self.turn_flight() {
                    flight.turn.compacted = Some(owed);
                }
            }
            Err(refused) => owed.answer(Err(refused)),
        }
    }

    /// Rewind the conversation to `to`, unless it has moved past `unless_changed`, in memory and
    /// in its rows, on a task the conversation is lent to.
    fn rewind(&mut self, owed: Owed<Rewound>, to: RewindTo, unless_changed: Option<RowPosition>) {
        let Some(id) = self.id.get().copied() else {
            return owed.answer(Err(MekaError::SessionNotStored));
        };
        let (agent, store) = (Arc::clone(&self.agent), self.store.clone());
        self.begin_edit(Owing::Rewind(owed), move |conversation| async move {
            let mut conversation = match conversation {
                Some(conversation) => conversation,
                None => match read_again(&agent).await {
                    Ok(conversation) => conversation,
                    Err(error) => return (None, Box::new(Done::Rewound(Err(error)))),
                },
            };
            let rewound =
                edits::rewind_held(&agent, &store, id, &mut conversation, to, unless_changed).await;
            (Some(conversation), Box::new(Done::Rewound(rewound)))
        });
    }

    /// Copy the session as `fork` asks, on a task the conversation is lent to, unless its
    /// sub-agents are at work. Its lock is the session's own, so the store is told it holds the
    /// source.
    fn fork(&mut self, owed: Owed<ForkedCopy>, fork: Fork) {
        let Some(id) = self.id.get().copied() else {
            return owed.answer(Err(MekaError::SessionNotStored));
        };
        let children = self.children.count();
        if children > 0 {
            return owed.answer(Err(MekaError::ChildrenAtWork { children }));
        }
        let store = self.store.clone();
        let claimant = self.residency.claimant();
        self.begin_edit(Owing::Fork(owed), move |conversation| async move {
            let forked = edits::fork(&store, id, fork, SourceLock::HeldByCaller, claimant).await;
            (conversation, Box::new(Done::Forked(forked)))
        });
    }

    /// The session's archive, made from its rows on a task the conversation is lent to, so the
    /// session stands still for it.
    fn export(&mut self, answer: Answer<SessionExport>) {
        let Some(id) = self.id.get().copied() else {
            return reply(answer, Err(MekaError::SessionNotStored));
        };
        let store = self.store.clone();
        self.begin_edit(Owing::Export(answer), move |conversation| async move {
            let exported = meka_store::export::build_session_export(&store, id).await;
            (conversation, Box::new(Done::Exported(exported)))
        });
    }

    /// The session's transcript, read from its rows on a task the conversation is lent to, so the
    /// session stands still for it.
    fn transcript(&mut self, answer: Answer<Transcript>) {
        let Some(id) = self.id.get().copied() else {
            return reply(answer, Err(MekaError::SessionNotStored));
        };
        let store = self.store.clone();
        self.begin_edit(Owing::Transcript(answer), move |conversation| async move {
            let transcribed = edits::transcript(&store, id).await;
            (conversation, Box::new(Done::Transcribed(transcribed)))
        });
    }

    /// Delete the session: let go as a release lets it go, its runs stopped and waited for, and
    /// its rows deleted in [`Self::close`], once nothing of it runs any more, which answers. A
    /// session with no row has none to delete, and one with a sub-agent another holder has open is
    /// refused as locked before anything of it is let go or stopped.
    async fn delete(&mut self, answer: Answer<()>) {
        let Some(session) = self.id.get().copied() else {
            return reply(answer, Err(MekaError::SessionNotStored));
        };
        // Asked ahead of the release and of the runs' stop, which a refusal after them would
        // leave done. A child at work here holds its own lock, as each sub-agent under it does,
        // so those are asked in `close`, once the release below has ended them.
        let at_work = self.children.ids();
        let held = match self.store.lock_sub_agents(session, &at_work).await {
            Ok(held) => held,
            Err(refused) => return reply(answer, Err(refused)),
        };
        // Said as the delete is taken, ahead of anything it writes.
        tracing::debug!("session {session}: deleting");
        // Its children at work are no refusal, as they are a fork's (`ChildrenAtWork`): they are
        // let go with it, as its runs are stopped.
        self.release(Leave::ASKED, Undelivered::Stay, None);
        if let State::Closing { release, .. } = &mut self.state {
            release.deletes = Some(Deleting { answer, held });
        }
        self.stop_runs_released().await;
    }

    /// Lend the conversation to the task `work` makes of it, the session busy with an edit until
    /// the task hands it back and `owing` is answered. Begun on an idle session only.
    fn begin_edit<Work>(&mut self, owing: Owing, work: impl FnOnce(Option<Conversation>) -> Work)
    where
        Work: Future<Output = Edited> + Send + 'static,
    {
        let State::Idle { conversation } = &mut self.state else {
            tracing::warn!("an edit was begun on a session that is not idle");
            return owing.died();
        };
        let work = work(conversation.take());
        #[cfg(any(test, feature = "testing"))]
        let hold = self.hold.take();
        let task = tokio::spawn(async move {
            let edited = work.await;
            #[cfg(any(test, feature = "testing"))]
            if let Some(hold) = hold {
                hold.here().await;
            }
            edited
        });
        self.state = State::Busy {
            flight: Box::new(Flight::Edit(EditFlight {
                owing,
                task: EditTask(task),
                from: self.intake.published_through(),
            })),
        };
        self.show();
    }

    /// A record of the session `row` is, as the catalog reads one from a row.
    fn record_of(&self, row: SessionSummary) -> SessionRecord {
        let settings = settings_of(&row, &self.config);
        SessionRecord {
            profile: self.profiles.fit(&settings.profile),
            settings,
            row: Some(row),
        }
    }

    // What arrives while a turn runs.

    /// The interrupts `items` wait for the session: its turn's request in flight is cut for them.
    /// None while no turn is in flight, since a turn's opening takes what waits, and none the cell
    /// let go of in this flight, which a report read before that would put back.
    fn interrupts_wait(&mut self, items: &[Uuid]) {
        if self.turn_flight().is_none() {
            return;
        }
        let dropped = &self.dropped_interrupts;
        self.interrupts.send_if_modified(|waiting| {
            let before = waiting.len();
            for item in items {
                if !waiting.contains(item) && !dropped.contains(item) {
                    waiting.push(*item);
                }
            }
            waiting.len() != before
        });
    }

    /// The interrupts `items` wait no longer, as far as the turn in flight goes: taken, withdrawn,
    /// or found gone. None of them is put back in this flight.
    fn interrupts_dropped(&mut self, items: &[Uuid]) {
        for item in items {
            if !self.dropped_interrupts.contains(item) {
                self.dropped_interrupts.push(*item);
            }
        }
        self.interrupts.send_if_modified(|waiting| {
            let before = waiting.len();
            waiting.retain(|id| !items.contains(id));
            waiting.len() != before
        });
    }

    /// A round's boundary asks what has arrived: the steers and interrupts waiting now, but what
    /// the turn carries, and, when it asks, the outcomes ready ([`Self::ready_outcomes`]), which
    /// the turn holds from here. Read on this task, behind everything the
    /// engine said before asking; it changes no row. The interrupts the cell held are let go as
    /// the take begins, whatever the read then answers, so a cut that found nothing, or a read
    /// that failed, is not made again for the same one: what still waits is a later boundary's,
    /// which reads the store and not the cell. Every interrupt the take answers is let go too, so
    /// a report read before its stamp does not put it in the cell.
    async fn answer_take(&mut self, take: Take) {
        let Take {
            carried,
            outcomes,
            answer,
        } = take;
        let held: Vec<Uuid> = self
            .interrupts
            .borrow()
            .iter()
            .filter(|id| !carried.contains(id))
            .copied()
            .collect();
        self.interrupts_dropped(&held);
        let mut arrived = Arrived::default();
        if let Some(session) = self.id.get().copied() {
            let read = self
                .store
                .inbox_store()
                .take_pending(
                    session,
                    &[InboxClass::Steer, InboxClass::Interrupt],
                    self.store.clock().now(),
                )
                .await;
            match read {
                Ok(mut items) => {
                    items.retain(|item| !carried.contains(&item.id));
                    let taken: Vec<Uuid> = items
                        .iter()
                        .filter(|item| item.class == InboxClass::Interrupt)
                        .map(|item| item.id)
                        .collect();
                    self.interrupts_dropped(&taken);
                    arrived.items = items;
                }
                Err(error) => {
                    tracing::warn!("failed to read the inbox at a round boundary: {error}");
                }
            }
            if outcomes {
                arrived.outcomes = self.ready_outcomes().await;
            }
        }
        if answer.send(arrived).is_err() {
            tracing::debug!("a turn stopped waiting for what its boundary takes");
        }
        #[cfg(any(test, feature = "testing"))]
        self.abort_after_the_take_if_asked();
    }

    /// A turn's opening asks for the outcomes ready to ride with it, as its task asks the engine's
    /// readiness first: read as a boundary's take reads them.
    async fn answer_claim(&mut self, answer: oneshot::Sender<Vec<BackgroundTask>>) {
        let ready = self.ready_outcomes().await;
        send_back(answer, ready);
        #[cfg(any(test, feature = "testing"))]
        self.abort_after_the_take_if_asked();
    }

    /// The session's outcomes ready, as their rows stand, for the turn in flight to carry: one
    /// read while the session closes leaves out the tasks a release stopped. The read writes
    /// nothing and tells nothing. An outcome is delivered by the save of the message that carries
    /// its report, in that save's transaction, so a turn that ends before then, refused, failed,
    /// stopped or dead with its process, leaves the outcome ready as it was; until then the turn
    /// holds it in its ledger, where only this process, which holds the session's lock, reads.
    async fn ready_outcomes(&self) -> Vec<BackgroundTask> {
        let leaving_out = match &self.state {
            State::Closing { release, .. } => release.stopped_tasks.as_slice(),
            _ => &[],
        };
        let Some(session) = self.id.get().copied() else {
            return Vec::new();
        };
        match self
            .store
            .background_store()
            .list_undelivered_background_tasks(session)
            .await
        {
            Ok(mut ready) => {
                ready.retain(|task| !leaving_out.contains(&task.id));
                ready
            }
            Err(error) => {
                tracing::warn!("failed to load background task outcomes: {error}");
                Vec::new()
            }
        }
    }

    /// Hand the session's outcomes ready back to whoever let the session go, which shows them
    /// itself: listed, stamped delivered with no message carrying them, and each row the stamp
    /// answered told. What the stamp won, as it left the rows; the tasks a release stopped are
    /// left out.
    async fn hand_back_ready_outcomes(&mut self) -> Vec<BackgroundTask> {
        let ids: Vec<String> = self
            .ready_outcomes()
            .await
            .into_iter()
            .map(|task| task.id)
            .collect();
        let delivered = match self
            .store
            .background_store()
            .mark_background_tasks_delivered(&ids)
            .await
        {
            Ok(delivered) => delivered,
            Err(error) => {
                tracing::warn!("failed to stamp background outcomes as delivered: {error}");
                return Vec::new();
            }
        };
        for row in &delivered {
            self.told(row.clone());
        }
        delivered
    }

    /// Abort the running turn's task when a test asked for that once the next take or opening's
    /// claim was answered.
    #[cfg(any(test, feature = "testing"))]
    fn abort_after_the_take_if_asked(&mut self) {
        if std::mem::take(&mut self.abort_after_the_take)
            && let Some(TurnFlight {
                task: Task::Running(task),
                ..
            }) = self.turn_flight()
        {
            task.abort();
        }
    }

    /// Open a turn for the work that waits for the session, when it is idle, open, and the process
    /// opens turns for it: items tried before and waited for past the ceiling are given up on
    /// first, then a turn opens on the items that wait, or, when none does and `on` allows it, on
    /// the outcomes that are ready. A wake sent to the session, and the one after a turn that ended
    /// well or opened on nothing, allows them; the one after a turn that failed, died or was
    /// stopped does not, and a turn stopped by its holder going sends none. Items queued through
    /// another door are announced by whoever sends the wake, but for a fire this process queued and
    /// nobody has told, which is told here, ahead of the turn it opens or of being given up on.
    async fn wake(&mut self, on: WakeOn) {
        if !self.opens_turns || !matches!(self.state, State::Idle { .. }) {
            return;
        }
        let Some(session) = self.id.get().copied() else {
            return;
        };
        let now = self.store.clock().now();
        let pending = match self
            .store
            .inbox_store()
            .take_pending(session, &[], now)
            .await
        {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!("failed to read the inbox of session {session}: {error}");
                return;
            }
        };
        // Ahead of the turn, and of giving up on any: the store's poll can send this wake before
        // the message that says a fire was queued arrives, and an occurrence that joins a fire
        // waiting past the ceiling is given up on as it is read.
        self.tell_untold_fires(&pending);
        // The ceiling bounds retrying, not queueing: an item never tried is not expired by it.
        let ceiling = self.inbox_retry_ceiling;
        let (expired, pending): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .partition(|item| item.attempts > 0 && past_ceiling(now, item, ceiling));
        for item in &expired {
            self.give_up(item, ceiling_reason(item.attempts, ceiling), None)
                .await;
        }
        let opening = match meka_agent::TurnInput::inbox(pending.clone()) {
            Ok(input) => {
                let items = pending.iter().map(|item| item.id).collect();
                let (source, opened_on) = match meka_base::inbox::fired_schedules(&pending) {
                    Some(schedules) => (TurnSource::Schedule, OpenedOn::Schedules {
                        items,
                        schedules,
                    }),
                    None => (TurnSource::Inbox, OpenedOn::Inbox { items }),
                };
                let taken = InboxTaken::default();
                Opening {
                    prepared: Prepared::Input(
                        input
                            .retaining(PromptRetention::Withdraw)
                            .telling(taken.clone()),
                    ),
                    source,
                    opened_on,
                    origin: Origin::Inbox {
                        offered: pending,
                        taken,
                    },
                    held: false,
                    called: None,
                }
            }
            // No item waits.
            Err(_) if on == WakeOn::ItemsOrOutcomes && self.outcomes_ready(session).await => {
                Opening {
                    prepared: Prepared::Outcomes,
                    source: TurnSource::Background,
                    opened_on: OpenedOn::Nothing,
                    origin: Origin::Outcomes,
                    held: false,
                    called: None,
                }
            }
            Err(_) => return,
        };
        let offered = match &opening.origin {
            Origin::Inbox { offered, .. } => offered.clone(),
            Origin::Person | Origin::Outcomes | Origin::Compaction | Origin::Parent => Vec::new(),
        };
        let itself = self.itself();
        match self.admit(opening, itself.as_ref()).await {
            Ok(()) => {}
            // At the process's cap the work waits as it is, and the slot given back wakes the
            // session; while the process leaves, it waits for whoever serves the session next.
            Err(refused @ (MekaError::TooManyTurns { .. } | MekaError::Leaving)) => {
                tracing::debug!("the work waiting for session {session} waits: {refused}");
            }
            // Refused for what it runs on: its items wait the longest, so whoever waits for them
            // hears once the ceiling gives up on them.
            Err(refused) => {
                tracing::debug!("the work waiting for session {session} is put off: {refused}");
                let ceiling = self.inbox_retry_ceiling;
                let stated = self.stated(&refused);
                for change in
                    put_off_for_the_longest_wait(&self.store, &offered, ceiling, stated).await
                {
                    self.publish(Event::Inbox(change.failed(&refused)));
                }
            }
        }
    }

    /// The process queued the fire `item` for the session: told here unless a take told it first
    /// ([`Self::tell_untold_fires`]), so a reader sees the fire ahead of the turn it opens, then
    /// the wake, and `answer` says whether that was settled. A busy session is only told: its turn
    /// takes the fire at its next pause, or the wake at its end opens one on it. A closing session
    /// tells nothing and wakes nothing: whoever sent it tells it, as a fire handed to nobody.
    async fn arrived(&mut self, item: Uuid, answer: Answer<()>) {
        if matches!(self.state, State::Closing { .. }) {
            return reply(answer, Err(MekaError::SessionClosed));
        }
        match self.store.inbox_store().get(item).await {
            Ok(Some(found)) => {
                self.tell_untold_fires(std::slice::from_ref(&found));
                reply(answer, Ok(()));
            }
            // Gone under that id, as when an occurrence that joined the fire gave it another,
            // which it is told under: nobody is to tell it under this one.
            Ok(None) => {
                self.store.scheduler_memory().forget_untold_fire(item);
                reply(answer, Ok(()));
            }
            // Its note stays, for whoever takes the fire next: the wake below if it can read it,
            // or whoever is answered.
            Err(error) => {
                tracing::warn!("failed to read inbox item {item}: {error}");
                reply(answer, Err(error));
            }
        }
        self.wake(WakeOn::ItemsOrOutcomes).await;
    }

    /// Tell each fire among `items` that this process queued and nobody has told, as arrived
    /// ([`InboxChange::untold_fire`]): where the session reads what waits to open a turn on it,
    /// and where it is handed a fire. A fire a turn's own write takes first is told by that write,
    /// ahead of its report ([`super::sink::Sink`]).
    fn tell_untold_fires(&mut self, items: &[InboxItem]) {
        for item in items {
            if let Some(change) = InboxChange::untold_fire(self.store.scheduler_memory(), item) {
                self.publish(Event::Inbox(change));
            }
        }
    }

    /// The session's own handle, which whatever wakes it holds while it waits.
    fn itself(&self) -> Option<SessionHandle> {
        self.itself
            .upgrade()
            .map(|mailbox| SessionHandle::new(mailbox, Arc::clone(&self.id), self.live.subscribe()))
    }

    /// Whether an outcome waits that earns a turn of its own: one that wakes a host, on a session
    /// that runs background work.
    async fn outcomes_ready(&self, session: Uuid) -> bool {
        if !self.agent.background_enabled() {
            return false;
        }
        match self
            .store
            .background_store()
            .list_undelivered_background_tasks(session)
            .await
        {
            Ok(ready) => ready.iter().any(|task| task.status.wakes_a_host()),
            Err(error) => {
                tracing::warn!("failed to list the outcomes of session {session}: {error}");
                false
            }
        }
    }

    /// What becomes of the work a turn was opened for, now that it `ended`: one policy for every
    /// origin, by what that origin holds. A person's prompt is the engine's, by its retention, and
    /// so are the outcomes a turn held, which stay ready when no message of it carried them. Items
    /// a turn was opened on are delivered when it ended well, and untouched when it opened on
    /// nothing; what of them still waits is taken back when somebody stopped it, left for whoever
    /// serves the session next when the stop was its holder going, whether the turn then ended on
    /// the stop, failed or was given up on, put off with a growing delay when it failed in a way
    /// waiting can help, and given up on otherwise. Answers whether the store took every write
    /// this owed an item: an item whose write it refused still waits, due as it was, and a turn
    /// opened on it at once would be the same turn again, with nothing to pace it or count it.
    async fn settle_work(
        &mut self,
        origin: Origin,
        ended: std::result::Result<(), &MekaError>,
        reason: Option<CancelReason>,
    ) -> bool {
        let Origin::Inbox { offered, taken } = origin else {
            return true;
        };
        let error = match ended {
            Ok(()) | Err(MekaError::EmptyPrompt) => return true,
            Err(error) => error,
        };
        // A turn that was stopped is settled by why, however its task then ended: on the stop, on
        // a failure on the way to it, or given up on and dead.
        let stopped = match reason {
            // Nobody asked for the work to stop: what still waits is left for whoever serves the
            // session next.
            Some(reason) if reason.is_holder_gone() => return true,
            Some(_) => true,
            None => matches!(error, MekaError::Interrupted),
        };
        let Some(session) = self.id.get().copied() else {
            return true;
        };
        let waiting = self.waiting_of(session, &offered, &taken).await;
        let mut written = true;
        // Taken back rather than tried again: a stop that ran the same items again would not be
        // one.
        if stopped {
            for item in &waiting {
                written &= self
                    .take_back(
                        item.id,
                        "the turn opened on it was canceled".to_string(),
                        None,
                        None,
                        Withdrawal::TurnStopped,
                    )
                    .await;
            }
            return written;
        }
        if !inbox_retry_can_help(error) {
            let reason = format!(
                "the turn opened on it failed, and waiting would not change that: {}",
                self.worded(error)
            );
            for item in &waiting {
                written &= self.give_up(item, reason.clone(), Some(error)).await;
            }
            return written;
        }
        let ceiling = self.inbox_retry_ceiling;
        let attempts = offered.iter().map(|item| item.attempts).max().unwrap_or(0);
        let delay = inbox_retry_delay(attempts, error.resumes_after());
        let not_before = self.store.clock().now() + chrono_duration(delay);
        let stated = self.stated(error);
        let PutOff { changes, written } =
            put_off(&self.store, waiting, not_before, ceiling, stated).await;
        #[cfg(any(test, feature = "testing"))]
        self.held_at(HeldAt::PutOff).await;
        for change in changes {
            self.publish(Event::Inbox(change.failed(error)));
        }
        written
    }

    /// What of a turn's items still waits, as the store has them now: those its opening took, or
    /// those it was offered when it never opened, a fire under the id an occurrence that joined it
    /// gave it since. What the turn carried into the conversation does not wait, and what arrived
    /// since is not the turn's.
    async fn waiting_of(
        &self,
        session: Uuid,
        offered: &[InboxItem],
        taken: &InboxTaken,
    ) -> Vec<InboxItem> {
        let opened = taken.ids();
        match self
            .store
            .inbox_store()
            .take_pending(session, &[], self.store.clock().now())
            .await
        {
            Ok(mut waiting) => {
                waiting.retain(|item| {
                    if opened.is_empty() {
                        meka_agent::stands_for_any(item, offered)
                    } else {
                        opened.contains(&item.id)
                    }
                });
                waiting
            }
            Err(error) => {
                tracing::warn!(
                    "failed to read the inbox of session {session} after its turn: {error}"
                );
                offered.to_vec()
            }
        }
    }

    /// Give up on `item` for `reason`, which `failure` caused when one did. It records the error
    /// as the process states one on an item, and otherwise what an earlier attempt recorded.
    /// Answers whether the store took the write, as [`Self::take_back`] does.
    async fn give_up(
        &mut self,
        item: &InboxItem,
        reason: String,
        failure: Option<&MekaError>,
    ) -> bool {
        let error = failure
            .and_then(|failure| self.stated(failure))
            .or_else(|| item.last_error.clone());
        self.take_back(item.id, reason, error, failure, Withdrawal::GivenUp)
            .await
    }

    /// `error` as the process states an error on an item it puts off or gives up on: none when
    /// it states none.
    fn stated(&self, error: &MekaError) -> Option<String> {
        self.item_error_text.as_ref().map(|text| text(error))
    }

    /// `error` as the process words it in the reason of an item given up on for it: its own
    /// sentence when the process words none.
    fn worded(&self, error: &MekaError) -> String {
        super::process::worded(self.item_reason_text.as_ref(), error)
    }

    /// Withdraw the waiting item `id` for `reason`, recording `error` as why, and publish it when
    /// it was still waiting, as withdrawn for `withdrawal`, with `failure`, what caused it when
    /// something failed. Answers whether the store took the write: false when it refused it, the
    /// item still waiting as it was.
    async fn take_back(
        &mut self,
        id: Uuid,
        reason: String,
        error: Option<String>,
        failure: Option<&MekaError>,
        withdrawal: Withdrawal,
    ) -> bool {
        match self
            .store
            .inbox_store()
            .withdraw(id, Some(reason), error)
            .await
        {
            Ok(StoreWithdrawal::Withdrawn(Some(item))) => {
                let change = InboxChange::withdrawn(*item, withdrawal);
                self.publish(Event::Inbox(match failure {
                    Some(failure) => change.failed(failure),
                    None => change,
                }));
                true
            }
            Ok(_) => true,
            Err(error) => {
                tracing::warn!("failed to withdraw inbox item {id}: {error}");
                false
            }
        }
    }

    // The settings.

    /// Change settings, all or none, in this order: check every one, compare them with what the
    /// session holds, its labels as its row has them, write them to the row in one write when
    /// there is one, store each into what a turn reads in the order given, hold them, and publish
    /// one record. A refusal of any refuses all before anything is written, and nothing a turn
    /// reads moves before the write has landed, so a write the store refuses is a refused change
    /// with nothing applied, and no tool acts on a level that is then taken back. A write that
    /// lands is a change made, applied whatever the read of the row after it answers: a record
    /// whose row could not be read is handed over without one, and told again with its row once
    /// the row reads ([`Self::tell_the_record_owed`]). Changes to what the session already holds
    /// and its row already records write and publish nothing. No step emits or writes through the
    /// sink, whose channel only this task reads, so all of it runs on this task.
    async fn change(&mut self, changes: Vec<SettingChange>) -> Result<SessionRecord> {
        if matches!(self.state, State::Closing { .. }) {
            return Err(MekaError::SessionClosed);
        }
        let mut checked = Vec::with_capacity(changes.len());
        for change in changes {
            checked.push(self.check(change).await?);
        }
        // A label is the row's: another process sets one on a session held here without its
        // lock, so a change is compared with the labels the row has, which the session holds from
        // here on.
        let before = self.row().await?;
        if let Some(row) = &before {
            let labels = settings_of(row, &self.config);
            self.settings.title = labels.title;
            self.settings.pinned = labels.pinned;
            self.show();
        }
        let settings = Checked::held_all(&checked, &self.settings);
        // The session can hold what its row does not record: a name a rename gave it and not the
        // row, a level or a directory its opening took and could not write, the stand-in for a
        // recorded level the configuration excludes. A change to what it holds is then still a
        // change of the row, which is what the next opening and every other process read.
        let recorded = before
            .as_ref()
            .is_none_or(|row| Checked::recorded_all(&checked, row));
        if settings == self.settings && recorded {
            return Ok(SessionRecord {
                settings: self.settings.clone(),
                row: before,
                profile: self.fit(),
            });
        }
        let row = match self.id.get().copied() {
            Some(id) => {
                self.store
                    .update_session(id, Checked::patch_all(&checked))
                    .await?;
                match self.row().await {
                    Ok(row) => row,
                    Err(error) => {
                        tracing::warn!(
                            "failed to read the session's row after a change; its record is told \
                             again once the row reads: {error}"
                        );
                        self.record_owed_at = Some(Instant::now() + ROW_READ_AGAIN);
                        None
                    }
                }
            }
            // Held: the engine writes the row from the cells at the first turn, and the title and
            // the pin once it has ([`Self::row_written`]).
            None => None,
        };
        let moves_the_window = checked
            .iter()
            .any(|checked| matches!(checked, Checked::Profile(_)));
        for checked in checked {
            checked.apply(&self.agent);
        }
        if moves_the_window {
            self.show_gauge();
            // The profile it holds from here on is one this change resolved.
            self.profile_unserved = false;
        }
        self.settings = settings;
        self.show();
        let record = SessionRecord {
            settings: self.settings.clone(),
            row,
            profile: self.fit(),
        };
        self.publish(Event::Session(Box::new(record.clone())));
        Ok(record)
    }

    /// `change`, checked by the rule a dormant session's is checked by, against what this session
    /// holds: refused while anything is in flight for a setting that waits for idle, in the words
    /// of what is in flight ([`Self::busy`]).
    async fn check(&self, change: SettingChange) -> Result<Checked> {
        check_change(change, Checking {
            idle: matches!(self.state, State::Idle { .. }),
            // The cell's own set, the one its every other setter refuses by.
            enabled: self.agent.cells().permission.enabled(),
            profiles: self.profiles.as_ref(),
            store: &self.store,
            session: self.id.get().copied(),
        })
        .await
        .map_err(|refused| match refused {
            MekaError::TurnInFlight { doing } => self.busy(doing),
            refused => refused,
        })
    }

    /// Read the row again for the change whose record went out without it, and tell the record
    /// with it, which reaches the feeds that tell a record by its row, the process stream among
    /// them. A row that still cannot be read is read again, at the same pace, until it is.
    async fn tell_the_record_owed(&mut self) {
        self.record_owed_at = None;
        match self.record().await {
            Ok(record) => self.publish(Event::Session(Box::new(record))),
            Err(error) => {
                tracing::debug!("failed again to read the session's row after a change: {error}");
                self.record_owed_at = Some(Instant::now() + ROW_READ_AGAIN);
            }
        }
    }

    /// The session's row as the store has it now, or none before it is written.
    async fn row(&mut self) -> Result<Option<SessionSummary>> {
        let Some(id) = self.id.get().copied() else {
            return Ok(None);
        };
        let row = self
            .store
            .session_info(id)
            .await?
            .ok_or(MekaError::SessionNotFound(id))?;
        Ok(Some(row))
    }

    /// The session's record now: what it holds, and its row as the store has it.
    async fn record(&mut self) -> Result<SessionRecord> {
        let row = self.row().await?;
        Ok(SessionRecord {
            settings: self.settings.clone(),
            row,
            profile: self.fit(),
        })
    }

    /// What its profile serves now, kept as what the record it goes into tells.
    fn fit(&mut self) -> ProfileFit {
        self.fit_told = self.profiles.fit(&self.settings.profile);
        self.fit_told.clone()
    }

    /// The journal reported the session's row, written from the cells: the title and the pin held
    /// until now are written to it, and the record is published, the first with a row, before
    /// anything later in the channel is taken, so ahead of the turn's start. A write of them that
    /// fails made no change, so the session holds them no longer and the record says so: the same
    /// title or pin set again is then a change, and is written.
    async fn row_written(&mut self, id: Uuid) {
        self.know_id(id);
        let held = SessionPatch {
            title: self.settings.title.clone().map(Some),
            pinned: self.settings.pinned.then_some(true),
            ..SessionPatch::default()
        };
        if let Err(error) = self.store.update_session(id, held).await {
            tracing::warn!(
                "failed to write the title and the pin held for session {id}; they are let go: \
                 {error}"
            );
            self.settings.title = None;
            self.settings.pinned = false;
            self.show();
        }
        match self.record().await {
            Ok(record) => self.publish(Event::Session(Box::new(record))),
            Err(error) => tracing::warn!("failed to read the row of session {id}: {error}"),
        }
    }

    /// What the row says as the session opens, read before anything is served. What has been told
    /// of the title starts from it: the conversation in memory cannot say, since after a
    /// compaction it can hold none of the words the row's title is drawn from. And so does the
    /// last turn's end a late observer is handed ([`Self::keep_the_recorded_end`]).
    async fn read_the_row_at_open(&mut self) {
        let row = match self.row().await {
            Ok(row) => row,
            Err(error) => {
                tracing::warn!(
                    "failed to read the session's row as it opens; its title is told at the next \
                     prompt, and its last turn's end to nobody who missed it: {error}"
                );
                None
            }
        };
        self.title_told = row.as_ref().is_some_and(|row| !row.title.is_empty());
        if let Some(turn) = row.and_then(|row| row.last_turn) {
            self.keep_the_recorded_end(turn).await;
        }
    }

    /// Keep how the latest turn ended, as its row records it, for an observer that missed its end
    /// before the session was let go or its process ended: kept under the id before the first this
    /// opening issues, so a reader resuming from an id of an earlier opening is handed it, and one
    /// resuming from it is not handed it again. What only the live end knows is not on the turn's
    /// record: the error's own text, what the provider said about the last reply's stop, which
    /// that reply's record holds, and what the tree spent beside the turn, for which the turn's
    /// own spend stands. Whether its prompt was taken back is whether the context holds no
    /// row of the turn, which is what a reader that shows the context goes by. A turn its row
    /// leaves open has no end to keep.
    async fn keep_the_recorded_end(&mut self, turn: meka_base::turn::TurnRecord) {
        let (Some(status), Some(ended_at)) = (turn.status, turn.ended_at.as_deref()) else {
            return;
        };
        let ended_at = match DateTime::parse_from_rfc3339(ended_at) {
            Ok(ended_at) => ended_at.with_timezone(&Utc),
            Err(error) => {
                tracing::warn!("turn {} records an end Meka cannot read: {error}", turn.id);
                return;
            }
        };
        let prompt_withdrawn = if status == TurnStatus::Succeeded
            || turn.source == TurnSource::Compaction
        {
            false
        } else {
            match self.context_holds(turn.id).await {
                Ok(holds) => !holds,
                Err(error) => {
                    tracing::warn!(
                        "failed to read the context for turn {}; its end is handed to nobody who \
                         missed it: {error}",
                        turn.id
                    );
                    return;
                }
            }
        };
        let ending = TurnEnding {
            status,
            stop_reason: turn.stop_reason,
            error: turn.error,
            reason: turn.reason,
            profile: turn.profile,
            usage: turn.usage,
        };
        self.last_turn = Some(Numbered {
            id: self.publisher.last_issued(),
            event: TurnClosing {
                turn_id: turn.id,
                ended_at,
                tree_usage: ending.usage,
                ending,
                explanation: None,
                prompt_withdrawn,
                source: turn.source,
                position: self.intake.published_through(),
                failure: None,
            },
        });
    }

    /// Whether the context as the store has it holds a row of `turn`'s.
    async fn context_holds(&self, turn: Uuid) -> Result<bool> {
        let Some(session) = self.id.get().copied() else {
            return Ok(false);
        };
        let events = self.store.load_view_events_with_stamps(session).await?;
        Ok(meka_base::conversation::materialize_annotated(&events)
            .stamps
            .iter()
            .any(|stamp| stamp.turn_id == Some(turn)))
    }

    /// The store derives the title of a session no person titled from its first prompt, so one
    /// whose title nobody was told has one once a turn's opening message is written: the record is
    /// published again then. A title that changes later (a rewind of the first prompt) is not told
    /// here.
    async fn title_if_owed(&mut self) {
        if !std::mem::take(&mut self.title_owed) {
            return;
        }
        match self.record().await {
            Ok(record) if record.row.as_ref().is_some_and(|row| !row.title.is_empty()) => {
                self.publish(Event::Session(Box::new(record)));
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("failed to read the session's row for its title: {error}"),
        }
    }

    // Absence.

    /// Start the grace of the held turn in flight when it has been announced and nobody whose
    /// attachment holds it is attached, unless it runs already.
    fn abandon_if_nobody_is_attached(&mut self) {
        let grace = self.reattach_grace;
        let holding = self
            .observers
            .values()
            .any(|observer| !observer.holds_no_turn);
        if holding || self.abandon_at.is_some() {
            return;
        }
        if self
            .turn_flight()
            .is_some_and(|flight| flight.turn.held && flight.turn.announced)
        {
            self.abandon_at = Some(Instant::now() + grace);
        }
    }

    /// Nobody attached for the whole grace: the held turn is stopped as abandoned.
    fn abandon(&mut self) {
        self.abandon_at = None;
        if let Some(flight) = self.turn_flight() {
            flight.turn.cancellation.cancel(CancelReason::Abandoned);
        }
    }

    /// The readers `behind` fell behind on what was just published. The only one attached whose
    /// attachment holds a turn has a held turn stopped at once: what it missed cannot be sent to
    /// it again in order, and a host that ends its stream there can say the turn was stopped. One
    /// of several goes on from its gap, and so does one whose attachment holds no turn.
    fn fell_behind(&mut self, behind: &[ObserverId]) {
        let holding: Vec<ObserverId> = self
            .publisher
            .attached_readers()
            .filter(|reader| {
                self.observers
                    .get(reader)
                    .is_none_or(|observer| !observer.holds_no_turn)
            })
            .collect();
        if !matches!(holding.as_slice(), [lone] if behind.contains(lone)) {
            return;
        }
        if let Some(flight) = self.turn_flight()
            && flight.turn.held
        {
            flight.turn.cancellation.cancel(CancelReason::SseLag);
        }
    }

    fn show_reasoning_if_anyone_does(&self) {
        let shown = self
            .observers
            .values()
            .any(|observer| observer.shows_reasoning);
        self.shows_reasoning.store(shown, Ordering::SeqCst);
    }

    /// Stop the turn in flight for what `leave` says while the process is leaving or not
    /// ([`Leave::reason`]), and close once it has ended; at once when nothing runs. A turn a
    /// release with a grace stopped is given up on once its grace has passed. A release while
    /// closing is answered with the first, and the outcomes are handed back when any release asked
    /// for them. `answer` is none for a release the session makes itself.
    fn release(
        &mut self,
        leave: Leave,
        undelivered: Undelivered,
        answer: Option<Answer<Released>>,
    ) {
        let give_up = leave.give_up_after.map(|grace| Instant::now() + grace);
        if !matches!(self.state, State::Closing { .. }) {
            self.residency.leaving();
            self.runs_give_up_at =
                Some(Instant::now() + leave.give_up_after.unwrap_or(self.run_grace));
            // Its children close as it does, one that starts from now on at once; what gives each
            // up is the give-up of what holds its call, the turn or the run, which drops it.
            self.children.release();
        }
        let answers: Vec<_> = answer.into_iter().collect();
        self.state = match std::mem::replace(&mut self.state, State::Idle { conversation: None }) {
            State::Idle { .. } => State::Closing {
                flight: None,
                release: Release::new(answers, undelivered),
            },
            State::Busy { flight } => {
                // An edit is store work, which no stop reaches: it runs to its end and is
                // answered, and the session closes then.
                if let Flight::Turn(TurnFlight { turn, .. }) = &*flight {
                    turn.cancellation
                        .cancel(leave.reason(self.slots.is_leaving()));
                    self.give_up_at = give_up;
                }
                State::Closing {
                    flight: Some(flight),
                    release: Release::new(answers, undelivered),
                }
            }
            State::Closing {
                flight,
                mut release,
            } => {
                release.answers.extend(answers);
                if undelivered == Undelivered::HandBack {
                    release.undelivered = undelivered;
                }
                if flight.is_some() && self.give_up_at.is_none() {
                    self.give_up_at = give_up;
                }
                State::Closing { flight, release }
            }
        };
        self.show();
    }

    /// The turn a shutdown stopped has not ended within its grace: its task is aborted, and the
    /// turn, once it lands so, settled as a dead one and recorded as stopped for what stopped it,
    /// which the release says was abandoned.
    fn give_up_on_the_stopped_turn(&mut self) {
        self.give_up_at = None;
        let State::Closing {
            flight: Some(flight),
            ..
        } = &mut self.state
        else {
            return;
        };
        if let Flight::Turn(TurnFlight {
            turn,
            task: Task::Running(task),
        }) = &mut **flight
        {
            task.abort();
            turn.given_up = true;
        }
    }

    /// Whether what ended the turn's task, `died`, was the shutdown giving up on it: abandoned,
    /// when it answers canceled after the give-up, which the release then says. A turn whose task
    /// ended on its own, in the same pass as the give-up too, was not.
    fn landed_given_up(&mut self, died: &JoinError) -> bool {
        let State::Closing {
            flight: Some(flight),
            release,
        } = &mut self.state
        else {
            return false;
        };
        let given_up = matches!(&**flight, Flight::Turn(flight) if flight.turn.given_up)
            && died.is_cancelled();
        if given_up {
            release.abandoned = true;
        }
        given_up
    }

    // The background runs.

    /// Serve what the engine asks of the session's runs. A slot or a run that reaches a session
    /// closing is taken and stopped at once, as every run the close found was: the turn that asks
    /// is stopped too, and what it started reports the stop.
    async fn run_request(&mut self, request: RunRequest) {
        let closing = matches!(self.state, State::Closing { .. });
        match request {
            RunRequest::Count { answer } => send_back(answer, self.runs.held()),
            RunRequest::Reserve {
                task,
                stop,
                max,
                answer,
            } => {
                let reserved = self.runs.reserve(task.clone(), stop, max);
                if reserved && closing {
                    self.runs.stop(&task, TaskStatus::Interrupted);
                }
                send_back(answer, reserved);
            }
            RunRequest::Withdraw { task } => self.runs.withdraw(&task),
            RunRequest::Detach(run) => {
                let task = run.id().to_string();
                let started = self.runs.detach(run);
                if closing {
                    self.runs_give_up_at
                        .get_or_insert_with(|| Instant::now() + self.run_grace);
                }
                if self.runs.stopped(&task) {
                    // A stop reached it while it started, and told nothing then.
                    self.tell_as_recorded(&task).await;
                } else {
                    self.told(started);
                    if closing {
                        self.stop_named(vec![task], TaskStatus::Interrupted).await;
                    }
                }
            }
            RunRequest::Cancel { task, answer } => {
                #[cfg(any(test, feature = "testing"))]
                self.held_at(HeldAt::CancelTaken).await;
                send_back(answer, self.cancel_run(task).await);
            }
            RunRequest::CancelEvery { answer } => {
                let canceled = self.cancel_every_run().await;
                send_back(answer, canceled.map(|stopped| stopped.recorded));
            }
            #[cfg(test)]
            RunRequest::HoldEndsForTest(held) => self.runs.hold_ends(held),
        }
        self.show_tasks();
    }

    /// A run has ended: its call is taken out and its stop fired, its row told when it says what
    /// was not told yet, as the run's end left it, and its end is activity. Unless the session is
    /// closing, the session then opens what waits for it as a turn's end does: its outcome is
    /// what waits now.
    async fn run_ended(&mut self, task: String) {
        let told = self.runs.ended(&task);
        match self
            .store
            .background_store()
            .background_task_by_id(&task)
            .await
        {
            Ok(Some(row)) if !says_the_same(told.as_ref(), &row) => {
                // A delivery the row shows that was not told yet is the doing of a write whose
                // report is still to be taken, and the report tells it: told here too, the row
                // read after that write and ahead of its report would be told delivered twice.
                let delivered_at = told.and_then(|told| told.delivered_at);
                self.publish(Event::Task(BackgroundTask {
                    delivered_at,
                    ..row
                }));
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("failed to read background task {task}: {error}"),
        }
        self.active();
        self.show_tasks();
        if !matches!(self.state, State::Closing { .. }) {
            self.wake(WakeOn::ItemsOrOutcomes).await;
        }
    }

    /// Cancel the task `task`, one of this session's: recorded canceled first, so its work
    /// reacting to the stop does not record a failure, then its run told to stop, and the record
    /// told. One whose row had finished is answered so, and nothing is told to stop.
    async fn cancel_run(&mut self, task: String) -> Result<Canceled> {
        let session = self.id.get().copied();
        let task = owned_task(&self.store, session, task).await?;
        let background = self.store.background_store();
        let moved = background
            .stop_background_tasks(vec![task.clone()], TaskStatus::Canceled)
            .await?;
        let row = background
            .background_task_by_id(&task)
            .await?
            .ok_or_else(|| MekaError::TaskNotFound { task: task.clone() })?;
        if moved.is_empty() {
            return Ok(Canceled::Finished(row));
        }
        let signaled = self.runs.stop(&task, TaskStatus::Canceled);
        self.stopped_while_closing(usize::from(signaled), &moved);
        self.told(row.clone());
        self.show_tasks();
        Ok(if signaled {
            Canceled::Stopping(row)
        } else {
            Canceled::Recorded(row)
        })
    }

    /// Stop every run, as a release stops them: each call recorded as `status` first, a record
    /// the store refuses said and the run stopped all the same, then every run told to stop, and
    /// each record that moved told.
    async fn stop_runs(&mut self, status: TaskStatus) -> Vec<String> {
        let recorded = record_stopped(&self.store, self.runs.ids(), status).await;
        self.runs.stop_all(status);
        self.tell_rows(recorded.clone()).await;
        self.show_tasks();
        recorded
    }

    /// Stop every run as the release closing the session does, recorded interrupted, and keep on
    /// the release what it stopped: how many runs it told to stop, and the tasks it recorded.
    async fn stop_runs_released(&mut self) {
        let told = self.runs.unstopped();
        let recorded = self.stop_runs(TaskStatus::Interrupted).await;
        self.stopped_while_closing(told, &recorded);
    }

    /// Keep on the release what the closing session stopped, however it came to: `told` runs told
    /// to stop and the tasks `recorded` stopped, of which no read takes one.
    fn stopped_while_closing(&mut self, told: usize, recorded: &[String]) {
        if let State::Closing { release, .. } = &mut self.state {
            release.runs_stopped += told;
            release.stopped_tasks.extend(recorded.iter().cloned());
        }
    }

    /// Cancel every task of the session, as [`Self::cancel_run`] cancels one: its calls and its
    /// rows still running recorded canceled first, a listing or a record the store refuses
    /// answered with nothing told to stop, then each run whose row moved told to stop, and each
    /// record told.
    async fn cancel_every_run(&mut self) -> Result<RunsStopped> {
        let mut ids = self.runs.ids();
        if let Some(session) = self.id.get().copied() {
            let background = self.store.background_store();
            for task in background.list_running_background_tasks(session).await? {
                if !ids.contains(&task.id) {
                    ids.push(task.id);
                }
            }
        }
        let recorded = self
            .store
            .background_store()
            .stop_background_tasks(ids, TaskStatus::Canceled)
            .await?;
        let stopped = RunsStopped {
            recorded: recorded.len(),
            signaled: recorded
                .iter()
                .filter(|task| self.runs.stop(task, TaskStatus::Canceled))
                .count(),
        };
        self.stopped_while_closing(stopped.signaled, &recorded);
        self.tell_rows(recorded).await;
        self.show_tasks();
        Ok(stopped)
    }

    /// [`Self::stop_runs`] for the calls `ids` alone.
    async fn stop_named(&mut self, ids: Vec<String>, status: TaskStatus) {
        let recorded = record_stopped(&self.store, ids.clone(), status).await;
        let mut told = 0;
        for task in &ids {
            told += usize::from(self.runs.stop(task, status));
        }
        self.stopped_while_closing(told, &recorded);
        self.tell_rows(recorded).await;
        self.show_tasks();
    }

    /// Tell the rows of `tasks` as the store has them now.
    async fn tell_rows(&mut self, tasks: Vec<String>) {
        for task in tasks {
            match self
                .store
                .background_store()
                .background_task_by_id(&task)
                .await
            {
                Ok(Some(row)) => self.told(row),
                Ok(None) => tracing::debug!("background task {task} is gone as it is told"),
                Err(error) => tracing::warn!("failed to read background task {task}: {error}"),
            }
        }
    }

    /// Tell the run of `task`, which a stop reached before its detach, as its row says by now: as
    /// stopped, and not at all while the row still says running, since a stop that came before
    /// the row landed had none to record on and the run's end records it.
    async fn tell_as_recorded(&mut self, task: &str) {
        match self
            .store
            .background_store()
            .background_task_by_id(task)
            .await
        {
            Ok(Some(row)) if row.status.is_terminal() => self.told(row),
            Ok(Some(_)) => tracing::debug!("background task {task} was stopped ahead of its row"),
            Ok(None) => tracing::debug!("background task {task} is gone as it is told"),
            Err(error) => tracing::warn!("failed to read background task {task}: {error}"),
        }
    }

    /// Tell `row`, a task's record, and keep it as what its call was last told as: a call still
    /// starting is told nothing.
    fn told(&mut self, row: BackgroundTask) {
        if self.runs.told(&row) {
            self.publish(Event::Task(row));
        }
    }

    /// The runs a close told to stop have not ended within their grace: each is aborted, its row
    /// saying interrupted already.
    fn give_up_on_the_runs(&mut self) {
        self.runs_give_up_at = None;
        let left = self.runs.held();
        if let State::Closing { release, .. } = &mut self.state {
            release.runs_given_up += left;
        }
        self.runs.give_up();
    }

    /// Show how many runs run here that no stop has reached, where that changed.
    fn show_tasks(&self) {
        let running = self.runs.unstopped();
        self.live.send_if_modified(|live| {
            let changed = live.tasks_running != running;
            live.tasks_running = running;
            changed
        });
    }

    // The children, and a child's one turn.

    /// A child told its parent it started or ended: held from the one to the other, and published
    /// as it was told. A child that starts while the session closes is released at once.
    fn child_news(&mut self, news: ChildNews) {
        self.active();
        let event = match news {
            ChildNews::Started {
                child,
                call,
                background,
                handle,
            } => {
                self.children.started(child, handle);
                ChildEvent::Started {
                    child,
                    call,
                    background,
                }
            }
            ChildNews::Ended { child } => {
                if !self.children.ended(child) {
                    return;
                }
                ChildEvent::Ended { child }
            }
        };
        let at_work = self.children.count();
        self.live.send_if_modified(|live| {
            let changed = live.children_at_work != at_work;
            live.children_at_work = at_work;
            changed
        });
        self.publish(Event::Child(event));
    }

    /// Whether the session is a sub-agent's whose one turn has not arrived: it takes no command and
    /// hears no child of its own until then.
    fn awaits_its_turn(&self) -> bool {
        self.parent_call
            .as_ref()
            .is_some_and(|call| call.turn.is_some())
    }

    /// The parent's call sent the child's one turn: admitted as the call's work, under the call's
    /// stop, on no counted slot and on the profile the call resolved. A call that went without
    /// sending it leaves the child nothing to do, and it lets itself go.
    async fn turn_arrived(&mut self, turn: Option<Box<ChildTurn>>) {
        let Some(ChildTurn {
            input,
            opened_on,
            cancellation,
            work,
            answer,
            call_gone,
        }) = turn.map(|turn| *turn)
        else {
            self.release(ITS_TURN_ENDED, Undelivered::Stay, None);
            return;
        };
        if let Some(call) = &mut self.parent_call {
            call.owed = Some(Owed::new(answer, RUNNING_ITS_TURN));
            call.call_gone = Some(call_gone);
        }
        let opening = Opening {
            prepared: Prepared::Input(input),
            source: TurnSource::Parent,
            opened_on,
            origin: Origin::Parent,
            held: false,
            called: Some((cancellation, work)),
        };
        if let Err(refused) = self.admit(opening, None).await {
            self.its_turn_ended(ChildEnding {
                outcome: Err(refused),
                last_text: None,
            });
        }
    }

    /// The call that runs the sub-agent's turn went without its answer, its future dropped with
    /// whatever held it: the sub-agent does not outlive it. The turn, which the call stopped as
    /// its parent's, is given up on at once, whatever deadline the session had, and settled as a
    /// dead turn is, so the session closes whether or not the turn heeds its stop, and its row
    /// says it was stopped by its parent either way.
    fn call_went(&mut self) {
        self.release(ITS_CALL_GONE, Undelivered::Stay, None);
        self.give_up_on_the_stopped_turn();
    }

    /// A sub-agent's one turn has ended, or was refused, as `ending` says: kept for the call's
    /// answer, and the session lets itself go.
    fn its_turn_ended(&mut self, ending: ChildEnding) {
        if let Some(call) = &mut self.parent_call {
            call.ending = Some(ending);
        }
        self.release(ITS_TURN_ENDED, Undelivered::Stay, None);
    }

    // Idleness.

    /// Something happened that a session let go for idleness waits out: its clock starts again.
    fn active(&mut self) {
        if let Some(idle_for) = self.idle_release {
            self.idle_deadline = Instant::now() + idle_for;
        }
    }

    /// When the session is let go for idleness, while it is idle, runs nothing in the background
    /// and no observer keeps it loaded. A run's end starts the clock again, as a turn's does. A
    /// child at work never holds it alone: a detached one is a run, and an inline one's parent is
    /// busy.
    fn idle_at(&self) -> Option<Instant> {
        self.idle_release?;
        let keeps_loaded = self
            .observers
            .values()
            .any(|observer| observer.keeps_loaded);
        (matches!(self.state, State::Idle { .. }) && !keeps_loaded && !self.runs_in_background())
            .then_some(self.idle_deadline)
    }

    /// The idle time has passed with nothing to hold the session: it lets itself go unless the
    /// process handed it out since, from which its clock starts again, or a command waits for it.
    async fn idle_check(&mut self) {
        let Some(idle_for) = self.idle_release else {
            return;
        };
        let mailbox = &self.mailbox;
        match self
            .residency
            .leave_if_idle(idle_for, &|| mailbox.is_empty())
        {
            Ok(()) => {
                self.release(Leave::ASKED, Undelivered::Stay, None);
                if let State::Closing { release, .. } = &mut self.state {
                    release.idle = true;
                }
            }
            Err(Stays::HandedOut(handed_out)) => self.idle_deadline = handed_out + idle_for,
            // Served now; one that is no activity leaves the idle time passed, asked again next.
            Err(Stays::Asked) => {
                if let Ok(command) = self.mailbox.try_recv() {
                    self.serve(command).await;
                }
            }
        }
    }

    /// Whether the session runs something in the background: a call that holds a slot, one still
    /// starting included.
    fn runs_in_background(&self) -> bool {
        self.runs.held() > 0
    }

    /// Show what the session is and runs as, where it changed, to whatever reads it without a
    /// command. A turn the engine may still refuse is shown to nobody: until it is announced, the
    /// session shows what it showed before it.
    fn show(&self) {
        let state = match &self.state {
            State::Busy { flight } if !flight.shown() => SessionState::Idle,
            _ => self.state(),
        };
        // Told with the state, in the one change, so nothing reads a turn beside a state that
        // says none runs.
        let turn = match &self.state {
            State::Busy { flight }
            | State::Closing {
                flight: Some(flight),
                ..
            } if flight.shown() => self
                .in_flight
                .as_ref()
                .map(|in_flight| in_flight.opening.clone()),
            _ => None,
        };
        self.live.send_if_modified(|live| {
            let mut changed = false;
            if live.state != state {
                live.state = state;
                changed = true;
            }
            if live.settings.as_ref() != Some(&self.settings) {
                live.settings = Some(self.settings.clone());
                changed = true;
            }
            if live.turn != turn {
                live.turn = turn;
                changed = true;
            }
            changed
        });
    }

    /// How full the context is, as the engine's cells hold it now: what the last round measured,
    /// or the row's measurement the build seeded them with; the overhead the last round stamped;
    /// and the window of the profile the session is on. A zero is no measurement.
    fn gauge(&self) -> ContextGauge {
        let cells = self.agent.cells();
        let measured = |value: u64| (value > 0).then_some(value);
        ContextGauge {
            used: measured(cells.context_tokens.load(Ordering::Relaxed)),
            window: measured(cells.profile.context_window()),
            overhead: measured(cells.context_overhead.load(Ordering::Relaxed)),
        }
    }

    /// Show the gauge as the engine's cells hold it, where they change: as the session opens, at
    /// each measurement and at each change of profile.
    fn show_gauge(&self) {
        let gauge = self.gauge();
        self.live.send_if_modified(|live| {
            let changed = live.gauge != gauge;
            live.gauge = gauge;
            changed
        });
    }

    /// Let the session go: the outcomes not delivered yet handed back when a release asked, the
    /// session deleted when it let itself go for idleness and the process deletes such a session,
    /// its lock given up, every subscription ended with `Closed`, after what it has not read, and
    /// every release answered, in that order; a delete's rows go after the loop and it is answered
    /// last.
    async fn close(mut self) {
        #[cfg(any(test, feature = "testing"))]
        if let Some(closing) = self
            .parent_call
            .as_ref()
            .and_then(|call| call.holds.closing.clone())
        {
            closing.here().await;
        }
        let State::Closing { release, .. } = &mut self.state else {
            return;
        };
        let undelivered = release.undelivered;
        let deletes = release.idle && self.delete_when_idle;
        let deleting = release.deletes.take();
        // What the session still asks is asked of nobody now: every prompt closes before `Closed`,
        // those its root told it of too, whose close by the root finds nobody here now.
        for event in self.prompts.close_all() {
            self.publish(event);
        }
        let mirrored = self
            .parent_call
            .as_mut()
            .map(|call| std::mem::take(&mut call.prompts));
        for prompt in mirrored.unwrap_or_default() {
            self.publish(Event::Prompt(PromptEvent::Closed {
                id: prompt.id,
                outcome: PromptOutcome::Canceled,
                asked: Asked::of(&prompt.kind),
            }));
        }
        // Handed back here, once the runs have ended, and whatever ended the turn, unlike the
        // read a turn makes: nothing starts after this, so a turn that could not start now is no
        // reason to hold them. What was ready when the release was asked is handed back, and what
        // a stopped turn held and no message of its carried; a task a release stopped is not, its
        // outcome left for the session's next opening to report. Nothing is stamped ahead of the
        // close, so none is lost to a release that does not reach it. Told ahead of the close.
        let outcomes = if undelivered == Undelivered::HandBack && self.agent.background_enabled() {
            self.hand_back_ready_outcomes().await
        } else {
            Vec::new()
        };
        // The children were released with the session and have ended by here, as have the
        // background runs, or they were given up on, before the loop let the session go.
        //
        // The MCP client stops sending tool updates into a registry nobody reads now.
        if let Some(manager) = self.agent.tool_registry().mcp_manager() {
            meka_tools::mcp_adapter::detach_session_registry(&manager, self.agent.tool_registry())
                .await;
            if let Some(following) = self.following.take() {
                following.end(&manager).await;
            }
        }
        if deletes && let Some(id) = self.id.get().copied() {
            delete_if_expirable(&self.store, id, &self.tee).await;
        }
        // Here, after the loop: what the session ran has ended, or was given up on, and so have
        // its children, so nothing of the tree reads or writes a row once its rows are gone.
        let (deleting, deleted) = match (deleting, self.id.get().copied()) {
            (Some(Deleting { answer, held }), Some(id)) => {
                let deleted = delete_tree(&self.store, id, held, &self.tee).await;
                (Some(answer), Some(deleted))
            }
            (Some(Deleting { answer, .. }), None) => (Some(answer), None),
            (None, _) => (None, None),
        };
        if deletes || deleting.is_some() {
            release_what_the_deleted_held(
                &self.store,
                self.agent.tool_registry().mcp_manager().as_deref(),
            )
            .await;
        }
        // Given up last, and taken out of the engine's own slot, where a session created at its
        // first turn keeps it too: whatever still holds the engine does not hold the session.
        drop(meka_base::sync::lock(&self.agent.cells().session_lock).take());
        let Self {
            state,
            publisher,
            tee,
            residency,
            parent_call,
            ..
        } = self;
        let State::Closing { release, .. } = state else {
            return;
        };
        drop(publisher);
        drop(tee);
        // Its parent is told before the call that ran it is answered, so an inline child's end
        // is in its parent's channel before the call's turn can end.
        residency.ended();
        if let Some(call) = parent_call {
            #[cfg(any(test, feature = "testing"))]
            let answered = call.holds.answered.clone();
            call.answer();
            #[cfg(any(test, feature = "testing"))]
            if let Some(answered) = answered {
                answered.here().await;
            }
        }
        for answer in release.answers {
            reply(
                answer,
                Ok(Released {
                    abandoned: release.abandoned,
                    outcomes: outcomes.clone(),
                    runs_stopped: release.runs_stopped,
                    runs_given_up: release.runs_given_up,
                }),
            );
        }
        drop(residency);
        // Last: a delete answered finds the session gone from the registry.
        if let Some(answer) = deleting {
            reply(answer, deleted.unwrap_or(Err(MekaError::SessionNotStored)));
        }
    }

    // The channel.

    async fn take(&mut self, report: Report) {
        for taken in self.intake.take(report).await {
            match taken {
                Taken::Publish(event) => {
                    // A compaction between turns is announced as its start is said, which the
                    // engine says once it has written its row or been refused it, ahead of any
                    // request: nobody is shown one the engine may still refuse.
                    if matches!(&*event, Event::Compaction(CompactionEvent::Started { .. }))
                        && self
                            .turn_flight()
                            .is_some_and(|flight| flight.turn.source == TurnSource::Compaction)
                    {
                        self.announce();
                    }
                    self.publish(*event);
                }
                Taken::Fact(fact) => self.fold(fact).await,
                Taken::Ask(ask) => self.asked(*ask),
                Taken::Take(take) => self.answer_take(*take).await,
                Taken::Claim(answer) => self.answer_claim(answer).await,
                Taken::Task(row) => self.told(*row),
                Taken::Run(request) => self.run_request(*request).await,
            }
        }
        self.title_if_owed().await;
    }

    /// Wait where a test holds the session at `at`, once.
    #[cfg(any(test, feature = "testing"))]
    async fn held_at(&mut self, at: HeldAt) {
        if let Some(index) = self.held.iter().position(|(held, _)| *held == at) {
            self.held.swap_remove(index).1.here().await;
        }
    }

    /// Take everything the channel holds now, and what the children's holds: a child that ended
    /// inside the flight is told before the flight's end.
    async fn drain(&mut self) {
        while let Ok(report) = self.reports.try_recv() {
            self.take(report).await;
        }
        while let Some(news) = self.children.try_next() {
            self.child_news(news);
        }
    }

    /// Fold what the engine says of the session and its turn into the session's own knowledge.
    async fn fold(&mut self, fact: EngineFact) {
        match fact {
            EngineFact::SessionRowWritten { id } => self.row_written(id).await,
            // The row's report came first, so this is only the id again.
            EngineFact::SessionStarted { id } => self.know_id(id),
            EngineFact::TurnRowOpened {
                turn_id,
                source,
                permission,
                started_at,
            } => {
                if let Some(turn) = self.turn(turn_id) {
                    turn.row = Some(RowOpened {
                        source,
                        permission,
                        started_at,
                    });
                }
            }
            EngineFact::TurnStarted { turn_id } => {
                if self.turn(turn_id).is_some() {
                    self.announce();
                } else {
                    tracing::debug!("the engine started turn {turn_id}, which is not in flight");
                }
            }
            EngineFact::TurnEnded { turn_id, ending } => {
                if let Some(turn) = self.turn(turn_id) {
                    turn.ended = Some(ending);
                }
            }
            // The ledger says whether the prompt was taken back and how the row was closed, for a
            // turn that ended and for one that died alike; what the turn spent is in its ending;
            // and the opening message is told by its row.
            EngineFact::TurnOpened
            | EngineFact::TokenUsage
            | EngineFact::PromptWithdrawn
            | EngineFact::TurnFinished
            | EngineFact::TurnRowClosed => {}
        }
    }

    /// Say that the turn in flight has started, once: from its row's facts, or when the store
    /// refused the row, from the ledger's opening and the clock; with what it was opened on, which
    /// is the session's own knowledge. Then answer `start` with its id.
    fn announce(&mut self) {
        let now = self.store.clock().now();
        let level = self.agent.cells().permission.get();
        let Some(flight) = self.turn_flight() else {
            return;
        };
        let turn = &mut flight.turn;
        if turn.announced {
            return;
        }
        turn.announced = true;
        let (source, permission, started_at) = match &turn.row {
            Some(row) => (row.source, row.permission, row.started_at),
            None => {
                let (source, permission) = turn.ledger.opening().unwrap_or((turn.source, level));
                (source, permission, now)
            }
        };
        let opening = TurnOpening {
            turn_id: turn.id,
            source,
            started_at,
            permission,
            opened_on: turn.opened_on.clone(),
        };
        let turn_id = turn.id;
        let held = turn.held;
        let admitted = turn.admitted.take();
        // What an ask made off every work's own task reads of the turn in flight, posted once
        // the turn is one anybody was told of. It is shown busy, with the turn, as its start is
        // published ([`Self::note`]).
        self.prompts.held_in_flight(held);
        self.publish(Event::Turn(TurnEvent::Started(opening)));
        self.abandon_if_nobody_is_attached();
        if let Some(answer) = admitted {
            reply(answer, Ok(TurnAdmitted { turn_id }));
        }
    }

    // An edit's end.

    /// An edit's task has ended, and what it said is taken. It ends as a turn does, in this order:
    /// a dead one's rows are owed, what it wrote is published, the record behind the rows of a
    /// rewind that wrote any, its task alive or dead, the session is idle again with the
    /// conversation, the edit is answered, and what waits for the session opens its turn, whatever
    /// the edit answered.
    async fn edit_landed(&mut self, landed: std::result::Result<Edited, JoinError>) {
        let (conversation, done) = match landed {
            Ok((conversation, done)) => (conversation, Some(*done)),
            Err(died) => {
                tracing::warn!("an edit's task died: {died}; the next turn reads the conversation");
                // The store finishes a write whose caller stopped waiting.
                let position = self.log_end().await;
                self.intake.owed_through(position);
                (None, None)
            }
        };
        for event in self.intake.finish_turn().await {
            self.publish(event);
        }
        // A rewind that wrote moved the session's row too, as a change of a setting does.
        let rewound_from = match self.flight() {
            Some(Flight::Edit(EditFlight {
                owing: Owing::Rewind(_),
                from,
                ..
            })) => Some(*from),
            _ => None,
        };
        if rewound_from.is_some_and(|from| self.intake.published_through() > from) {
            match self.record().await {
                Ok(record) => self.publish(Event::Session(Box::new(record))),
                Err(error) => {
                    tracing::warn!("failed to read the session's row after a rewind: {error}")
                }
            }
        }
        if let Some(flight) = self.take_flight(conversation)
            && let Flight::Edit(edit) = *flight
        {
            match (edit.owing, done) {
                (Owing::Rewind(owed), Some(Done::Rewound(rewound))) => owed.answer(rewound),
                (Owing::Fork(owed), Some(Done::Forked(forked))) => {
                    owed.answer(forked.map(|forked| ForkedCopy {
                        record: self.record_of(forked.row),
                        claim: forked.claim,
                    }));
                }
                (Owing::Export(answer), Some(Done::Exported(exported))) => reply(answer, exported),
                (Owing::Transcript(answer), Some(Done::Transcribed(transcribed))) => {
                    reply(answer, transcribed);
                }
                (owing, _) => owing.died(),
            }
        }
        self.wake(WakeOn::ItemsOrOutcomes).await;
    }

    // A turn's end.

    /// The flight's task has ended. What it said is all in the channel by now, and is taken first.
    async fn land(&mut self, landed: Landed) {
        self.drain().await;
        match landed {
            Landed::Ran(Ok((conversation, result))) => {
                self.end(conversation, Outcome::Returned(result)).await;
            }
            Landed::Ran(Err(died)) => {
                let given_up = self.landed_given_up(&died);
                self.settle(&died, given_up);
            }
            Landed::Settled(settled) => {
                let (settlement, conversation, settled) = match settled {
                    Ok(Settled {
                        settlement,
                        conversation,
                        delivered,
                    }) => {
                        for row in delivered {
                            self.told(row);
                        }
                        let conversation = conversation
                            .inspect_err(|error| {
                                tracing::warn!(
                                    "failed to read the conversation again after a turn's task \
                                     died; the next turn reads it first: {error}"
                                );
                            })
                            .ok();
                        (settlement, conversation, true)
                    }
                    Err(died) => {
                        tracing::warn!(
                            "the settle of a dead turn died too; the turn ends on what its ledger \
                             holds: {died}"
                        );
                        (None, None, false)
                    }
                };
                let outcome = Outcome::Died {
                    settlement,
                    settled,
                };
                self.end(conversation, outcome).await;
            }
            Landed::Edited(edited) => self.edit_landed(edited).await,
        }
    }

    /// Settle the turn whose task died, from its ledger, and read the conversation again: on a task
    /// of its own, since both write and emit through the sink, while the loop goes on. One the
    /// session `given_up` on is settled as stopped for what stopped it: its task was ended for not
    /// heeding that stop in time, and whether the engine closed the row first is no part of why
    /// the turn ended.
    fn settle(&mut self, died: &JoinError, given_up: bool) {
        tracing::warn!("the turn's task died: {died}; the turn is settled from its ledger");
        let agent = Arc::clone(&self.agent);
        let store = self.store.clone();
        let Some(flight) = self.turn_flight() else {
            return;
        };
        let stopped_for = flight.turn.cancellation.reason().filter(|_| given_up);
        let task = tokio::spawn(settle_dead(
            agent,
            store,
            flight.turn.ledger.clone(),
            task_died(),
            stopped_for,
        ));
        flight.task = Task::Settling(task);
    }

    /// The turn in flight has ended, however its task did. What becomes of the work it was opened
    /// for is settled first, by one policy for every origin. One not admitted is answered to its
    /// caller and told to nobody. One admitted gets its one `Turn(Ended)`: what the channel held is
    /// taken, the parts of what no row came for are dropped, the session goes back to idle and the
    /// slot is given back, and then the end is published, with nothing between; then what waits for
    /// the session opens its turn: the items, else the outcomes, after a turn that ended well or
    /// opened on nothing; the items only after one that failed, died or was stopped; nothing after
    /// a stop of its holder going.
    async fn end(&mut self, conversation: Option<Conversation>, outcome: Outcome) {
        self.active();
        let Some(flight) = self.turn_flight() else {
            return;
        };
        let origin = std::mem::replace(&mut flight.turn.origin, Origin::Person);
        let compacted = flight.turn.compacted.take();
        let reason = flight.turn.cancellation.reason();
        // What a sub-agent's call is answered with as the session closes, once this turn is its
        // last.
        let called =
            matches!(origin, Origin::Parent).then(|| child_ending(&outcome, conversation.as_ref()));
        let Some(flight) = self.turn_flight() else {
            return;
        };
        // A turn whose task died after its row was begun has a row, so it has both events.
        let admitted = flight.turn.announced
            || match &outcome {
                Outcome::Returned(_) => false,
                Outcome::Died {
                    settlement,
                    settled,
                    ..
                } => settlement.is_some() || (!settled && flight.turn.ledger.opening().is_some()),
            };
        if !admitted {
            let refusal = match outcome {
                Outcome::Returned(Err(refused)) => refused,
                Outcome::Returned(Ok(_)) => MekaError::Internal(
                    "the turn's task returned before the turn began".to_string(),
                ),
                Outcome::Died { .. } => task_died(),
            };
            // A refused turn opened on work that waited deals with it as a failed one does; what
            // still waits is opened by a later wake, so a refusal cannot spin on it.
            self.settle_work(origin, Err(&refusal), reason).await;
            let admitted = self
                .take_flight(conversation)
                .and_then(|flight| match *flight {
                    Flight::Turn(flight) => flight.turn.admitted,
                    Flight::Edit(_) => None,
                });
            match (admitted, compacted) {
                (Some(answer), _) => reply(answer, Err(refusal)),
                (None, Some(owed)) => owed.answer(Err(refusal)),
                (None, None) => {}
            }
            if let Some(ending) = called {
                self.its_turn_ended(ending);
            }
            return;
        }
        self.announce();
        // The work that asked them is over: a prompt still open closes ahead of the turn's end.
        if let Some(turn) = self.turn_flight().map(|flight| flight.turn.id) {
            for event in self.prompts.close_turn(turn) {
                self.publish(event);
            }
        }
        let position = self.log_end().await;
        // The store finishes a write whose caller stopped waiting, so a task that died inside one
        // left a row whose report never came: it is read back with the rest, ahead of the end.
        if matches!(outcome, Outcome::Died { .. }) {
            self.intake.owed_through(position);
        }
        for event in self.intake.finish_turn().await {
            self.publish(event);
        }
        // For an opening message whose row is first read back here, at the turn's end.
        self.title_if_owed().await;
        let died = task_died();
        let ended = match &outcome {
            Outcome::Returned(Ok(_)) => Ok(()),
            Outcome::Returned(Err(error)) => Err(error),
            Outcome::Died { .. } => Err(&died),
        };
        let settled = self.settle_work(origin, ended, reason).await;
        // A stop that is not the holder going took back what the turn was opened on, so what else
        // waits opens at once, as after a failure, and the outcomes that are ready wait for a later
        // wake, since a turn on them would undo the stop. The holder going leaves it all for
        // whoever serves the session next, and so does a settle the store refused a write of: the
        // watcher's next look for inbox work finds what still waits, paced by its poll.
        let wakes = match &outcome {
            _ if !settled => None,
            Outcome::Returned(Err(MekaError::Interrupted))
                if reason.is_some_and(CancelReason::is_holder_gone) =>
            {
                None
            }
            Outcome::Returned(Ok(_) | Err(MekaError::EmptyPrompt)) => Some(WakeOn::ItemsOrOutcomes),
            Outcome::Returned(Err(_)) | Outcome::Died { .. } => Some(WakeOn::Items),
        };
        let ended_at = self.store.clock().now();
        // A compaction's caller is told what it failed on, the death of its task as its end says.
        let compacted = compacted.map(|owed| match &outcome {
            Outcome::Returned(Ok(_)) => (owed, Ok(())),
            Outcome::Returned(Err(error)) => (owed, Err(error.clone())),
            Outcome::Died { .. } => (owed, Err(task_died())),
        });
        let spent = tree_spend(&self.agent);
        // Announced by now, so its start was published with the source it ends with.
        let opened_by = self
            .in_flight
            .as_ref()
            .map(|in_flight| in_flight.opening.source);
        let Some(flight) = self.turn_flight() else {
            return;
        };
        let source = opened_by.unwrap_or(flight.turn.source);
        let closing = closing_of(&flight.turn, outcome, position, ended_at, spent, source);
        // The ending is on record by now: the engine closed the turn's row, or the settle of the
        // dead turn did.
        drop(self.take_flight(conversation));
        self.publish(Event::Turn(TurnEvent::Ended(closing)));
        if let Some((owed, compacted)) = compacted {
            let answer = match (compacted, self.id.get().copied()) {
                (Ok(()), Some(id)) => edits::compacted(&self.store, id).await,
                (Ok(()), None) => Err(MekaError::SessionNotStored),
                (Err(error), _) => Err(error),
            };
            owed.answer(answer);
        }
        if let Some(on) = wakes {
            self.wake(on).await;
        }
        if let Some(ending) = called {
            self.its_turn_ended(ending);
        }
    }

    /// The log's end, which a turn's end names.
    async fn log_end(&self) -> RowPosition {
        let Some(session) = self.agent.session_id() else {
            return RowPosition(0);
        };
        match self.store.last_log_row(session).await {
            Ok(end) => RowPosition(end.unwrap_or(0)),
            Err(error) => {
                tracing::warn!("failed to read the log's end for a turn's end: {error}");
                self.intake.published_through()
            }
        }
    }

    // What the session keeps as it publishes.

    fn publish(&mut self, event: Event) {
        // A turn's end is its own, though the turn is no longer in flight once it is noted.
        let ended = match &event {
            Event::Turn(TurnEvent::Ended(closing)) => Some(closing.turn_id),
            _ => None,
        };
        let kept = self.note(&event);
        let turn = ended.or_else(|| {
            self.in_flight
                .as_ref()
                .map(|in_flight| in_flight.opening.turn_id)
        });
        self.tee.share(&event, turn);
        if let Event::Prompt(prompt) = &event {
            self.mirror(prompt);
        }
        let publication = self.publisher.publish_in(event, turn);
        if let (Some(kept), Some(id)) = (kept, publication.id) {
            self.keep_numbered(kept, id);
        }
        if !publication.behind.is_empty() {
            self.fell_behind(&publication.behind);
        }
    }

    /// Keep what a snapshot names of an event under the id it was just published with: a turn's
    /// end, and the opening message of the turn in flight.
    fn keep_numbered(&mut self, kept: Kept, id: EventId) {
        match kept {
            Kept::LastTurn(closing) => {
                self.last_turn = Some(Numbered { id, event: closing });
            }
            Kept::OpeningMessage(message) => {
                if let Some(in_flight) = &mut self.in_flight {
                    in_flight.message = Some(Numbered { id, event: message });
                }
            }
        }
    }

    /// Tell a sub-agent of a prompt held open for its work, as it opens and closes: the session
    /// that asked alone, not those between it and this one, and through the registry's read,
    /// which is not activity, into its mailbox, whose answer nobody waits on.
    fn mirror(&mut self, event: &PromptEvent) {
        let asked_by = match event {
            PromptEvent::Opened(prompt) if self.id.get() != Some(&prompt.asked_by) => {
                self.mirrored.insert(prompt.id, prompt.asked_by);
                prompt.asked_by
            }
            PromptEvent::Opened(_) => return,
            PromptEvent::Closed { id, .. } => match self.mirrored.remove(id) {
                Some(asked_by) => asked_by,
                None => return,
            },
        };
        if let Some(handle) = self.residency.reach(asked_by) {
            handle.mirror(event.clone());
        }
    }

    /// A prompt its root holds for this sub-agent's work opened or closed: published on its own
    /// stream, and the open ones kept for a late observer's snapshot. A close of one it was not
    /// told opened is dropped, and so is everything sent to a session no call runs.
    fn mirrored(&mut self, event: PromptEvent) {
        let Some(call) = &mut self.parent_call else {
            return;
        };
        match &event {
            PromptEvent::Opened(prompt) => call.prompts.push(prompt.clone()),
            PromptEvent::Closed { id, .. } => {
                let Some(at) = call.prompts.iter().position(|prompt| prompt.id == *id) else {
                    return;
                };
                call.prompts.remove(at);
            }
        }
        self.publish(Event::Prompt(event));
    }

    /// Keep what an observer that attaches later is told of `event`, and show what of it a reader
    /// without a command is shown, before any observer is handed it; answer what is kept under
    /// the id it is published with.
    fn note(&mut self, event: &Event) -> Option<Kept> {
        match event {
            Event::Session(record) => {
                if let Some(id) = record.id() {
                    self.know_id(id);
                    // Any record with its row says what the one owed would.
                    self.record_owed_at = None;
                }
                self.title_told = record.row.as_ref().is_some_and(|row| !row.title.is_empty());
            }
            Event::Checklist(items) => {
                self.checklist.clone_from(items);
                self.live.send_if_modified(|live| {
                    let changed = live.checklist != *items;
                    if changed {
                        live.checklist.clone_from(items);
                    }
                    changed
                });
            }
            Event::Context { .. } => self.show_gauge(),
            Event::Prompt(_) => {
                let open = self.prompts.count();
                self.live.send_if_modified(|live| {
                    let changed = live.prompts_open != open;
                    live.prompts_open = open;
                    changed
                });
            }
            Event::Turn(TurnEvent::Started(opening)) => {
                self.in_flight = Some(InFlight::new(opening.clone()));
                self.show();
            }
            Event::Turn(TurnEvent::Ended(closing)) => {
                self.in_flight = None;
                return Some(Kept::LastTurn(closing.clone()));
            }
            Event::Part(part) => {
                if let Some(in_flight) = &mut self.in_flight {
                    in_flight.keep(part);
                }
            }
            Event::Recorded(recorded) => {
                if let Some(in_flight) = &mut self.in_flight
                    && in_flight.recorded(recorded)
                {
                    if !self.title_told {
                        self.title_owed = true;
                    }
                    return Some(Kept::OpeningMessage(recorded.clone()));
                }
            }
            _ => {}
        }
        None
    }

    fn know_id(&self, id: Uuid) {
        self.prompts.know_session(id);
        if self.id.set(id).is_err() && self.id.get() != Some(&id) {
            tracing::warn!("session {id} was told an id other than the one it has");
        }
    }

    fn snapshot(&self, session: SessionRecord, event: EventId) -> Snapshot {
        Snapshot {
            session,
            turn: self.in_flight.as_ref().map(InFlight::view),
            last_turn: self.last_turn.clone(),
            prompts: self
                .prompts
                .open()
                .into_iter()
                .chain(
                    self.parent_call
                        .iter()
                        .flat_map(|call| call.prompts.clone()),
                )
                .collect(),
            checklist: self.checklist.clone(),
            children_at_work: self.children.ids(),
            // The highest row published, not the log's end: a row written and not yet published
            // reaches the observer as an event, and so is not in the history it reads below here.
            position: self.intake.published_through(),
            event,
        }
    }

    // The state.

    fn state(&self) -> SessionState {
        match &self.state {
            State::Idle { .. } => SessionState::Idle,
            State::Busy { flight } => SessionState::Busy(match &**flight {
                Flight::Turn(flight) if flight.turn.source == TurnSource::Compaction => {
                    Work::Compaction
                }
                Flight::Turn(flight) => Work::Turn {
                    turn_id: flight.turn.id,
                    source: flight.turn.source,
                },
                Flight::Edit(_) => Work::Edit,
            }),
            State::Closing { .. } => SessionState::Closing,
        }
    }

    /// Whatever is in flight.
    fn flight(&mut self) -> Option<&mut Flight> {
        match &mut self.state {
            State::Busy { flight }
            | State::Closing {
                flight: Some(flight),
                ..
            } => Some(flight),
            State::Idle { .. } | State::Closing { flight: None, .. } => None,
        }
    }

    /// The turn in flight, a compaction between turns included: none while an edit is.
    fn turn_flight(&mut self) -> Option<&mut TurnFlight> {
        match self.flight()? {
            Flight::Turn(flight) => Some(flight),
            Flight::Edit(_) => None,
        }
    }

    /// The turn in flight, when it is `turn_id`.
    fn turn(&mut self, turn_id: Uuid) -> Option<&mut Turn> {
        self.turn_flight()
            .map(|flight| &mut flight.turn)
            .filter(|turn| turn.id == turn_id)
    }

    /// Whether a turn waits for the engine's admission: in flight and not announced, whoever
    /// opened it.
    fn awaits_the_engine(&self) -> bool {
        matches!(&self.state, State::Busy { flight } if !flight.shown())
    }

    /// Take the flight out, the session idle again with `conversation`, or closing with nothing
    /// left in flight.
    fn take_flight(&mut self, conversation: Option<Conversation>) -> Option<Box<Flight>> {
        self.abandon_at = None;
        self.give_up_at = None;
        self.prompts.held_in_flight(false);
        let flight = match std::mem::replace(&mut self.state, State::Idle { conversation }) {
            State::Busy { flight } => Some(flight),
            State::Closing { flight, release } => {
                self.state = State::Closing {
                    flight: None,
                    release,
                };
                flight
            }
            idle @ State::Idle { .. } => {
                self.state = idle;
                None
            }
        };
        // What the servers listed after the flight's last round is the registry's from now on: no
        // task reads it but this one until the next flight.
        self.agent.tool_registry().take_staged();
        // What the cell holds stood for the flight's requests; the next flight's opening takes
        // what waits.
        self.dropped_interrupts.clear();
        self.interrupts.send_if_modified(|waiting| {
            let held = !waiting.is_empty();
            waiting.clear();
            held
        });
        self.runs.forget_reservations();
        self.show();
        flight
    }
}

/// How long after a change whose row could not be read once it was written the session reads the
/// row again, and how long between two such reads while the store keeps refusing them.
pub(super) const ROW_READ_AGAIN: Duration = Duration::from_secs(1);

// The rules for items a failed turn was opened on, as every host has them.

/// The first wait before items a failed turn was opened on are offered again; it doubles with each
/// attempt.
const INBOX_RETRY_BASE: Duration = Duration::from_secs(10);

/// The longest wait between two attempts.
const INBOX_RETRY_LONGEST_WAIT: Duration = Duration::from_secs(5 * 60);

/// Whether waiting can change the answer a failed turn on items got: the upstream could not serve
/// the profile and may again, a required MCP server was not ready and may reconnect, or the store
/// or the disk refused and may not next time. Anything else fails the same way on every attempt,
/// so the items are given up on at once and whoever waits for them hears now.
fn inbox_retry_can_help(error: &MekaError) -> bool {
    error.is_profile_unavailable()
        || matches!(
            error,
            MekaError::McpTurnGated { .. } | MekaError::Database(_) | MekaError::Io(_)
        )
}

/// When the next attempt runs: the backoff for the attempts made, pulled earlier to the upstream's
/// own word when it said it would be back sooner, never later. A stated time only shortens a wait,
/// and the floor keeps a reset already past from opening turn after turn.
fn inbox_retry_delay(attempts: u32, advised: Option<Duration>) -> Duration {
    let backoff = INBOX_RETRY_BASE
        .saturating_mul(1u32 << attempts.min(16))
        .min(INBOX_RETRY_LONGEST_WAIT);
    match advised {
        Some(advised) => backoff.min(advised.max(INBOX_RETRY_BASE)),
        None => backoff,
    }
}

/// Why an item is given up on when its attempts ran out of the ceiling.
fn ceiling_reason(attempts: u32, ceiling: Duration) -> String {
    if ceiling.is_zero() {
        return "it could not be delivered at once and `[serve] inbox_retry_ceiling` is 0s"
            .to_string();
    }
    format!(
        "no turn could deliver it in {attempts} attempt(s) within the retry ceiling of {}",
        meka_base::text::format_duration_words(ceiling)
    )
}

/// Whether an attempt on `item` at `at` would fall at or past its deadline: its enqueue and the
/// ceiling.
fn past_ceiling(at: DateTime<Utc>, item: &InboxItem, ceiling: Duration) -> bool {
    at >= super::handle::retry_deadline(item, ceiling)
}

/// Put `items` off by the longest wait, counting the attempt, or give up on each whose next attempt
/// would land past `ceiling`, recording `error` as why when the process states one: what becomes of
/// the items of a turn refused for what it runs on, for a session that is resident and one that
/// cannot be opened alike. Answers each change.
pub(crate) async fn put_off_for_the_longest_wait(
    store: &Store,
    items: &[InboxItem],
    ceiling: Duration,
    error: Option<String>,
) -> Vec<InboxChange> {
    let not_before = store.clock().now() + chrono_duration(INBOX_RETRY_LONGEST_WAIT);
    put_off(store, items.to_vec(), not_before, ceiling, error)
        .await
        .changes
}

/// What a put-off of items did.
struct PutOff {
    /// Each change, the items given up on first.
    changes: Vec<InboxChange>,
    /// Whether the store took every write: false when it refused one, its items still waiting as
    /// they were, due as they were.
    written: bool,
}

/// Put `items` off until `not_before`, counting the attempt, each only while it is still as its
/// caller read it, giving up first on each whose next attempt would land past `ceiling`, so
/// whoever waits for it hears at once. Each records `error`, the error as the process states it;
/// with none stated, an item given up on keeps what an earlier attempt recorded, and one put off
/// records nothing.
async fn put_off(
    store: &Store,
    items: Vec<InboxItem>,
    not_before: DateTime<Utc>,
    ceiling: Duration,
    error: Option<String>,
) -> PutOff {
    let inbox = store.inbox_store();
    let (hopeless, retried): (Vec<_>, Vec<_>) = items
        .into_iter()
        .partition(|item| past_ceiling(not_before, item, ceiling));
    let mut changes = Vec::new();
    let mut written = true;
    for item in &hopeless {
        let reason = ceiling_reason(item.attempts + 1, ceiling);
        let recorded = error.clone().or_else(|| item.last_error.clone());
        match inbox.withdraw(item.id, Some(reason), recorded).await {
            Ok(StoreWithdrawal::Withdrawn(Some(withdrawn))) => {
                changes.push(InboxChange::withdrawn(*withdrawn, Withdrawal::GivenUp));
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!("failed to withdraw inbox item {}: {error}", item.id);
                written = false;
            }
        }
    }
    // As read: the items of a session nobody holds are written without its lock, so another
    // process that read them alike puts them off at the same time, and only one counts.
    match inbox
        .defer_as_read(&retried, not_before, error.as_deref())
        .await
    {
        Ok(deferred) => changes.extend(deferred.into_iter().map(InboxChange::from)),
        Err(error) => {
            tracing::warn!("failed to put off inbox items: {error}");
            written = false;
        }
    }
    PutOff { changes, written }
}

/// Delete the session `id` let go for idleness, when nothing in its tree is pinned, scheduled or
/// waiting in its inbox, told on `tee` row by row.
async fn delete_if_expirable(store: &Store, id: Uuid, tee: &Tee) {
    let removed = tree_ids(store, id).await;
    match store.delete_session_if_expirable(id).await {
        Ok(true) => {
            tee.deleted(&removed);
            tracing::info!(
                "deleted session {id}, let go for idleness, with {count} row(s) of its tree",
                count = removed.len()
            );
        }
        Ok(false) => {}
        // Another holder has a sub-agent of it open: the tree is in use, which a delete never
        // takes from under it.
        Err(MekaError::SessionLocked(held)) => {
            tracing::debug!("session {id}, let go for idleness, stays: {held} is open elsewhere");
        }
        Err(error) => {
            tracing::warn!("failed to delete session {id}, let go for idleness: {error}");
        }
    }
}

/// The rows a deletion of session `id` takes, its tree's, read ahead of it, since afterwards
/// nothing can say which they were: its own alone when the tree cannot be read. In the order they
/// are told deleted, a sub-agent ahead of the session that spawned it, so a reader keeping the
/// tree never holds a row whose parent is gone.
pub(super) async fn tree_ids(store: &Store, id: Uuid) -> Vec<Uuid> {
    match store.load_session_tree(id).await {
        // The store answers root first, then by depth.
        Ok(tree) => tree.into_iter().rev().map(|row| row.id).collect(),
        Err(error) => {
            tracing::warn!("failed to read the sub-agents of {id} ahead of its deletion: {error}");
            vec![id]
        }
    }
}

/// Delete session `id`, which this session holds, with every row of its tree, each told deleted
/// as the write lands: through the owner's door, since the session holds the lock the other door
/// takes, under `held`, the sub-agents' locks the delete asked for as it was admitted. The door
/// takes the lock of each sub-agent `held` lacks, one that was at work here then, so one another
/// holder has opened since refuses the delete as locked, and nothing is deleted.
async fn delete_tree(store: &Store, id: Uuid, held: SubAgentLocks, tee: &Tee) -> Result<()> {
    let removed = tree_ids(store, id).await;
    if !store.delete_session_holding(id, held).await? {
        return Err(MekaError::SessionNotFound(id));
    }
    tee.deleted(&removed);
    Ok(())
}

/// Leave `item` for session `session`: answered with the item as the write left it, the earlier
/// one for a key used before. The one write of an item a host leaves, on a session resident here
/// and on a dormant one.
pub(super) async fn leave_item(
    store: &Store,
    session: Uuid,
    item: NewInboxItem,
) -> Result<Enqueued> {
    let NewInboxItem {
        class,
        source,
        body,
        key,
    } = item;
    let mut new = meka_store::inbox::NewInboxItem::from_parts(session, class, source, body)?;
    if let Some((token, key)) = key {
        new = new.idempotent(token, key);
    }
    let enqueued = store.inbox_store().enqueue(new).await?;
    let item = enqueued
        .item
        .ok_or(MekaError::InboxItemNotOpen { item: enqueued.id })?;
    Ok(Enqueued {
        item,
        replayed: enqueued.replayed,
    })
}

/// Refused as [`MekaError::InboxItemNotOpen`] unless `item` is session `session`'s, so an id
/// cannot reach across sessions: read ahead of the withdrawal, since the store's withdraw takes
/// back any session's item and its answer says whose only once it has.
pub(super) async fn owned_item(store: &Store, session: Uuid, item: Uuid) -> Result<()> {
    match store.inbox_store().get(item).await? {
        Some(found) if found.session_id == session => Ok(()),
        _ => Err(MekaError::InboxItemNotOpen { item }),
    }
}

/// `task`, refused as [`MekaError::TaskNotFound`] unless it is session `session`'s, so an id cannot
/// reach across sessions: read ahead of the cancel, since the store stops any session's task.
async fn owned_task(store: &Store, session: Option<Uuid>, task: String) -> Result<String> {
    match store
        .background_store()
        .background_task_by_id(&task)
        .await?
    {
        Some(found) if Some(found.session_id) == session => Ok(task),
        _ => Err(MekaError::TaskNotFound { task }),
    }
}

/// `schedule`, refused as [`MekaError::ScheduleNotFound`] unless it is session `session`'s, so an
/// id cannot reach across sessions: read ahead of the cancel, since the store deletes any
/// session's schedule.
async fn owned_schedule(store: &Store, session: Option<Uuid>, schedule: String) -> Result<String> {
    let owner = store.schedule_store().schedule_session(&schedule).await?;
    match owner.and_then(|owner| Uuid::parse_str(&owner).ok()) {
        Some(owner) if Some(owner) == session => Ok(schedule),
        _ => Err(MekaError::ScheduleNotFound { id: schedule }),
    }
}

/// Take back `item`, answered with it as the write left it: refused as the store answers for one
/// that no longer waits and for one already in the conversation.
pub(super) async fn take_back_item(store: &Store, item: Uuid) -> Result<InboxItem> {
    let not_open = MekaError::InboxItemNotOpen { item };
    match store.inbox_store().withdraw(item, None, None).await? {
        StoreWithdrawal::Withdrawn(after) => after.map(|after| *after).ok_or(not_open),
        StoreWithdrawal::AlreadyAppended => Err(MekaError::InboxItemAppended { item }),
        StoreWithdrawal::Closed | StoreWithdrawal::Missing => Err(not_open),
    }
}

/// Send the engine `answered` for what it asked of the session: of its runs, or the outcomes a
/// turn's opening reads. An engine that stopped waiting has stopped what asked.
fn send_back<T>(answer: tokio::sync::oneshot::Sender<T>, answered: T) {
    if answer.send(answered).is_err() {
        tracing::debug!("the engine stopped waiting for what it asked of the session");
    }
}

/// Whether serving `command` is activity, which a session let go for idleness waits out: a read
/// is not, nor what the process sends it of its own accord.
fn is_activity(command: &Command) -> bool {
    match command {
        Command::Status { .. }
        | Command::Tools { .. }
        | Command::Wake
        | Command::Arrived { .. }
        | Command::ToolsChanged
        | Command::InterruptsWaiting { .. }
        | Command::Renamed(_)
        | Command::RenamesServed
        | Command::Refit
        | Command::Swept
        | Command::Mirror(_)
        | Command::Attach { quietly: true, .. }
        | Command::Release { .. } => false,
        #[cfg(test)]
        Command::AbortTurn
        | Command::AbortAfterTheTake
        | Command::HoldAtForTest { .. }
        | Command::HoldChildrenForTest { .. } => false,
        #[cfg(any(test, feature = "testing"))]
        Command::StallForTest { .. } | Command::HoldFlightForTest { .. } => false,
        // An export and a transcript are reads of the rows, made while the session stands still.
        Command::Export { .. } | Command::Transcript { .. } => false,
        Command::Start { .. }
        | Command::Stop { .. }
        | Command::Answer { .. }
        | Command::Attach { quietly: false, .. }
        | Command::Set { .. }
        | Command::Enqueue { .. }
        | Command::Withdraw { .. }
        | Command::CancelRun { .. }
        | Command::StopRuns { .. }
        | Command::CancelSchedule { .. }
        | Command::Compact { .. }
        | Command::Rewind { .. }
        | Command::Fork { .. }
        | Command::Delete { .. } => true,
    }
}

/// A `std` duration as `chrono` measures one, saturating rather than failing on one too long.
fn chrono_duration(duration: Duration) -> chrono::Duration {
    chrono::Duration::from_std(duration).unwrap_or(chrono::Duration::MAX)
}

/// Until `deadline`, on tokio's clock so a test can advance it; never without one.
async fn absence(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// What a change of a setting is checked against: whether the session is idle, the levels the
/// installation enables, its profiles, the store and the session's id once it has a row.
pub(super) struct Checking<'a> {
    pub(super) idle: bool,
    pub(super) enabled: EnabledPermissions,
    pub(super) profiles: &'a dyn Profiles,
    pub(super) store: &'a Store,
    pub(super) session: Option<Uuid>,
}

/// `change`, checked: the one rule a change of a setting is held to, on a session resident here
/// and on a dormant one alike. A sub-agent's session takes a label and nothing else, its other
/// settings being its parent's terms; a setting that waits for idle is refused while a turn runs;
/// a level is refused unless enabled, a profile unless the installation resolves it, a project
/// unless the store has it, and a directory unless it is one.
pub(super) async fn check_change(change: SettingChange, checking: Checking<'_>) -> Result<Checked> {
    let Checking {
        idle,
        enabled,
        profiles,
        store,
        session,
    } = checking;
    if !change.is_label() {
        refuse_a_spawned_session(store, session).await?;
    }
    let when_idle = |doing: &'static str| {
        if idle {
            Ok(())
        } else {
            Err(MekaError::TurnInFlight { doing })
        }
    };
    Ok(match change {
        SettingChange::Level(level) => {
            if !enabled.is_enabled(level) {
                return Err(enabled.disabled_level(level));
            }
            Checked::Level(level)
        }
        SettingChange::Approvals(approvals) => Checked::Approvals(approvals),
        SettingChange::Title(title) => Checked::Title(match title {
            Some(title) => meka_store::normalize_title(&title)?,
            None => None,
        }),
        SettingChange::Pinned(pinned) => Checked::Pinned(pinned),
        SettingChange::Profile(name) => {
            when_idle("change the session's profile")?;
            Checked::Profile(Box::new(profiles.resolve(&name).await?))
        }
        SettingChange::Project(project) => {
            when_idle("change the session's project")?;
            if let Some(name) = &project {
                store.require_project(name).await?;
            }
            Checked::Project(project)
        }
        SettingChange::Directory(directory) => {
            when_idle("change the session's working directory")?;
            Checked::Directory(meka_base::workspace::accept_cwd(&directory)?)
        }
    })
}

/// A change of a setting once it is checked: what it holds, what the row is written with, and
/// what a turn reads of it.
pub(super) enum Checked {
    Level(Permission),
    Approvals(bool),
    Title(Option<String>),
    Pinned(bool),
    Profile(Box<ResolvedProfile>),
    Project(Option<String>),
    Directory(PathBuf),
}

impl Checked {
    /// `settings` with this change made.
    pub(super) fn held(&self, settings: &SessionSettings) -> SessionSettings {
        let mut held = settings.clone();
        match self {
            Self::Level(level) => held.level = *level,
            Self::Approvals(approvals) => held.approvals = *approvals,
            Self::Title(title) => held.title.clone_from(title),
            Self::Pinned(pinned) => held.pinned = *pinned,
            Self::Profile(resolved) => held.profile.clone_from(&resolved.profile),
            Self::Project(project) => held.project.clone_from(project),
            Self::Directory(directory) => held.directory.clone_from(directory),
        }
        held
    }

    /// `settings` with each of `checked` made, in order: a later change of a setting wins.
    pub(super) fn held_all(checked: &[Self], settings: &SessionSettings) -> SessionSettings {
        checked.iter().fold(settings.clone(), |settings, checked| {
            checked.held(&settings)
        })
    }

    /// Whether `row` records each of `checked` already, the later change of a setting standing for
    /// it: asked of the row's own columns, never of the settings read from it, which give a row
    /// that records no level, or one the configuration excludes, the level a session would run at.
    pub(super) fn recorded_all(checked: &[Self], row: &SessionSummary) -> bool {
        let SessionPatch {
            permission,
            approvals,
            cwd,
            profile,
            project,
            // No change of a setting names the roots.
            roots: _,
            title,
            pinned,
        } = Self::patch_all(checked);
        permission.is_none_or(|level| row.permission == Some(level))
            && approvals.is_none_or(|approvals| row.approvals == approvals)
            && cwd.is_none_or(|directory| row.cwd.as_ref() == Some(&directory))
            && profile.is_none_or(|profile| row.profile == profile)
            && project.is_none_or(|project| row.project == project)
            && title.is_none_or(|title| row.title_set.then(|| row.title.clone()) == title)
            && pinned.is_none_or(|pinned| row.pinned_at.is_some() == pinned)
    }

    /// What the row is written with for each of `checked`, in one write: a later change of a
    /// setting wins.
    pub(super) fn patch_all(checked: &[Self]) -> SessionPatch {
        let mut patch = SessionPatch::default();
        for checked in checked {
            match checked {
                Self::Level(level) => patch.permission = Some(*level),
                Self::Approvals(approvals) => patch.approvals = Some(*approvals),
                Self::Title(title) => patch.title = Some(title.clone()),
                Self::Pinned(pinned) => patch.pinned = Some(*pinned),
                Self::Profile(resolved) => patch.profile = Some(resolved.profile.clone()),
                // The row's spelling of no project is the empty name.
                Self::Project(project) => patch.project = Some(project.clone().unwrap_or_default()),
                Self::Directory(directory) => patch.cwd = Some(directory.clone()),
            }
        }
        patch
    }

    /// Store the change into the cells `agent`'s turns read, and through them its sub-agents'. A
    /// title and a pin are the row's alone.
    fn apply(self, agent: &Agent) {
        let cells = agent.cells();
        match self {
            // Checked against the cell's own set already.
            Self::Level(level) => cells.permission.set_unchecked(level),
            Self::Approvals(approvals) => cells.permission.set_approvals(approvals),
            Self::Profile(resolved) => agent.set_provider(*resolved),
            Self::Project(project) => agent.set_project(project),
            Self::Directory(directory) => cells.cwd.set(directory),
            Self::Title(_) | Self::Pinned(_) => {}
        }
    }
}

/// The flight's task, once it has ended; never while nothing is in flight.
async fn landing(state: &mut State) -> Landed {
    let flight = match state {
        State::Busy { flight }
        | State::Closing {
            flight: Some(flight),
            ..
        } => flight,
        State::Idle { .. } | State::Closing { flight: None, .. } => {
            return std::future::pending().await;
        }
    };
    match &mut **flight {
        Flight::Turn(TurnFlight {
            task: Task::Running(task),
            ..
        }) => Landed::Ran(task.await),
        Flight::Turn(TurnFlight {
            task: Task::Settling(task),
            ..
        }) => Landed::Settled(task.await),
        Flight::Edit(edit) => Landed::Edited((&mut edit.task.0).await),
    }
}

/// A turn's opening as its task is handed it: what it opens on, its id and its ledger.
struct Begun {
    prepared: Prepared,
    id: Uuid,
    /// Whether its caller holds it, which the prompts its work asks follow.
    held: bool,
    /// Whose work it is, when it is not its own: a sub-agent's turn is the call's that runs it.
    work: Option<prompt::Work>,
    ledger: TurnLedger,
    #[cfg(any(test, feature = "testing"))]
    hold: Option<Hold>,
}

/// A turn's task: the conversation read first when the last turn's death left it unread, the
/// outcomes ready read, then the turn, whose first act is the engine's own admission.
async fn run_turn(
    agent: Arc<Agent>,
    arrivals: Arc<SessionArrivals>,
    store: Store,
    conversation: Option<Conversation>,
    begun: Begun,
    cancellation: TurnCancellation,
) -> Ran {
    let mut conversation = match conversation {
        Some(conversation) => conversation,
        None => match read_again(&agent).await {
            Ok(conversation) => conversation,
            Err(error) => return (None, Err(error)),
        },
    };
    #[cfg(any(test, feature = "testing"))]
    let hold = begun.hold;
    let Begun {
        prepared,
        id,
        held,
        work,
        ledger,
        ..
    } = begun;
    let input = match prepared {
        Prepared::Input(input) => {
            let (outcomes, waited) = claim_outcomes(&agent, &arrivals, cancellation.token()).await;
            input.riding(outcomes).grace_waited(waited)
        }
        Prepared::Outcomes => {
            let (outcomes, waited) = claim_outcomes(&agent, &arrivals, cancellation.token()).await;
            // A turn's pause delivered them first, or a turn cannot start now: they wait for one
            // that can.
            if outcomes.is_empty() {
                return (Some(conversation), Err(MekaError::EmptyPrompt));
            }
            meka_agent::TurnInput::outcomes(outcomes).grace_waited(waited)
        }
        Prepared::Compaction(compact) => {
            let compacted = compact_between_turns(
                &agent,
                &store,
                &mut conversation,
                compact,
                id,
                ledger,
                &cancellation,
            )
            .await;
            #[cfg(any(test, feature = "testing"))]
            if let Some(hold) = hold {
                hold.here().await;
            }
            return (Some(conversation), compacted);
        }
    };
    // In the ledger before the first await after the read, so the settle of a turn whose task
    // dies from here on knows which outcomes it held.
    let input = input.identified(id).ledger(ledger);
    let stop = cancellation.token().clone();
    let turn = agent.run_turn(&mut conversation, input, cancellation);
    let result = match work {
        Some(work) => prompt::as_work(work, turn).await,
        None => prompt::within_turn(id, held, stop, turn).await,
    };
    (Some(conversation), result)
}

/// A compaction's task past reading the conversation: refused once the conversation has moved
/// past where its caller read it, then the engine's compaction between turns, a turn of its own
/// under `id` in `ledger`, which the session holds.
async fn compact_between_turns(
    agent: &Agent,
    store: &Store,
    conversation: &mut Conversation,
    compact: Compact,
    id: Uuid,
    ledger: TurnLedger,
    cancellation: &TurnCancellation,
) -> Result<TurnOutcome> {
    if let Some(session) = agent.session_id() {
        edits::precondition(store, session, compact.unless_changed).await?;
    }
    // A caller of the runtime stands in for a person, not for the model asking on its own behalf.
    let request = meka_tools::session::CompactRequest {
        trigger: CompactionTrigger::Manual,
        instructions: compact.instructions,
        keep_recent: compact.keep_recent,
        request_in_flight: None,
    };
    let stop = cancellation.token().clone();
    let compacting = agent.compact_between_turns(conversation, request, cancellation, id, ledger);
    let record = prompt::within_turn(id, false, stop, compacting).await?;
    Ok(TurnOutcome {
        stop_reason: record.last_stop(),
        explanation: record.last_stop_explanation().map(str::to_string),
    })
}

/// The session's outcomes not delivered yet, read for a turn to carry when one can: none when the
/// session runs no background work, has no row, or a turn could not start now, so that a turn of
/// outcomes alone does not open to be refused. The session reads them, asked through `arrivals`;
/// the save of the turn's opening delivers them. Beside them, the turn's MCP grace when the
/// question waited it out, so the turn does not wait it again. A `stop` ends the wait with nothing
/// read and no grace handed on: a turn of outcomes alone then opens on nothing, and any other goes
/// on to its own admission,
/// which refuses it while a server still connects and otherwise opens it, to stop at the top of
/// its first round.
async fn claim_outcomes(
    agent: &Agent,
    arrivals: &SessionArrivals,
    stop: &tokio_util::sync::CancellationToken,
) -> (Vec<BackgroundTask>, Option<meka_agent::GraceWaited>) {
    if agent.session_id().is_none() || !agent.background_enabled() {
        return (Vec::new(), None);
    }
    match agent.ensure_ready_for_turn(stop).await {
        meka_agent::Readiness::Ready(waited) => (arrivals.claim().await, Some(waited)),
        meka_agent::Readiness::Refused(waited, error) => {
            tracing::warn!(
                "holding background task outcomes: a turn cannot start right now: {error}"
            );
            (Vec::new(), Some(waited))
        }
        meka_agent::Readiness::Stopped => (Vec::new(), None),
    }
}

/// Settle a turn whose task died, then read the conversation again, which died with the task.
///
/// A task that dies inside the save of a message carrying outcomes may leave the message written,
/// and the outcomes delivered with it, before the write was reported to the session. What the
/// turn held for a message it had not seen saved is read as the store holds it, and what that
/// write delivered is answered for the session to tell. Read ahead of the settle, whose own save
/// of the turn's opening reports what it delivers like any write: read after it, those would be
/// told twice.
async fn settle_dead(
    agent: Arc<Agent>,
    store: Store,
    ledger: TurnLedger,
    failure: MekaError,
    stopped_for: Option<CancelReason>,
) -> Settled {
    let mut delivered = Vec::new();
    for outcome in ledger.claimed() {
        match store
            .background_store()
            .background_task_by_id(&outcome.id)
            .await
        {
            Ok(Some(row)) if row.delivered_at.is_some() => delivered.push(row),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!("failed to read background task {}: {error}", outcome.id);
            }
        }
    }
    let settlement = agent.settle_dead_turn(&ledger, &failure, stopped_for).await;
    let conversation = read_again(&agent).await;
    Settled {
        settlement,
        conversation,
        delivered,
    }
}

/// The conversation as the store holds it, with what the agent keeps against it reset: the two
/// calls [`Agent::settle_dead_turn`] names, in its order.
async fn read_again(agent: &Agent) -> Result<Conversation> {
    let conversation = match agent.session_id() {
        Some(session) => agent.load_conversation(session).await?,
        None => Conversation::new(),
    };
    agent.reset_conversation_markers(&conversation).await;
    Ok(conversation)
}

/// What a turn whose task died failed on, as its row records it and every host is told: one fixed
/// sentence, since how the task died (its id, a panic's own message) is for the log alone.
fn task_died() -> MekaError {
    MekaError::Internal("the turn's task ended before the turn did".to_string())
}

/// How a sub-agent's turn ended, as the call that ran it reports it: how it stopped and what its
/// provider said about that, or what it failed on, and its last words.
fn child_ending(outcome: &Outcome, conversation: Option<&Conversation>) -> ChildEnding {
    ChildEnding {
        outcome: match outcome {
            Outcome::Returned(Ok(outcome)) => Ok(ChildStop {
                reason: outcome.stop_reason,
                explanation: outcome.explanation.clone(),
            }),
            Outcome::Returned(Err(error)) => Err(error.clone()),
            Outcome::Died { .. } => Err(task_died()),
        },
        last_text: conversation.and_then(Conversation::last_assistant_text),
    }
}

/// What the caller of an edit whose task died, or whose session's did, is told: one fixed
/// sentence for what it was `doing`, as [`task_died`] is for a turn.
pub(super) fn edit_died(doing: &str) -> MekaError {
    MekaError::Internal(format!("the session's task to {doing} ended before it did"))
}

/// What a session's tree has spent, by the counters the session and its sub-agents share.
fn tree_spend(agent: &Agent) -> TurnUsage {
    let spent = agent.session_stats_snapshot();
    TurnUsage {
        input_tokens: spent.input_tokens,
        output_tokens: spent.output_tokens,
        cache_creation_input_tokens: spent.cache_creation_input_tokens,
        cache_read_input_tokens: spent.cache_read_input_tokens,
    }
}

/// A turn's end, built from its ending (the engine's, or the dead turn's settlement), whether its
/// prompt was taken back, who opened it (`source`, as its start said), the log's end, what the
/// tree spent across it (`spent`, the counters now) and, live only, the error a failed turn ended
/// on.
fn closing_of(
    turn: &Turn,
    outcome: Outcome,
    position: RowPosition,
    ended_at: DateTime<Utc>,
    spent: TurnUsage,
    source: TurnSource,
) -> TurnClosing {
    let recorded = || turn.ended.clone().or_else(|| turn.ledger.ending());
    let (ending, explanation, error) = match outcome {
        Outcome::Returned(Ok(outcome)) => (recorded(), outcome.explanation, None),
        Outcome::Returned(Err(error)) => (recorded(), None, Some(error)),
        Outcome::Died { settlement, .. } => (
            settlement
                .map(|settlement| settlement.ending)
                .or_else(recorded),
            None,
            Some(task_died()),
        ),
    };
    let ending = ending.unwrap_or_else(|| {
        tracing::warn!("turn {} ended with nothing on record of how", turn.id);
        let unrecorded = MekaError::Internal("the turn ended with no ending on record".to_string());
        TurnEnding::failed(error.as_ref().unwrap_or(&unrecorded), TurnUsage::default())
    });
    // The tree's counters across the turn: what ran beside it in the same tree is in them too.
    let tree_usage = TurnUsage {
        input_tokens: spent.input_tokens.saturating_sub(turn.spent.input_tokens),
        output_tokens: spent.output_tokens.saturating_sub(turn.spent.output_tokens),
        cache_creation_input_tokens: spent
            .cache_creation_input_tokens
            .saturating_sub(turn.spent.cache_creation_input_tokens),
        cache_read_input_tokens: spent
            .cache_read_input_tokens
            .saturating_sub(turn.spent.cache_read_input_tokens),
    };
    let failure = error
        .filter(|_| ending.status == TurnStatus::Failed)
        .map(Arc::new);
    TurnClosing {
        turn_id: turn.id,
        ended_at,
        ending,
        tree_usage,
        explanation,
        prompt_withdrawn: turn.ledger.took_its_prompt_back(),
        source,
        position,
        failure,
    }
}

// The turn in flight, as a late joiner is told it.

/// What the session keeps of an event under the id it is published with.
enum Kept {
    LastTurn(TurnClosing),
    OpeningMessage(Recorded),
}

/// What a late joiner needs to draw the turn in flight, kept as the session publishes it.
struct InFlight {
    opening: TurnOpening,
    /// The turn's opening message, once its row is published, under the id it was published
    /// with: the turn's first user-role row that stands under no preview, or the message a join
    /// took it for.
    message: Option<Numbered<Recorded>>,
    /// The parts of every message no row has come for yet, as published, each part's deltas of
    /// one kind joined into one: the size of the reply, not of its stream.
    parts: Vec<PartEvent>,
}

impl InFlight {
    fn new(opening: TurnOpening) -> Self {
        Self {
            opening,
            message: None,
            parts: Vec::new(),
        }
    }

    fn view(&self) -> TurnInFlight {
        TurnInFlight {
            opening: self.opening.clone(),
            message: self.message.clone(),
            reply: self.parts.clone(),
        }
    }

    /// Keep what `recorded` changes of the turn, answering whether it is the turn's opening
    /// message, which the session keeps once it knows the id it is published with.
    fn recorded(&mut self, recorded: &Recorded) -> bool {
        // A join took the opening message: the message it joined, the next row, takes its place.
        if let Row::Join { rows } = &recorded.row
            && self.message.as_ref().is_some_and(|message| {
                rows.iter()
                    .any(|taken| taken.contains(&message.event.position))
            })
        {
            self.message = None;
        }
        let opening = self.message.is_none()
            && recorded.turn_id == Some(self.opening.turn_id)
            && recorded.preview.is_none()
            && matches!(&recorded.row, Row::Message { body, .. } if body.role == Role::User);
        // The row holds what its parts drew, and history says it from here on.
        if let Some(Preview::Message(message)) = &recorded.preview {
            self.parts.retain(|kept| part_ref(kept).message != *message);
        }
        opening
    }

    /// Keep `event`, a delta joined to its part's last delta of the same kind. A running command's
    /// output is not kept, as the replay ring keeps none: it is progress, not the reply. A part
    /// that was dropped leaves nothing: there is nothing of it to draw.
    fn keep(&mut self, event: &PartEvent) {
        match event {
            PartEvent::Dropped { part } => {
                self.parts.retain(|kept| part_ref(kept) != *part);
                return;
            }
            PartEvent::Delta { part, delta } => {
                if matches!(delta, PartDelta::Output(_)) {
                    return;
                }
                let last = self.parts.iter_mut().rev().find_map(|kept| match kept {
                    PartEvent::Delta {
                        part: at,
                        delta: kept,
                    } if *at == *part
                        && std::mem::discriminant(&*kept) == std::mem::discriminant(delta) =>
                    {
                        Some(kept)
                    }
                    _ => None,
                });
                if let Some(kept) = last
                    && join(kept, delta)
                {
                    return;
                }
            }
            PartEvent::Started { .. } | PartEvent::Completed { .. } => {}
        }
        self.parts.push(event.clone());
    }
}

/// Join `delta` to `kept` when they are of one kind: words to words and reasoning to reasoning;
/// an estimate, a progress report and a sub-agent's activity replace the one before.
fn join(kept: &mut PartDelta, delta: &PartDelta) -> bool {
    if std::mem::discriminant(kept) != std::mem::discriminant(delta) {
        return false;
    }
    match (kept, delta) {
        (PartDelta::Text(kept), PartDelta::Text(more))
        | (PartDelta::Reasoning(kept), PartDelta::Reasoning(more)) => {
            kept.push_str(more);
            true
        }
        (PartDelta::Output(_), _) => false,
        (kept, delta) => {
            kept.clone_from(delta);
            true
        }
    }
}

fn part_ref(event: &PartEvent) -> PartRef {
    match event {
        PartEvent::Started { part, .. }
        | PartEvent::Delta { part, .. }
        | PartEvent::Completed { part, .. }
        | PartEvent::Dropped { part } => *part,
    }
}

#[cfg(test)]
pub(super) mod tests;
