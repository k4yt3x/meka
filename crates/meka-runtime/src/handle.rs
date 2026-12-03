//! A session's handle: the one way to send it a command, and the answers that come back.
//!
//! The handle is the mailbox. Each command method puts its message in the session's mailbox before
//! it returns and answers with a [`Pending`], so two commands called one after the other are served
//! in that order whether or not anyone awaited the first, also while the session is still opening.

use std::{
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use meka_base::{
    checklist::ChecklistItem,
    conversation::{ContentBlock, InboxClass, PromptRetention},
    error::{MekaError, Result},
    image::ImageSource,
    inbox::InboxItem,
    permission::Permission,
    task::{BackgroundTask, Canceled},
    turn::CancelReason,
};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

use super::{
    edits::{Compact, Compacted, Fork, ForkedCopy, RewindTo, Rewound, Transcript},
    event::{
        Answer as PromptAnswer, ObserverId, PromptEvent, PromptId, RowPosition, SessionRecord,
        SessionSettings, SessionState, TurnOpening,
    },
    observer::{Observer, Subscription},
    tree::RunsStopped,
};

/// Where the session's task sends a command's answer.
pub(super) type Answer<T> = oneshot::Sender<Result<T>>;

/// Send `answer` its `result`. A caller that dropped its [`Pending`] has stopped listening, and
/// the command it sent was served all the same.
pub(super) fn reply<T>(answer: Answer<T>, result: Result<T>) {
    if answer.send(result).is_err() {
        tracing::debug!("a command's caller stopped waiting for its answer");
    }
}

/// What the mailbox carries: one message per command, each with where its answer goes.
pub(super) enum Command {
    Start {
        turn: NewTurn,
        answer: Answer<TurnAdmitted>,
    },
    Stop {
        turn: Option<Uuid>,
        reason: CancelReason,
        answer: Answer<Stopped>,
    },
    /// The observer `by`, or the session's client, answers the prompt `prompt` with `given`.
    Answer {
        /// The observer that answers; none for an answer on the session's client's behalf.
        by: Option<ObserverId>,
        prompt: PromptId,
        given: PromptAnswer,
        answer: Answer<()>,
    },
    Status {
        answer: Answer<SessionStatus>,
    },
    Attach {
        observer: Observer,
        /// Sent by the process for a watcher of its own: not activity for the session's idle
        /// clock.
        quietly: bool,
        answer: Answer<Subscription>,
    },
    Set {
        changes: Vec<SettingChange>,
        answer: Answer<SessionRecord>,
    },
    Tools {
        answer: Answer<Vec<ToolEntry>>,
    },
    Enqueue {
        item: NewInboxItem,
        answer: Answer<Enqueued>,
    },
    Withdraw {
        item: Uuid,
        answer: Answer<InboxItem>,
    },
    Compact {
        compact: Compact,
        answer: Answer<Compacted>,
    },
    Rewind {
        to: RewindTo,
        unless_changed: Option<RowPosition>,
        answer: Answer<Rewound>,
    },
    Fork {
        fork: Fork,
        answer: Answer<ForkedCopy>,
    },
    Export {
        answer: Answer<meka_store::export::SessionExport>,
    },
    Transcript {
        answer: Answer<Transcript>,
    },
    Delete {
        answer: Answer<()>,
    },
    /// Work may wait for the session: open a turn for it if it may.
    Wake,
    /// The process queued the fire `item` for the session, which took the place of the waiting
    /// fire `replaces`: tell it, then wake. Answered once it is told, or found taken already; a
    /// session that closes before it tells it answers why, or drops the answer, and the sender
    /// tells it then.
    Arrived {
        item: Uuid,
        replaces: Option<Uuid>,
        answer: Answer<()>,
    },
    /// The registry's stage holds a server's listing, staged where the client told it: an idle
    /// session takes it, a busy one leaves it for the engine or the flight's end. No answer.
    ToolsChanged,
    /// The interrupts `items` wait for the session, as the process read them while its turn was
    /// in flight. No answer.
    InterruptsWaiting {
        items: Vec<Uuid>,
    },
    /// A profile or a project was renamed in the installation and on the rows: the session takes
    /// the new name where it holds the old one, and tells its record once the rename is served.
    /// No answer.
    Renamed(Renaming),
    /// The renames taken since the last one told are served: the session tells its record. No
    /// answer.
    RenamesServed,
    /// The installation may have been served again: the session tells its record when what its
    /// profile serves changed, or a rename it took is served now. No answer.
    Refit,
    /// A retention sweep the process ran took rows of the session's history: the session tells
    /// its observers. No answer.
    Swept,
    /// A prompt its root holds for a sub-agent's work opened or closed: the sub-agent publishes
    /// it. No answer.
    Mirror(PromptEvent),
    /// Let the session go as `leave` says, and with `undelivered` what becomes of the outcomes not
    /// delivered yet.
    Release {
        leave: Leave,
        undelivered: Undelivered,
        answer: Answer<Released>,
    },
    /// Cancel the session's background task `task`: recorded canceled, then its run told to stop.
    CancelRun {
        task: String,
        answer: Answer<Canceled>,
    },
    /// Cancel every background task of the session: recorded canceled, then each run whose row
    /// moved told to stop. A failure of the cancel is answered inside, the session's own outside.
    StopRuns {
        answer: Answer<Result<RunsStopped>>,
    },
    /// Cancel the session's schedule `id` with the fires it had waiting, each told as the cancel
    /// left it.
    CancelSchedule {
        id: String,
        answer: Answer<meka_store::schedule::CanceledSchedule>,
    },
    /// Abort the running turn's task, as a task that is dropped or panics ends.
    #[cfg(test)]
    AbortTurn,
    /// Abort the running turn's task once the session has answered its next boundary's take, or
    /// its opening's claim, before the turn has read the answer.
    #[cfg(test)]
    AbortAfterTheTake,
    /// Serve nothing until `until` answers or is dropped, as a session stuck in a call does.
    #[cfg(any(test, feature = "testing"))]
    StallForTest {
        until: oneshot::Receiver<()>,
    },
    /// Hold the task of the next edit or compaction once its work is done, before it returns:
    /// `reached` is told it got there, and it goes on once `until` answers or is dropped.
    #[cfg(any(test, feature = "testing"))]
    HoldFlightForTest {
        reached: oneshot::Sender<()>,
        until: oneshot::Receiver<()>,
    },
    /// Hold the session's task once, where `at` says: `reached` is told it got there, and it goes
    /// on once `until` answers or is dropped.
    #[cfg(test)]
    HoldAtForTest {
        at: super::session::HeldAt,
        reached: oneshot::Sender<()>,
        until: oneshot::Receiver<()>,
    },
    /// Hear nothing a child tells but at a flight's end, until `until` answers or is dropped.
    #[cfg(test)]
    HoldChildrenForTest {
        until: oneshot::Receiver<()>,
    },
}

/// How a session is let go: by whom, which says what its turn is stopped for, and how long a turn
/// stopped for it is waited for before it is given up on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Leave {
    pub(crate) by: LetGoBy,
    /// None: the turn is waited for to its end. Some: a turn still running this long after the
    /// release is aborted, settled as a dead one, and said to be abandoned.
    pub(crate) give_up_after: Option<Duration>,
}

