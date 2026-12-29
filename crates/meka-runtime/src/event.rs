//! What a session tells its observers: one vocabulary of events, live and stored, and the
//! publisher a session's task owns, which numbers each event, keeps the newest for an observer
//! that comes back, and hands each to every observer attached without ever waiting for one.

use std::{
    collections::VecDeque,
    fmt::Write as _,
    ops::RangeInclusive,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use chrono::{DateTime, Utc};
use meka_base::{
    checklist::ChecklistItem,
    clock::Clock,
    conversation::{
        CompactionRecord, CompactionTrigger, ContentBlock, FailedCompaction, Message, ReplyRecord,
        ResultDisplay, ToolResultContent,
    },
    error::MekaError,
    inbox::{InboxItem, InboxState},
    permission::Permission,
    ports::{ElicitationKind, ElicitationResponse, NoticeLevel, PromptedCall, ToolOutputMetadata},
    task::BackgroundTask,
    turn::{TurnEnding, TurnSource, TurnUsage},
};
/// The line a command's output ends with when it exited with a code other than 0, which a
/// screen stating the code beside the call leaves out of the output.
pub use meka_tools::shell::exit_line;
/// What drawing a call reads of the tool it names: the argument that sums the call up, the one
/// a built-in takes as code and its language, whether a built-in is shown by a path, the
/// arguments a change is drawn from, and the MCP server a namespaced name belongs to.
pub use meka_tools::{
    builtin_change_params, builtin_code_param, builtin_path_param, resolve_primary_param,
    server_of_tool,
};
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

/// Where in the conversation: a message row's id, assigned by the store when the row is written.
/// History is paged by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RowPosition(pub i64);

/// Where in a session's live stream: assigned by the session's [`Publisher`] to each event it
/// publishes, increasing, and never issued twice, across a release of the session or a restart of
/// the process (see [`HighWaterMark`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId(pub u64);

/// Where a reader begins: which of the events published before it attached it is handed first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReadFrom {
    /// What is published from now on, and nothing before.
    #[default]
    Now,
    /// What followed this event, when the ring still holds all of it; otherwise a `Gap`, then
    /// everything the ring holds.
    After(EventId),
    /// Everything the ring holds, and no `Gap`.
    Held,
}

/// One observer attached to a session, as its publisher numbers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObserverId(u64);

impl ObserverId {
    /// Observer `number`, for a test that keeps observers of its own beside no publisher.
    #[cfg(test)]
    pub(crate) fn for_test(number: u64) -> Self {
        Self(number)
    }
}

/// Everything a session tells its observers.
#[derive(Debug, Clone)]
pub enum Event {
    /// Said to one observer as it attaches, ahead of everything else it is handed.
    Attached(Box<Snapshot>),
    Turn(TurnEvent),
    Part(PartEvent),
    Recorded(Recorded),
    Compaction(CompactionEvent),
    Inbox(InboxChange),
    Task(BackgroundTask),
    Child(ChildEvent),
    /// The session's record as it is now: the first announces the session, another follows each
    /// change of a setting, and one when its title first exists.
    Session(Box<SessionRecord>),
    Checklist(Vec<ChecklistItem>),
    /// How much of the context window the conversation fills.
    Context {
        used: u64,
        window: Option<u64>,
    },
    Prompt(PromptEvent),
    Notice(Notice),
    /// What earlier rows mean changed, or rows were left unsaid: history read before this
    /// position is to be read again.
    HistoryChanged {
        position: RowPosition,
        because: HistoryChange,
    },
    /// Said to one observer: events it was owed are lost to it, this many when that can be
    /// counted. It reads its snapshot and history again.
    Gap {
        missed: Option<u64>,
        /// Whether it fell behind, its own queue full, so the ring may still hold what it lost;
        /// otherwise the ring no longer held what followed the position it attached after.
        behind: bool,
    },
    /// Said to one observer, last: the session is no longer served here.
    Closed,
}

impl Event {
    /// Whether the event is part of the session's stream, numbered and kept for an observer that
    /// comes back. Three are said to one observer alone, and a running command's output is
    /// progress, not history: it is handed to whoever reads now and kept nowhere, so a chatty
    /// command cannot push out of the ring what a returning observer needs.
    fn is_numbered(&self) -> bool {
        !matches!(
            self,
            Self::Attached(_)
                | Self::Gap { .. }
                | Self::Closed
                | Self::Part(PartEvent::Delta {
                    delta: PartDelta::Output(_),
                    ..
                })
        )
    }
}

/// What happened to a session's history that [`Event::HistoryChanged`] tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryChange {
    /// A rewind took rows back: the rows it names are no longer history.
    Rewound,
    /// A compaction summarized the rows before it.
    Compacted,
    /// The retention sweep deleted turns that had ended, and the rows only they named.
    Swept,
    /// Rows a turn wrote could not be read back, so they were never published: history holds
    /// them.
    Unread,
    /// A row published as one thing settled as another once the row after it was written, as an
    /// empty repair does when the row after it joins what it took back.
    Resettled,
}

/// What a publisher numbers and hands out: a session's events, or the process's. Each vocabulary
/// says which of its events are numbered, and what a reader is told of a gap and at its end.
pub trait Vocabulary: std::fmt::Debug + Clone + Sized + Send + Sync + 'static {
    /// Whether the event is numbered and kept for a reader that comes back.
    fn is_numbered(&self) -> bool;

    /// What a reader is told when events it was owed are lost to it, this many when counted:
    /// `behind` when it fell behind, rather than attached after what the ring no longer holds.
    fn gap(missed: Option<u64>, behind: bool) -> Self;

    /// What a reader is told last, once its subscription ends: none, and it ends with nothing
    /// said.
    fn closed() -> Option<Self>;
}

impl Vocabulary for Event {
    fn is_numbered(&self) -> bool {
        Event::is_numbered(self)
    }

    fn gap(missed: Option<u64>, behind: bool) -> Self {
        Event::Gap { missed, behind }
    }

    fn closed() -> Option<Self> {
        Some(Event::Closed)
    }
}

/// An event as an observer is handed it. Shared, never copied: every observer and the replay ring
/// hold the same value.
#[derive(Debug, Clone)]
pub struct Published<E = Event> {
    /// `None` for an event that is not part of the session's stream ([`Event::is_numbered`]).
    pub id: Option<EventId>,
    /// The turn in flight on the session the event is of, as it was published: a turn's own
    /// `Started` and `Ended` carry it, so everything from its start through its end names it. None
    /// between turns, and none on what a publisher says of itself: what is said to one reader, and
    /// what the process stream carries that no session shared.
    pub turn: Option<Uuid>,
    pub event: Arc<E>,
}

impl<E> Published<E> {
    /// An event said to one observer, which no other is handed and no id names.
    pub fn to_one(event: E) -> Self {
        Self {
            id: None,
            turn: None,
            event: Arc::new(event),
        }
    }
}

/// What publishing one event did, as its publisher's owner is told.
#[derive(Debug)]
pub struct Publication {
    /// `None` for an event that is not part of the session's stream ([`Event::is_numbered`]).
    pub id: Option<EventId>,
    /// The readers whose queue was full, so that they lost events and are told their gap.
    pub(crate) behind: Vec<ObserverId>,
}

// Turns.

/// A turn's start and its end.
#[derive(Debug, Clone)]
pub enum TurnEvent {
    Started(TurnOpening),
    Ended(TurnClosing),
}

/// A turn as it starts, once its row is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOpening {
    pub turn_id: Uuid,
    pub source: TurnSource,
    pub started_at: DateTime<Utc>,
    pub permission: Permission,
    pub opened_on: OpenedOn,
}

/// What a turn was opened on, beside the source its row records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenedOn {
    /// Nothing that waited for it by an id: a person's prompt, an outcome, a compaction.
    Nothing,
    /// These inbox items.
    Inbox { items: Vec<Uuid> },
    /// These inbox items, every one a fire of these schedules.
    Schedules {
        items: Vec<Uuid>,
        schedules: Vec<String>,
    },
    /// A sub-agent's turn: its parent, and the parent's tool call that opened it.
    Parent { parent: Uuid, call: Option<String> },
}

/// A turn as it ends: after its task has been joined, its record closed and the session is idle.
#[derive(Debug, Clone)]
pub struct TurnClosing {
    pub turn_id: Uuid,
    pub ended_at: DateTime<Utc>,
    pub ending: TurnEnding,
    /// What the session's tree spent across the turn, by the counters it shares: the turn's own,
    /// its sub-agents', and what ran beside it in the same tree meanwhile (a background run's,
    /// a detached sub-agent's); `ending` has the turn's own.
    pub tree_usage: TurnUsage,
    /// Live only: what the provider said, for a person to read, about the stop that left the
    /// turn's last reply unfinished; the reply's record keeps it.
    pub explanation: Option<String>,
    pub prompt_withdrawn: bool,
    /// Who opened it, as its `Started` said.
    pub source: TurnSource,
    /// The conversation's position once the turn was settled.
    pub position: RowPosition,
    /// Live only: the error itself, with the provider's own text, which the record keeps none of
    /// on purpose.
    pub failure: Option<Arc<MekaError>>,
}

// Parts.

/// A content block of a message, as it is written.
#[derive(Debug, Clone)]
pub enum PartEvent {
    Started {
        part: PartRef,
        kind: PartKind,
    },
    Delta {
        part: PartRef,
        delta: PartDelta,
    },
    Completed {
        part: PartRef,
        block: Box<ContentBlock>,
        live: Option<LiveExtras>,
    },
    /// A call nothing will run; a reply that was cut.
    Dropped {
        part: PartRef,
    },
}

/// Which block of which message a part is: its index is the block's in the stored message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PartRef {
    pub turn_id: Option<Uuid>,
    pub message: MessageRef,
    pub index: usize,
}

/// A message while it is being written: what joins its parts to each other and to its row.
/// Opaque and live only: assigned when the message's first part is published, it means nothing
/// once the session is released, and the store keeps no such thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MessageRef(pub u64);

/// What a part that has started holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartKind {
    Text,
    Reasoning,
    ToolUse { call: String, name: String },
    ToolResult { call: String },
}