/// Who lets a session go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LetGoBy {
    /// Whoever holds it, the process's shutdown among them: nobody asked for its work to stop.
    Holder,
    /// Its parent, or the call of its parent's that runs its turn.
    Parent,
}

impl Leave {
    /// A release its holder asks for, the turn waited for to its end and the session let go to be
    /// opened again.
    pub(crate) const ASKED: Self = Self {
        by: LetGoBy::Holder,
        give_up_after: None,
    };

    /// A release its holder asks for, the turn waited for up to `grace` and then given up on.
    pub(crate) fn within(grace: Duration) -> Self {
        Self {
            give_up_after: Some(grace),
            ..Self::ASKED
        }
    }

    /// What the turn is stopped for, the process `leaving` or not: by its holder, as the shutdown's
    /// once the process is leaving and as abandoned before; by its parent, as its parent's.
    pub(crate) fn reason(self, leaving: bool) -> CancelReason {
        match self.by {
            LetGoBy::Holder if leaving => CancelReason::ServerShutdown,
            LetGoBy::Holder => CancelReason::Abandoned,
            LetGoBy::Parent => CancelReason::Parent,
        }
    }
}

/// What anything reads of a session without sending it a command: the session's task is its only
/// writer, and changes it in place as a fact it shows changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    pub state: SessionState,
    /// What the session runs as: none while it opens.
    pub settings: Option<SessionSettings>,
    /// How many prompts are open, waiting on an answer.
    pub prompts_open: usize,
    /// The checklist, as the session last told it.
    pub checklist: Vec<ChecklistItem>,
    /// How full the context is, as its last measurement said.
    pub gauge: ContextGauge,
    /// The turn in flight, from its announcement to its end.
    pub turn: Option<TurnOpening>,
    /// How many of its background runs run here that no stop has reached.
    pub tasks_running: usize,
    /// How many of its children are at work.
    pub children_at_work: usize,
}