/// What arrived of a part that has started.
#[derive(Debug, Clone, PartialEq)]
pub enum PartDelta {
    Text(String),
    Reasoning(String),
    /// The server's estimate of the tokens the reasoning has spent so far, or `None` for reasoning
    /// that has begun with no count stated; each replaces the one before.
    ReasoningEstimate(Option<u64>),
    /// A running command's output: not numbered and not kept ([`Event::is_numbered`]).
    Output(String),
    Progress {
        server: String,
        tool: String,
        progress: f64,
        total: Option<f64>,
        message: Option<String>,
    },
    /// A sub-agent at work under this call.
    Activity(String),
}

/// What a live completion knows that the store does not keep.
#[derive(Debug, Clone)]
pub enum LiveExtras {
    /// A change's old and new text, a command's exit and signal.
    ToolResult(ToolOutputMetadata),
    ToolUse {
        display_summary: Option<String>,
    },
}

// Recorded rows.

/// A row of the conversation once it is durable: the same value live and read back from the
/// store, but for `preview`.
#[derive(Debug, Clone, PartialEq)]
pub struct Recorded {
    pub position: RowPosition,
    /// The turn that said it: the one that wrote the row, or for a copy a compaction kept that
    /// stands alone, the one that said what it copies.
    pub turn_id: Option<Uuid>,
    /// The turn that wrote the row, whatever it says: `turn_id` but for a copy standing alone,
    /// which the turn that compacted wrote; none for a row that records no turn, as one written
    /// between turns.
    pub written_in: Option<Uuid>,
    pub at: DateTime<Utc>,
    pub row: Row,
    /// Live only: what was published ahead of this row and stood for it until now. A row read
    /// back from the store has none.
    pub preview: Option<Preview>,
}

/// What a live row was published ahead of itself as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Preview {
    /// The parts sent under this ref are this row's blocks.
    Message(MessageRef),
    /// The id of the [`CompactionEvent`]s that led to this row.
    Compaction(String),
}

/// What a recorded row is, holding nothing but what the store holds.
#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    /// The whole message, its `provider_fields` included, and the reply's record.
    Message {
        body: Arc<Message>,
        reply: Option<ReplyRecord>,
    },
    /// A compaction, and which it was, counting from 1.
    Compaction {
        record: CompactionRecord,
        generation: u64,
    },
    /// A compaction that failed, or was stopped when `interrupted`.
    CompactionFailed {
        failure: FailedCompaction,
        interrupted: bool,
    },
    /// A rewind: the runs of positions it took out of the history, and how many turns they held.
    Rewind {
        rows: Vec<RangeInclusive<RowPosition>>,
        turns: usize,
    },
    /// A prompt a turn took back to join a message to it, at the runs of positions it held; the
    /// message it joined follows.
    Join {
        rows: Vec<RangeInclusive<RowPosition>>,
    },
}

// A compaction in progress.

/// A compaction between its start and its row, under the id its row's preview names.
#[derive(Debug, Clone)]
pub enum CompactionEvent {
    Started {
        id: String,
        trigger: CompactionTrigger,
    },
    /// One checkpoint call, whole, as it finishes.
    Call { call: Box<CheckpointCall> },
    /// It ended without replacing the window, and the store refused the row that would say so:
    /// told in that row's place, with what the row would record. A compaction whose row is
    /// written is ended by its row alone.
    Failed {
        id: String,
        trigger: CompactionTrigger,
        /// What it failed on; for one that was stopped, the stop.
        error: meka_base::error::RecordedFailure,
        /// Whether it was stopped.
        interrupted: bool,
    },
}

/// A call a compaction's checkpoint made, as it finished.
#[derive(Debug, Clone)]
pub struct CheckpointCall {
    /// The id it is shown under: the compaction's and its place among the checkpoint's calls.
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
    pub content: Vec<ToolResultContent>,
    pub is_error: bool,
    pub display: Option<ResultDisplay>,
}

// Records that change state.

/// An inbox item as it is now, the state it left, which waiting fire a new one replaced, and why
/// it was withdrawn when this change withdrew it.
#[derive(Debug, Clone)]
pub struct InboxChange {
    pub item: InboxItem,
    pub was: Option<InboxState>,
    pub replaces: Option<Uuid>,
    /// Why the item was withdrawn: on every change that made it withdrawn, and on no other.
    pub withdrawal: Option<Withdrawal>,
    /// Live only: the error of the failed turn or the refused opening that put the item off or
    /// gave up on it, which the item's row keeps none of.
    pub failure: Option<Arc<MekaError>>,
}

/// Why an inbox item was withdrawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Withdrawal {
    /// Somebody asked: the item was withdrawn, or the schedule whose fire it was was canceled.
    Asked,
    /// The turn opened on it was stopped.
    TurnStopped,
    /// Waiting would not help: the turn opened on it failed in a way waiting cannot change, or its
    /// next attempt would land past the retry ceiling.
    GivenUp,
}

impl From<meka_store::inbox::ChangedItem> for InboxChange {
    /// What a write changed, as the write answered it. A write that withdrew the item was asked
    /// for: what the session withdraws for a turn of its own, it tells with [`Self::withdrawn`].
    fn from(changed: meka_store::inbox::ChangedItem) -> Self {
        let withdrawn = changed.item.state() == InboxState::Withdrawn
            && changed.was != Some(InboxState::Withdrawn);
        Self {
            item: changed.item,
            was: changed.was,
            replaces: None,
            withdrawal: withdrawn.then_some(Withdrawal::Asked),
            failure: None,
        }
    }
}