impl Live {
    /// A session that has not opened yet.
    pub(super) const OPENING: Self = Self {
        state: SessionState::Opening,
        settings: None,
        prompts_open: 0,
        checklist: Vec::new(),
        gauge: ContextGauge::UNMEASURED,
        turn: None,
        tasks_running: 0,
        children_at_work: 0,
    };
}

/// How full a session's context is: none for what nothing has measured, which is not zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContextGauge {
    /// The tokens behind the most recent provider round.
    pub used: Option<u64>,
    /// The window of the profile that measured them.
    pub window: Option<u64>,
    /// The system prompt and the tool schemas: the part of the window a compaction cannot
    /// reclaim, as the last round estimated it.
    pub overhead: Option<u64>,
}

impl ContextGauge {
    /// A context nothing has measured.
    pub(crate) const UNMEASURED: Self = Self {
        used: None,
        window: None,
        overhead: None,
    };
}

/// A session's mailbox, which exists before the session is open. Clones send to the same session;
/// dropping every one of them does not end it.
#[derive(Clone)]
pub struct SessionHandle {
    mailbox: mpsc::UnboundedSender<Command>,
    /// The session's id once its row is written, which only the session's task sets.
    id: Arc<OnceLock<Uuid>>,
    live: watch::Receiver<Live>,
    /// Why the session never opened, set before its mailbox closes: what a command sent after
    /// that is answered with.
    failed: Arc<OnceLock<MekaError>>,
}

impl SessionHandle {
    pub(super) fn new(
        mailbox: mpsc::UnboundedSender<Command>,
        id: Arc<OnceLock<Uuid>>,
        live: watch::Receiver<Live>,
    ) -> Self {
        Self {
            mailbox,
            id,
            live,
            failed: Arc::default(),
        }
    }

    /// Where the session's task says why it never opened, before it closes the mailbox.
    pub(super) fn failed(&self) -> Arc<OnceLock<MekaError>> {
        Arc::clone(&self.failed)
    }

    /// The session's id, or none until its row is written.
    pub fn id(&self) -> Option<Uuid> {
        self.id.get().copied()
    }

    /// The session as its task shows it now, read without a command.
    pub fn live(&self) -> Live {
        self.live.borrow().clone()
    }

    /// The session as its task shows it, to watch for its changes.
    pub fn watch_live(&self) -> watch::Receiver<Live> {
        self.live.clone()
    }

    /// Tell the handle the id of the session's row, so the session is reached by it from then on:
    /// ahead of the write for a row its opening writes, and once the engine says so for one
    /// written at its first turn.
    pub(super) fn written(&self, id: Uuid) {
        if self.id.set(id).is_err() && self.id.get() != Some(&id) {
            tracing::warn!("session {id} was told an id other than the one it has");
        }
    }

    /// Until the session is gone: closed, or its opening failed, and its task done with what it
    /// held.
    pub(super) async fn closed(&self) {
        self.mailbox.closed().await;
    }

    /// Whether the session is gone.
    pub(super) fn is_gone(&self) -> bool {
        self.mailbox.is_closed()
    }

    /// Whether `other` sends to the same session.
    pub fn is_same_session_as(&self, other: &Self) -> bool {
        self.mailbox.same_channel(&other.mailbox)
    }

    /// Start a turn: answered with its id once the session's admission and the engine's have both
    /// passed. A refused start is told to its caller alone.
    pub fn start(&self, turn: NewTurn) -> Pending<TurnAdmitted> {
        self.send(|answer| Command::Start { turn, answer })
    }

    /// Stop the running turn, or only if it is `turn` when one is named, as somebody asking: what
    /// it was opened on is taken back.
    pub fn stop(&self, turn: Option<Uuid>) -> Pending<Stopped> {
        self.stop_for(turn, CancelReason::Client)
    }