impl InboxChange {
    /// A new item, in the place of the waiting fire `replaces` when it replaced one.
    pub fn arrived(item: InboxItem, replaces: Option<Uuid>) -> Self {
        Self {
            item,
            was: None,
            replaces,
            withdrawal: None,
            failure: None,
        }
    }

    /// `item` told as arrived, when it stands for a fire this process queued and nobody has told:
    /// the caller is the one that tells it, since the call takes the fire's note. None for any
    /// other item, and for a fire taken back or read by a provider meanwhile, whose note the call
    /// drops: a fire is told as arriving while it waits or a turn holds it unread, and what became
    /// of it after that is told of its item.
    pub(crate) fn untold_fire(
        memory: &meka_base::schedule::SchedulerMemory,
        item: &InboxItem,
    ) -> Option<Self> {
        let untold = memory.take_untold_fire(item.id)?;
        matches!(item.state(), InboxState::Pending | InboxState::Appended)
            .then(|| Self::arrived(item.clone(), untold.replaces))
    }

    /// A waiting item that was withdrawn, as the withdrawal left it, for `withdrawal`.
    pub fn withdrawn(item: InboxItem, withdrawal: Withdrawal) -> Self {
        Self {
            item,
            was: Some(InboxState::Pending),
            replaces: None,
            withdrawal: Some(withdrawal),
            failure: None,
        }
    }

    /// What is told of a row that a write which is not the session's own changed: the change, when
    /// the write changed the item's state, and nothing otherwise. The store answers every row a
    /// write changed, whatever changed in it.
    pub(crate) fn when_its_state_changed(changed: meka_store::inbox::ChangedItem) -> Option<Self> {
        (changed.was != Some(changed.item.state())).then(|| changed.into())
    }

    /// This change, which `failure` caused.
    pub fn failed(self, failure: &MekaError) -> Self {
        Self {
            failure: Some(Arc::new(failure.clone())),
            ..self
        }
    }

    /// Whether the session put the item off: the one write told that leaves an item's state as it
    /// was, waiting before and after.
    pub fn is_put_off(&self) -> bool {
        self.was == Some(InboxState::Pending) && self.item.state() == InboxState::Pending
    }
}

/// A child session starting and ending its work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEvent {
    Started {
        child: Uuid,
        call: String,
        background: bool,
    },
    Ended {
        child: Uuid,
    },
}

/// A session as a host draws it: its settings as the session holds them, its row once the row is
/// written, and what its profile serves. Always there, so a session whose row the first turn
/// writes is drawn and changed before it has one.
#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub settings: SessionSettings,
    /// The row as the store had it when the record was handed over; none until it is written, and
    /// none after a change that was written when the row could not be read after it, which the
    /// session tells again with its row once the row reads.
    pub row: Option<meka_store::SessionSummary>,
    pub profile: ProfileFit,
}

/// Whether a session's profile reads images as the installation configures it now, so a host can
/// refuse a picture as it is attached and not only when the turn starts. Told from the
/// configuration alone: no credential is loaded to say it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileFit {
    /// Whether it reads images: none for a profile that cannot serve, whose turn is refused for
    /// why it cannot, which no vision setting mends.
    pub reads_images: Option<bool>,
}

impl SessionRecord {
    /// The session's id: its row's, once there is one.
    pub fn id(&self) -> Option<Uuid> {
        self.row.as_ref().map(|row| row.id)
    }

    /// Refuse `images` attached to a prompt on the session when its profile reads none: every
    /// host's one door ahead of the engine's own, each wording the refusal its way. A profile that
    /// cannot serve refuses nothing here: the turn's admission refuses it for why it cannot.
    pub fn refuse_images(&self, images: usize) -> Result<(), MekaError> {
        if images > 0 && self.profile.reads_images == Some(false) {
            return Err(MekaError::ProfileReadsNoImages {
                profile: self.settings.profile.clone(),
            });
        }
        Ok(())
    }
}

/// What a session runs as, and what a person changes of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSettings {
    pub level: Permission,
    /// Whether a call above the level is put to a person rather than refused.
    pub approvals: bool,
    pub profile: String,
    pub project: Option<String>,
    /// The working directory.
    pub directory: PathBuf,
    /// The workspace roots beyond the directory asked of the session as it was opened, without
    /// those a run adds beside them. A sub-agent's are all its spawn handed it, which with its
    /// parent's scope is all its parent reaches, a run's among them.
    pub roots: Vec<PathBuf>,
    /// The title a person set; none for a session its row labels by its first words.
    pub title: Option<String>,
    pub pinned: bool,
}

// Prompts: the data alone.

/// A prompt opening, and closing.
#[derive(Debug, Clone)]
pub enum PromptEvent {
    Opened(Prompt),
    Closed {
        id: PromptId,
        outcome: PromptOutcome,
        /// What it asked, so that a reader that was never handed its opening words its close.
        asked: Asked,
    },
}