    /// [`Self::stop`], for `reason`: what the runtime sends for a stop of its own.
    pub(crate) fn stop_for(&self, turn: Option<Uuid>, reason: CancelReason) -> Pending<Stopped> {
        self.send(|answer| Command::Stop {
            turn,
            reason,
            answer,
        })
    }

    /// Answer a prompt the session has open, as the observer `by`: refused as
    /// [`MekaError::PromptGone`] when it is no longer open, the first answer having won,
    /// [`MekaError::NotAnAnswerer`] when `by` did not attach as one that answers its kind, and
    /// [`MekaError::AnswerMismatch`] for an answer of the other kind.
    pub fn answer(&self, by: ObserverId, prompt: PromptId, answer: PromptAnswer) -> Pending<()> {
        self.send(|reply| Command::Answer {
            by: Some(by),
            prompt,
            given: answer,
            answer: reply,
        })
    }

    /// Answer a prompt the session has open on its client's behalf, by no observer: what a host
    /// whose client answers by a request of its own, which the host has admitted, answers through.
    /// It attends nothing, so no prompt's grace or limit moves for it and nothing is asked of it.
    /// Refused as [`Self::answer`] is but for the observer.
    pub fn answer_for_the_client(&self, prompt: PromptId, answer: PromptAnswer) -> Pending<()> {
        self.send(|reply| Command::Answer {
            by: None,
            prompt,
            given: answer,
            answer: reply,
        })
    }

    pub fn status(&self) -> Pending<SessionStatus> {
        self.send(|answer| Command::Status { answer })
    }

    /// Watch the session: the subscription's first event is the session as it is now.
    pub fn attach(&self, observer: Observer) -> Pending<Subscription> {
        self.send(|answer| Command::Attach {
            observer,
            quietly: false,
            answer,
        })
    }

    /// [`Self::attach`], for a watcher the process attaches: a session it watches is let go for
    /// idleness all the same.
    pub(super) fn attach_quietly(&self, observer: Observer) -> Pending<Subscription> {
        self.send(|answer| Command::Attach {
            observer,
            quietly: true,
            answer,
        })
    }

    /// Change a setting, answered with the session's record after it. The level, the approvals
    /// switch, the title and the pin change any time; the profile, the project and the directory
    /// only while no turn runs ([`MekaError::TurnInFlight`]). A change is written to the row
    /// before anything a turn reads moves, so a write the store refuses is a refused change.
    pub fn set(&self, change: SettingChange) -> Pending<SessionRecord> {
        self.set_all(vec![change])
    }

    /// Change several settings at once, all or none: each is checked as [`Self::set`] checks one,
    /// all of them before anything is written, then the row is written once and one record is
    /// published. Answered with the session's record after them.
    pub(crate) fn set_all(&self, changes: Vec<SettingChange>) -> Pending<SessionRecord> {
        self.send(|answer| Command::Set { changes, answer })
    }

    /// The tools the session's turns may call.
    pub fn tools(&self) -> Pending<Vec<ToolEntry>> {
        self.send(|answer| Command::Tools { answer })
    }

    /// Leave an item for the session: answered with it as the store has it, and whether its key
    /// was used before. One that arrives while no turn runs opens a turn when the session may
    /// open one; one that arrives mid-turn is the turn's to read at its next pause.
    pub fn enqueue(&self, item: NewInboxItem) -> Pending<Enqueued> {
        self.send(|answer| Command::Enqueue { item, answer })
    }

    /// Take back an item of this session's that is still waiting, answered with it as it is
    /// after.
    pub(crate) fn withdraw(&self, item: Uuid) -> Pending<InboxItem> {
        self.send(|answer| Command::Withdraw { item, answer })
    }

    /// Compact the conversation between turns, answered once the compaction has ended: a turn of
    /// its own, with a slot and both turn events, refused as a turn's start is and, unless
    /// `compact` says otherwise, once the conversation has moved past where it was read.
    pub fn compact(&self, compact: Compact) -> Pending<Compacted> {
        self.send(|answer| Command::Compact { compact, answer })
    }

    /// Take the conversation back to `to`, in memory and in its rows, unless it has moved past
    /// `unless_changed`: refused while anything is in flight.
    pub fn rewind(&self, to: RewindTo, unless_changed: Option<RowPosition>) -> Pending<Rewound> {
        self.send(|answer| Command::Rewind {
            to,
            unless_changed,
            answer,
        })
    }

    /// Copy the session as `fork` asks, answered with the copy's record and the claim that holds
    /// it for whoever continues in it: refused while anything is in flight, or while its
    /// sub-agents are at work.
    pub(crate) fn fork(&self, fork: Fork) -> Pending<ForkedCopy> {
        self.send(|answer| Command::Fork { fork, answer })
    }

    /// The session's archive, made while it stands still: refused while anything is in flight.
    pub(crate) fn export(&self) -> Pending<meka_store::export::SessionExport> {
        self.send(|answer| Command::Export { answer })
    }

    /// The session's transcript, read while it stands still: refused while anything is in flight.
    pub(crate) fn transcript(&self) -> Pending<Transcript> {
        self.send(|answer| Command::Transcript { answer })
    }

    /// Delete the session's rows, its tree's with them, and let it go as deleted: refused while
    /// anything is in flight, and answered once it has closed.
    pub(crate) fn delete(&self) -> Pending<()> {
        self.send(|answer| Command::Delete { answer })
    }

    /// Say that work may wait for the session, which opens a turn for it if the session is idle
    /// and may: what the watcher sends.
    pub(crate) fn wake(&self) {
        if self.mailbox.send(Command::Wake).is_err() {
            tracing::debug!("a wake reached a session that is gone");
        }
    }

    /// [`Self::wake`], for a test that left work for the session past every door that wakes it.
    #[cfg(any(test, feature = "testing"))]
    pub fn wake_for_test(&self) {
        self.wake();
    }

    /// [`Self::wake`], for a fire the process queued for the session, `item`, which took the place
    /// of the waiting fire `replaces`: the session tells it while it still waits, ahead of the turn
    /// it opens. Answered once the session has told it, or found it taken; refused when the
    /// session closed before it could, which leaves it to the caller to tell.
    pub(super) fn arrived(&self, item: Uuid, replaces: Option<Uuid>) -> Pending<()> {
        self.send(|answer| Command::Arrived {
            item,
            replaces,
            answer,
        })
    }

    /// Tell the session that `renaming` was made in the installation and on the rows, which it
    /// takes where it holds the old name, telling nothing of it yet: what an edit of the
    /// installation sends, and waits on nothing.
    pub(super) fn renamed(&self, renaming: Renaming) {
        if self.mailbox.send(Command::Renamed(renaming)).is_err() {
            tracing::debug!("a rename reached a session that is gone");
        }
    }

    /// Tell the session that the renames it took are served, so it tells its record: what an
    /// edit of the installation sends once the file is served, and waits on nothing.
    pub(super) fn renames_served(&self) {
        if self.mailbox.send(Command::RenamesServed).is_err() {
            tracing::debug!("a served rename reached a session that is gone");
        }
    }

    /// Tell the session that the installation may have been served again, so it tells its record
    /// when what its profile serves changed, or a rename it took is served now: what an edit of the
    /// installation sends once it has run, and waits on nothing.
    pub(super) fn refit(&self) {
        if self.mailbox.send(Command::Refit).is_err() {
            tracing::debug!("a refit reached a session that is gone");
        }
    }

    /// Tell the session that a retention sweep the process ran took rows of its history, so it
    /// tells its observers: what the store-wide sweep sends, and waits on nothing.
    pub(super) fn swept(&self) {
        if self.mailbox.send(Command::Swept).is_err() {
            tracing::debug!("a sweep reached a session that is gone");
        }
    }

    /// Tell a sub-agent's session of a prompt its root holds for its work, as it opens or closes:
    /// what the root sends, and waits on nothing.
    pub(super) fn mirror(&self, event: PromptEvent) {
        if self.mailbox.send(Command::Mirror(event)).is_err() {
            tracing::debug!("a prompt reached a sub-agent that is gone");
        }
    }

    /// Tell the session that the interrupts `items` wait for it, as the process read them: what
    /// another process left while its turn is in flight.
    pub(super) fn interrupts_waiting(&self, items: Vec<Uuid>) {
        if self
            .mailbox
            .send(Command::InterruptsWaiting { items })
            .is_err()
        {
            tracing::debug!("interrupts reached a session that is gone");
        }
    }