/// What a prompt asks, as its close says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    Approval,
    Elicitation,
}

impl Asked {
    pub(crate) fn of(kind: &PromptKind) -> Self {
        match kind {
            PromptKind::Approval { .. } => Self::Approval,
            PromptKind::Elicitation { .. } => Self::Elicitation,
        }
    }
}

/// Names one prompt of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PromptId(pub Uuid);

/// A question the session's work asks an observer.
#[derive(Debug, Clone)]
pub struct Prompt {
    pub id: PromptId,
    /// The session or sub-agent whose work asks.
    pub asked_by: Uuid,
    /// `None` for a background run's.
    pub turn_id: Option<Uuid>,
    pub opened_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub kind: PromptKind,
}

/// What a prompt asks.
#[derive(Debug, Clone)]
pub enum PromptKind {
    Approval {
        tool_name: String,
        input: serde_json::Value,
        primary_param: Option<String>,
        call: Option<PromptedCall>,
    },
    Elicitation {
        server: String,
        message: String,
        kind: ElicitationKind,
    },
}

/// What an observer answers a prompt with.
#[derive(Debug, Clone)]
pub enum Answer {
    Approval(ApprovalAnswer),
    Elicitation(ElicitationResponse),
}

/// What an observer answers an approval prompt with. One "for the session" is kept by the session
/// while it is resident and answers that tool's next prompts without asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAnswer {
    Allow,
    AllowForTheSession,
    Deny,
    DenyForTheSession,
}

/// How a prompt that was opened closed.
#[derive(Debug, Clone)]
pub enum PromptOutcome {
    Answered(Answer),
    Expired,
    /// Nobody who could answer stayed attached, or the work that asked was stopped.
    Canceled,
}

// Notices.

/// Something said about the session that is no row of it. `text` is for an observer that has no
/// better wording of its own for `kind`.
#[derive(Debug, Clone)]
pub struct Notice {
    pub level: NoticeLevel,
    pub text: String,
    pub kind: NoticeKind,
}

/// What a notice is, with what an observer needs to word it.
#[derive(Debug, Clone)]
pub enum NoticeKind {
    /// Meka or a provider saying something to the user.
    Advisory,
    /// A note on the transcript about the turn itself.
    StageDirection,
    /// Images were taken out of a request.
    Redaction,
    /// A prompt nobody could answer was not asked: the call was denied, or the elicitation
    /// declined.
    NobodyToAsk {
        unasked: Unasked,
        because: Unanswerable,
    },
}

/// What a prompt nobody could answer would have asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unasked {
    /// An approval of a call to `tool`.
    Approval { tool: String },
    /// An MCP server's form.
    Form { server: String },
    /// An MCP server's link to visit.
    Url { server: String },
}

/// Why nobody could answer a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unanswerable {
    /// Nobody attached answers prompts of its kind.
    NobodyAttached,
    /// The session was created to take none of its kind: its client shows no approvals, or no
    /// elicitations.
    SessionTakesNone,
}

// The snapshot.

/// What an observer is handed as it attaches: the session as it is now.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// Its settings, and its row as the store had it as the observer attached.
    pub session: SessionRecord,
    pub turn: Option<TurnInFlight>,
    /// The latest ending, however long ago, under the id its `Turn(Ended)` was published with; for
    /// a turn that ended before the session was last opened, as its row records it, under the id
    /// before the first that opening issued.
    pub last_turn: Option<Numbered<TurnClosing>>,
    pub prompts: Vec<Prompt>,
    pub checklist: Vec<ChecklistItem>,
    pub children_at_work: Vec<Uuid>,
    /// The last row published: history is read up to it, and every row above it arrives as an
    /// event. Not the log's end, which a turn's end names: a row written and not yet published is
    /// above this one.
    pub position: RowPosition,
    /// Live events continue after it ([`Publisher::last_issued`]).
    pub event: EventId,
}

/// What a snapshot holds of an event the session published, with the id it was published under,
/// so a host can tell whether a reader that resumes after an id has it already.
#[derive(Debug, Clone)]
pub struct Numbered<T> {
    pub id: EventId,
    pub event: T,
}

/// Whether a session is busy, and with what. The least the snapshot needs; the session's task
/// decides its moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Opening,
    Idle,
    Busy(Work),
    Closing,
}

/// What a busy session is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    Turn { turn_id: Uuid, source: TurnSource },
    Compaction,
    Edit,
}

/// The turn in flight as an observer attaching meanwhile is told it. The least the snapshot
/// needs.
#[derive(Debug, Clone)]
pub struct TurnInFlight {
    pub opening: TurnOpening,
    /// Its opening message, once its row is written, under the id its `Recorded` was published
    /// with.
    pub message: Option<Numbered<Recorded>>,
    /// The parts of the reply so far, as they were published.
    pub reply: Vec<PartEvent>,
}

// The publisher.

/// How many events an observer may leave unread beyond what it was replayed on attaching before
/// it is behind, as HTTP's feed holds ahead of a slow reader. A count and no size: whether a
/// reader is behind is decided as the session publishes, before the reader has had a turn to
/// read, and a count leaves it room where a size does not. One large event, a file edit's, would
/// be held alone and let go for the next one published in the same pass, so a reader that did
/// nothing to fall behind would be told of a gap, and the held turn it alone watches stopped.
const OBSERVER_BUFFER_EVENTS: usize = 256;

/// The most the replay ring holds, in the size of its events, whatever its count allows: a ring
/// lives as long as its session is resident, and one file edit's event carries the file before
/// and after, so a count alone would hold hundreds of megabytes for a day.
const REPLAY_RING_BYTES: usize = 16 * meka_base::text::MIB;

/// The highest event id issued in this process, which every session's publisher starts above.
/// The runtime holds one and hands a clone to each publisher it builds, so a session released and
/// opened again within one tick of the clock still numbers on from where it was.
#[derive(Debug, Clone, Default)]
pub struct HighWaterMark(Arc<AtomicU64>);

/// One publisher's sequence of ids: where it began and the id it issues next.
///
/// It starts at the clock's microseconds since the epoch, or past the highest id issued in this
/// process when that is later. Started at zero, an observer resuming from an id of an earlier
/// incarnation of the session, before a release or a restart, would be handed only what the new
/// one issued after it, with nothing to say it missed the rest. The microseconds stay inside a
/// JSON number's exact range.
#[derive(Debug)]
struct EventIds {
    origin: u64,
    next: u64,
    mark: HighWaterMark,
}

impl EventIds {
    fn starting(clock: &Clock, mark: HighWaterMark) -> Self {
        let now = u64::try_from(clock.now().timestamp_micros()).unwrap_or(0);
        let origin = now.max(mark.0.load(Ordering::SeqCst).saturating_add(1));
        Self {
            origin,
            next: origin,
            mark,
        }
    }

    fn issue(&mut self) -> EventId {
        let id = self.next;
        self.next = id.saturating_add(1);
        self.mark.0.fetch_max(id, Ordering::SeqCst);
        EventId(id)
    }

    /// The last id issued, or the first id minus one when none has been.
    fn last(&self) -> EventId {
        EventId(self.next.saturating_sub(1))
    }

    /// Whether `id` is a position in this sequence: one issued here, or the one before the first,
    /// which a snapshot taken before anything was published names.
    fn is_position(&self, id: EventId) -> bool {
        id.0 >= self.origin.saturating_sub(1) && id.0 < self.next
    }
}

/// The newest numbered events, oldest first, for an observer that attaches after one of them:
/// at most `capacity`, and at most `bytes` in their size ([`size_bytes`]).
#[derive(Debug)]
struct Ring<E = Event> {
    events: VecDeque<(Published<E>, usize)>,
    capacity: usize,
    bytes: usize,
    held: usize,
}

impl<E: Vocabulary> Ring<E> {
    fn new(capacity: usize, bytes: usize) -> Self {
        Self {
            events: VecDeque::new(),
            capacity,
            bytes,
            held: 0,
        }
    }

    /// Keep `published`, letting the oldest go once the ring is full by count or by size. An
    /// event larger than the whole budget empties the ring rather than leaving a hole in the
    /// middle of what it holds: an observer resuming from before it is then told of the hole.
    fn keep(&mut self, published: Published<E>) {
        if self.capacity == 0 {
            return;
        }
        let size = size_bytes(&published.event);
        if size > self.bytes {
            self.events.clear();
            self.held = 0;
            return;
        }
        while self.events.len() >= self.capacity || self.held.saturating_add(size) > self.bytes {
            let Some((_, dropped)) = self.events.pop_front() else {
                break;
            };
            self.held -= dropped;
        }
        self.held += size;
        self.events.push_back((published, size));
    }

    /// What a reader that reads `from` there is owed: the gap to say first, if there is one, and
    /// the events to hand it. After an event, every event since when the ring still holds them
    /// all; otherwise the gap, counted when `after` is a position of `ids` as the ids between it
    /// and what the ring holds, then everything the ring holds.
    fn replay(&self, from: ReadFrom, ids: &EventIds) -> (Option<Option<u64>>, Vec<Published<E>>) {
        let after = match from {
            ReadFrom::Now => return (None, Vec::new()),
            ReadFrom::Held => return (None, self.held()),
            ReadFrom::After(after) => after,
        };
        if !ids.is_position(after) {
            return (Some(None), self.held());
        }
        let oldest = self
            .events
            .front()
            .and_then(|(published, _)| published.id)
            .unwrap_or(EventId(ids.next));
        if oldest.0 > after.0.saturating_add(1) {
            return (Some(Some(oldest.0 - after.0 - 1)), self.held());
        }
        let since = self
            .events
            .iter()
            .filter(|(published, _)| published.id.is_some_and(|id| id > after))
            .map(|(published, _)| published.clone())
            .collect();
        (None, since)
    }

    /// Every event the ring holds, oldest first.
    fn held(&self) -> Vec<Published<E>> {
        self.events
            .iter()
            .map(|(published, _)| published.clone())
            .collect()
    }
}

/// An event's size, for the ring's bound: the length of its `Debug` rendering, counted without
/// being kept. Every string and value an event carries is in it, and a variant added later is
/// counted without anyone remembering to, which a size method on each type would leave to them.
fn size_bytes(event: &impl std::fmt::Debug) -> usize {
    struct Counted(usize);
    impl std::fmt::Write for Counted {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            self.0 = self.0.saturating_add(text.len());
            Ok(())
        }
    }
    let mut counted = Counted(0);
    if write!(counted, "{event:?}").is_err() {
        tracing::debug!("an event's rendering stopped early; its size is what was counted");
    }
    counted.0
}