    /// Stop the turn, see it settled, and let the session go: every subscription ends with
    /// `Closed`. The turn is stopped as its holder going, not as anybody asking, so what it was
    /// opened on waits for whoever serves the session next; it is recorded `server_shutdown` once
    /// the process is leaving, `abandoned` before. The outcomes not delivered yet are handed back,
    /// marked delivered, only when `undelivered` asks; otherwise they stay for the session's next
    /// turn, wherever it runs. Never refused: a release that reaches a session already gone answers
    /// that nothing was stopped, and once the session has closed every other command is answered
    /// [`MekaError::SessionClosed`].
    pub fn release(&self, undelivered: Undelivered) -> Pending<Released> {
        self.release_for(Leave::ASKED, undelivered)
    }

    /// [`Self::release`], with a turn still running `grace` after it given up on: aborted, and
    /// settled as a dead one.
    pub fn release_within(&self, grace: Duration, undelivered: Undelivered) -> Pending<Released> {
        self.release_for(Leave::within(grace), undelivered)
    }

    /// [`Self::release`], as `leave` says: what the runtime sends a session it lets go.
    pub(crate) fn release_for(&self, leave: Leave, undelivered: Undelivered) -> Pending<Released> {
        self.send(|answer| Command::Release {
            leave,
            undelivered,
            answer,
        })
        .when_gone(Released::nothing)
    }

    /// Cancel the background task `task`, a run of this session's: what [`super::tree::Tasks`]
    /// sends a session resident here.
    pub(super) fn cancel_run(&self, task: String) -> Pending<Canceled> {
        self.send(|answer| Command::CancelRun { task, answer })
    }

    /// Cancel every background task of the session.
    pub(super) fn stop_runs(&self) -> Pending<Result<RunsStopped>> {
        self.send(|answer| Command::StopRuns { answer })
    }

    /// Cancel schedule `id`, one of this session's: what [`super::schedules::Schedules`] sends a
    /// session resident here.
    pub(super) fn cancel_schedule(
        &self,
        id: String,
    ) -> Pending<meka_store::schedule::CanceledSchedule> {
        self.send(|answer| Command::CancelSchedule { id, answer })
    }

    /// Abort the running turn's task from outside, as a task that is dropped or panics ends.
    #[cfg(test)]
    pub(crate) fn abort_turn_for_test(&self) {
        if self.mailbox.send(Command::AbortTurn).is_err() {
            tracing::debug!("an abort reached a session that is gone");
        }
    }

    /// Abort the running turn's task once the session has answered its next boundary's take, or
    /// its opening's claim.
    #[cfg(test)]
    pub(crate) fn abort_after_the_take_for_test(&self) {
        if self.mailbox.send(Command::AbortAfterTheTake).is_err() {
            tracing::debug!("an abort reached a session that is gone");
        }
    }

    /// Make the session serve nothing, as one stuck in a call, until the answer is sent or
    /// dropped.
    #[cfg(any(test, feature = "testing"))]
    pub fn stall_for_test(&self) -> oneshot::Sender<()> {
        let (go_on, until) = oneshot::channel();
        if self.mailbox.send(Command::StallForTest { until }).is_err() {
            tracing::debug!("a stall reached a session that is gone");
        }
        go_on
    }

    /// Hold the task of the session's next edit or compaction once its work is done: answers where
    /// it is told it got there, and what lets it go on, by answering or by being dropped.
    #[cfg(any(test, feature = "testing"))]
    pub fn hold_the_next_flight_for_test(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, there) = oneshot::channel();
        let (go_on, until) = oneshot::channel();
        if self
            .mailbox
            .send(Command::HoldFlightForTest { reached, until })
            .is_err()
        {
            tracing::debug!("a hold reached a session that is gone");
        }
        (there, go_on)
    }

    /// Hold the session's task once, where `at` says: answers where it is told it got there, and
    /// what lets it go on, by answering or by being dropped.
    #[cfg(test)]
    pub(crate) fn hold_at_for_test(
        &self,
        at: super::session::HeldAt,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, there) = oneshot::channel();
        let (go_on, until) = oneshot::channel();
        if self
            .mailbox
            .send(Command::HoldAtForTest { at, reached, until })
            .is_err()
        {
            tracing::debug!("a hold reached a session that is gone");
        }
        (there, go_on)
    }

    /// Make the session hear what its children tell only at a flight's end, until the answer is
    /// sent or dropped.
    #[cfg(test)]
    pub(crate) fn hold_children_for_test(&self) -> oneshot::Sender<()> {
        let (go_on, until) = oneshot::channel();
        if self
            .mailbox
            .send(Command::HoldChildrenForTest { until })
            .is_err()
        {
            tracing::debug!("a hold reached a session that is gone");
        }
        go_on
    }

    /// Put the command `make` builds in the mailbox now, and answer with where its answer comes.
    /// A session that is gone drops the command, and with it the answer's sender.
    fn send<T>(&self, make: impl FnOnce(Answer<T>) -> Command) -> Pending<T> {
        let (answer, answered) = oneshot::channel();
        let mut failed = None;
        if self.mailbox.send(make(answer)).is_err() {
            tracing::debug!("a command reached a session that is gone");
            failed = self.failed.get().cloned();
        }
        Pending {
            answered,
            gone: None,
            failed,
        }
    }
}