/// What one observer has not read yet.
#[derive(Debug)]
struct Queue<E> {
    events: VecDeque<Published<E>>,
    /// How many unread events it may hold before it is behind: [`OBSERVER_BUFFER_EVENTS`] beyond
    /// what it was replayed on attaching and has not read. None: it is never behind, and holds
    /// whatever it has not read ([`Reader::missing_nothing`]).
    allowance: Option<usize>,
    /// A gap to be said at its next read, with the count when there is one.
    gap: Option<Option<u64>>,
    /// Whether the gap holds what it dropped for falling behind, a gap of its attaching or not.
    behind: bool,
    /// The subscription's last event is owed, said once everything ahead of it has been.
    closed: bool,
    /// Whether it has been said.
    ended: bool,
}

impl<E: Vocabulary> Queue<E> {
    /// Add `published`, and answer whether the observer fell behind for it. A queue that is full
    /// drops what it holds, counts the numbered events among them into the gap it will say, and
    /// goes on from this one, the newest. Output alone is no gap: it is progress, never kept.
    fn deliver(&mut self, published: Published<E>) -> bool {
        let mut behind = false;
        if self
            .allowance
            .is_some_and(|allowance| self.events.len() >= allowance)
        {
            let dropped = self
                .events
                .drain(..)
                .filter(|dropped| dropped.id.is_some())
                .count();
            self.allowance = Some(OBSERVER_BUFFER_EVENTS);
            let dropped = u64::try_from(dropped).unwrap_or(u64::MAX);
            if dropped > 0 {
                behind = true;
                self.behind = true;
                self.gap = Some(match self.gap.take() {
                    Some(earlier) => earlier.map(|missed| missed.saturating_add(dropped)),
                    None => Some(dropped),
                });
            }
        }
        self.events.push_back(published);
        behind
    }

    /// The next event to hand over: the gap, then what is held, then the end.
    fn take(&mut self) -> Option<Published<E>> {
        if let Some(missed) = self.gap.take() {
            let behind = std::mem::take(&mut self.behind);
            return Some(Published::to_one(E::gap(missed, behind)));
        }
        if let Some(published) = self.events.pop_front() {
            if let Some(allowance) = &mut self.allowance
                && *allowance > OBSERVER_BUFFER_EVENTS
            {
                *allowance -= 1;
            }
            return Some(published);
        }
        if !std::mem::take(&mut self.closed) {
            return None;
        }
        self.ended = true;
        E::closed().map(Published::to_one)
    }
}

/// What a publisher and one reader share.
#[derive(Debug)]
struct Outlet<E> {
    queue: Mutex<Queue<E>>,
    ready: Notify,
    detached: AtomicBool,
}

impl<E: Vocabulary> Outlet<E> {
    /// Hand `published` to the reader, answering whether it fell behind for it.
    fn deliver(&self, published: Published<E>) -> bool {
        let behind = meka_base::sync::lock(&self.queue).deliver(published);
        self.ready.notify_one();
        behind
    }

    fn close(&self) {
        meka_base::sync::lock(&self.queue).closed = true;
        self.ready.notify_one();
    }

    fn is_detached(&self) -> bool {
        self.detached.load(Ordering::SeqCst)
    }
}

/// One observer's end of a session's events, as the [`Publisher`] hands it out. Dropping it
/// detaches, and the publisher's owner is told ([`Publisher::next_detached`]).
#[derive(Debug)]
pub struct Reader<E: Vocabulary = Event> {
    id: ObserverId,
    outlet: Arc<Outlet<E>>,
    detaches: mpsc::UnboundedSender<ObserverId>,
}

impl<E: Vocabulary> Reader<E> {
    pub(crate) fn id(&self) -> ObserverId {
        self.id
    }

    /// This reader, never behind from here on: what it has not read is held for it with no bound,
    /// and no gap is said to it for falling behind.
    pub(crate) fn missing_nothing(self) -> Self {
        meka_base::sync::lock(&self.outlet.queue).allowance = None;
        self
    }

    /// The next event: what this reader was owed on attaching, then live events, then `Closed`,
    /// and nothing after it.
    pub async fn next(&mut self) -> Option<Published<E>> {
        loop {
            {
                let mut queue = meka_base::sync::lock(&self.outlet.queue);
                if let Some(published) = queue.take() {
                    return Some(published);
                }
                if queue.ended {
                    return None;
                }
            }
            self.outlet.ready.notified().await;
        }
    }
}

impl<E: Vocabulary> Drop for Reader<E> {
    fn drop(&mut self) {
        self.outlet.detached.store(true, Ordering::SeqCst);
        if self.detaches.send(self.id).is_err() {
            tracing::trace!("a reader detached from a session whose publisher is gone");
        }
    }
}