/// The answer to a command already sent: awaiting it, or not, changes nothing about when the
/// command is served. A session that is gone answers [`MekaError::SessionClosed`], unless the
/// command has an answer of its own for that.
pub struct Pending<T> {
    answered: oneshot::Receiver<Result<T>>,
    /// What the command answers when the session is gone.
    gone: Option<fn() -> T>,
    /// Why the session never opened, for a command it could no longer be sent.
    failed: Option<MekaError>,
}

/// An answer that is not a session's: where it is sent, and the [`Pending`] it arrives at.
pub(super) fn answer_later<T>() -> (Answer<T>, Pending<T>) {
    let (answer, answered) = oneshot::channel();
    (answer, Pending {
        answered,
        gone: None,
        failed: None,
    })
}

impl<T> Pending<T> {
    /// The same answer, `gone` when the session is gone.
    fn when_gone(self, gone: fn() -> T) -> Self {
        Self {
            gone: Some(gone),
            ..self
        }
    }
}

impl<T> Future for Pending<T> {
    type Output = Result<T>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let answered = std::task::ready!(Pin::new(&mut self.answered).poll(context));
        Poll::Ready(answered.unwrap_or_else(|_| match self.gone {
            Some(gone) => Ok(gone()),
            // Taken with the answer, never ahead of it: a poll the task's budget puts off is made
            // again, and still has to say why the session never opened.
            None => Err(self.failed.take().unwrap_or(MekaError::SessionClosed)),
        }))
    }
}

// What a command carries and answers.

/// A turn to start, built and checked before it is sent.
pub struct NewTurn {
    pub input: TurnInput,
    pub origin: TurnOrigin,
    /// Keep the prompt, or take it back if the turn produces nothing.
    pub if_unanswered: PromptRetention,
    /// Stopped as abandoned once the session has had no observer at all for the grace; a turn
    /// that is not held is detached and goes on.
    pub held: bool,
}

/// What a turn opens on, as a host sends it. An empty prompt is refused as it is built, before any
/// session is asked.
pub struct TurnInput(meka_agent::TurnInput);

impl TurnInput {
    /// Words, with the images attached to them; [`MekaError::EmptyPrompt`] for blank words with no
    /// image.
    pub fn words(words: String, images: Vec<ImageSource>) -> Result<Self> {
        meka_agent::TurnInput::from_parts(words, images).map(Self)
    }

    /// What a host sends as blocks: an invocation of a skill, or words and what is attached among
    /// them, with the images attached to them; [`MekaError::EmptyPrompt`] for blocks that say
    /// nothing and no image.
    pub fn sent(blocks: Vec<ContentBlock>, images: Vec<ImageSource>) -> Result<Self> {
        meka_agent::TurnInput::sent(blocks, images).map(Self)
    }

    /// The engine's input, for the turn's task.
    pub(super) fn into_engine(self) -> meka_agent::TurnInput {
        self.0
    }
}

/// Who opens a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOrigin {
    /// A person, or a client acting for one, whichever host it arrived through.
    Person,
}

/// A start that was admitted: the turn's id, which every event of the turn carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnAdmitted {
    pub turn_id: Uuid,
}

/// Whether a turn was running when a stop arrived, and which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped {
    pub turn: Option<Uuid>,
}

/// What becomes, at a release, of the session's outcomes not delivered yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undelivered {
    /// They stay undelivered, for the session's next turn: a session let go for idleness or at a
    /// shutdown has nobody to show them to.
    Stay,
    /// They are handed back, marked delivered: a run that ends with its session shows them itself.
    HandBack,
}

/// What a release stopped, and the outcomes it handed back.
#[derive(Debug, Clone)]
pub struct Released {
    /// The turn that was running was stopped, did not end within the shutdown's grace, and was
    /// settled as a dead one.
    pub(crate) abandoned: bool,
    /// The outcomes that were ready, marked delivered, when the release asked for them. A run the
    /// release stopped is none of them: its outcome waits for the session's next opening.
    pub outcomes: Vec<BackgroundTask>,
    /// How many background runs the release told to stop.
    pub runs_stopped: usize,
    /// How many of them did not end within their grace, and were aborted.
    pub runs_given_up: usize,
}

impl Released {
    /// What a release of a session with nothing running answers.
    pub(super) fn nothing() -> Self {
        Self {
            abandoned: false,
            outcomes: Vec::new(),
            runs_stopped: 0,
            runs_given_up: 0,
        }
    }
}

/// When retrying `item` ends: its enqueue plus `ceiling`, or the last time there is for a deadline
/// past it. The one deadline a session gives an item up by and a host shows it by.
pub fn retry_deadline(item: &InboxItem, ceiling: Duration) -> chrono::DateTime<chrono::Utc> {
    item.created_at
        .checked_add_signed(chrono::Duration::from_std(ceiling).unwrap_or(chrono::Duration::MAX))
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC)
}

/// An item to leave for a session, as a host sends it: the store refuses a blank one.
#[derive(Debug, Clone)]
pub struct NewInboxItem {
    pub class: InboxClass,
    /// Who sent it, as the model is shown.
    pub source: Option<String>,
    pub body: String,
    /// The token that sent it and its idempotency key: a key already used on the session by the
    /// same token answers the earlier item.
    pub key: Option<(String, String)>,
}

/// An item left for a session.
#[derive(Debug, Clone)]
pub struct Enqueued {
    /// The item as the store has it.
    pub item: InboxItem,
    /// The key was used before on this session, so the item is the earlier one.
    pub replayed: bool,
}

/// The session as it is now.
#[derive(Debug, Clone)]
pub struct SessionStatus {
    /// Its settings, and its row as the store has it now.
    pub record: SessionRecord,
    pub state: SessionState,
    /// How many of its background runs run here that no stop has reached.
    pub tasks_running: usize,
    /// How many of its children are at work.
    pub children_at_work: usize,
    /// What its tree has spent, by the counters the tree shares: its turns and their tokens.
    pub spend: meka_base::stats::SessionStatsSnapshot,
    /// The reasoning effort its requests carry now, as the provider settled it: the fallback's
    /// while one serves, else its profile's; none when they carry none.
    pub effort: Option<String>,
    /// How many instructions files the session was built with: each file that contributed to its
    /// standing instructions, those `[instructions].files` names in its directory included, or one
    /// for text given whole. None for a sub-agent, whatever its spawn has it inherit of its
    /// parent's.
    pub instructions_files: usize,
}

/// A change of one of a session's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingChange {
    Level(Permission),
    Approvals(bool),
    /// The title to label the session by, or none to label it by its first words again.
    Title(Option<String>),
    Pinned(bool),
    /// The profile, by name, as the installation configures it now.
    Profile(String),
    /// The project, by name, or none to take the session off its project.
    Project(Option<String>),
    /// The working directory. The workspace roots stay what the session was opened with.
    Directory(PathBuf),
}

impl SettingChange {
    /// Whether the change is of a label, a title or a pin: the row's alone, read by nothing a
    /// session runs, and so changed on a session another process holds, mid-turn there too, and
    /// on a sub-agent's, whose other settings are its parent's terms.
    pub(crate) fn is_label(&self) -> bool {
        matches!(self, Self::Title(_) | Self::Pinned(_))
    }
}

/// A name the installation and the rows moved, which a session holding the old one takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Renaming {
    Profile { from: String, to: String },
    Project { from: String, to: String },
}

/// A tool a session's turns may call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolEntry {
    pub name: String,
    pub description: String,
    /// The level a call needs.
    pub permission: Permission,
    /// Whether the model is offered it only once it loads it.
    pub deferred: bool,
}