/// A session's events, numbered and handed to every reader attached, which a session's task owns.
/// Nothing here waits for a reader: each has a bounded queue of its own, and one that falls
/// behind is told so and goes on from the newest event.
#[derive(Debug)]
pub struct Publisher<E: Vocabulary = Event> {
    ids: EventIds,
    ring: Ring<E>,
    readers: Vec<(ObserverId, Arc<Outlet<E>>)>,
    next_reader: u64,
    detaches: mpsc::UnboundedSender<ObserverId>,
    detached: mpsc::UnboundedReceiver<ObserverId>,
}

impl<E: Vocabulary> Publisher<E> {
    /// A publisher whose ids start from `clock` and above `mark`, keeping the newest
    /// `replay_events` events for a reader that attaches after one of them.
    pub fn new(clock: &Clock, mark: &HighWaterMark, replay_events: usize) -> Self {
        let (detaches, detached) = mpsc::unbounded_channel();
        Self {
            ids: EventIds::starting(clock, mark.clone()),
            ring: Ring::new(replay_events, REPLAY_RING_BYTES),
            readers: Vec::new(),
            next_reader: 1,
            detaches,
            detached,
        }
    }

    /// Number `event`, keep it, and hand it to every reader attached, said in `turn`, which its
    /// readers and the ring are handed with it ([`Published::turn`]), answering with its id and
    /// the readers that fell behind for it, which are told their gap and nothing else: the owner,
    /// which called this, is told here. A running command's output is handed over and neither
    /// numbered nor kept. A caller never publishes `Attached`, `Gap` or `Closed`, which are said
    /// to one reader: `Attached` by the subscription that wraps the reader, `Gap` by the reader's
    /// queue when it attached after events it is no longer handed or fell behind, and `Closed` by
    /// its queue once this publisher is dropped.
    pub fn publish_in(&mut self, event: E, turn: Option<Uuid>) -> Publication {
        let id = event.is_numbered().then(|| self.ids.issue());
        let published = Published {
            id,
            turn,
            event: Arc::new(event),
        };
        if id.is_some() {
            self.ring.keep(published.clone());
        }
        self.readers.retain(|(_, outlet)| !outlet.is_detached());
        let behind = self
            .readers
            .iter()
            .filter(|(_, outlet)| outlet.deliver(published.clone()))
            .map(|(reader, _)| *reader)
            .collect();
        Publication { id, behind }
    }

    /// The id live events continue after: the last issued, or the first minus one when none has
    /// been. What a snapshot names, and what a reader attaching after it is owed nothing before.
    pub fn last_issued(&self) -> EventId {
        self.ids.last()
    }

    /// A reader of the events published from now on, first handed what it is owed of the earlier
    /// ones as it reads `from` there: after an id, what followed it when the ring still holds all
    /// of it, and otherwise a `Gap`, counted when the id is a position of this publisher's (one it
    /// issued or the one before its first), then everything the ring holds, the snapshot it is
    /// attached with and history saying the rest; everything held, with no `Gap`; or nothing.
    pub fn attach(&mut self, from: ReadFrom) -> Reader<E> {
        let id = ObserverId(self.next_reader);
        self.next_reader = self.next_reader.saturating_add(1);
        let (gap, events) = self.ring.replay(from, &self.ids);
        let events = VecDeque::from(events);
        let outlet = Arc::new(Outlet {
            queue: Mutex::new(Queue {
                allowance: Some(OBSERVER_BUFFER_EVENTS.saturating_add(events.len())),
                events,
                gap,
                behind: false,
                closed: false,
                ended: false,
            }),
            ready: Notify::new(),
            detached: AtomicBool::new(false),
        });
        self.readers.push((id, Arc::clone(&outlet)));
        Reader {
            id,
            outlet,
            detaches: self.detaches.clone(),
        }
    }

    /// The readers attached, none that has detached among them.
    pub(crate) fn attached_readers(&self) -> impl Iterator<Item = ObserverId> + '_ {
        self.readers
            .iter()
            .filter(|(_, outlet)| !outlet.is_detached())
            .map(|(reader, _)| *reader)
    }

    /// Wait for a reader to detach, by being dropped, and say which. Safe to race against other
    /// work: a detach is kept until it is taken.
    pub(crate) async fn next_detached(&mut self) -> ObserverId {
        match self.detached.recv().await {
            Some(id) => {
                self.readers.retain(|(reader, _)| *reader != id);
                id
            }
            // The publisher holds a sender of its own, so the channel outlives every reader.
            None => std::future::pending().await,
        }
    }

    /// Let go of every detach not taken yet, for an owner that never waits for one
    /// ([`Self::next_detached`]): the channel would otherwise hold each for as long as the
    /// publisher lives.
    pub(crate) fn forget_detached(&mut self) {
        while let Ok(id) = self.detached.try_recv() {
            self.readers.retain(|(reader, _)| *reader != id);
        }
    }

    /// How many readers it holds, detached ones included, and how many detaches it has not taken.
    #[cfg(test)]
    pub(crate) fn held_for_test(&self) -> (usize, usize) {
        (self.readers.len(), self.detached.len())
    }
}

impl<E: Vocabulary> Drop for Publisher<E> {
    fn drop(&mut self) {
        for (_, outlet) in &self.readers {
            outlet.close();
        }
    }
}

#[cfg(test)]
mod tests;
