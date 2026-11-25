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
};

use meka_base::{
    conversation::{InboxClass, PromptRetention},
    error::{MekaError, Result},
    image::ImageSource,
    inbox::InboxItem,
    permission::Permission,
    task::BackgroundTask,
    turn::CancelReason,
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::{
    event::{Answer as PromptAnswer, ObserverId, PromptId, SessionRecord, SessionState},
    observer::{Observer, Subscription},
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
    /// The observer `by` answers the prompt `prompt` with `given`.
    Answer {
        by: ObserverId,
        prompt: PromptId,
        given: PromptAnswer,
        answer: Answer<()>,
    },
    Status {
        answer: Answer<SessionStatus>,
    },
    Attach {
        observer: Observer,
        answer: Answer<Subscription>,
    },
    Set {
        change: SettingChange,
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
    /// Work may wait for the session: open a turn for it if it may.
    Wake,
    /// Let the session go, stopping its turn for `reason`, and with `undelivered` what becomes of
    /// the outcomes not delivered yet.
    Release {
        reason: CancelReason,
        undelivered: Undelivered,
        answer: Answer<Released>,
    },
    /// Abort the running turn's task, as a task that is dropped or panics ends.
    #[cfg(test)]
    AbortTurn,
}

/// A session's mailbox, which exists before the session is open. Clones send to the same session;
/// dropping every one of them does not end it.
#[derive(Clone)]
pub(crate) struct SessionHandle {
    mailbox: mpsc::UnboundedSender<Command>,
    /// The session's id once its row is written, which only the session's task sets.
    id: Arc<OnceLock<Uuid>>,
}

impl SessionHandle {
    pub(super) fn new(mailbox: mpsc::UnboundedSender<Command>, id: Arc<OnceLock<Uuid>>) -> Self {
        Self { mailbox, id }
    }

    /// The session's id, or none until its row is written.
    pub(crate) fn id(&self) -> Option<Uuid> {
        self.id.get().copied()
    }

    /// Tell the handle the id of the session's row, the moment it is written, so the session is
    /// reached by it from then on.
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
    #[cfg(test)]
    pub(crate) fn is_same_session_as(&self, other: &Self) -> bool {
        self.mailbox.same_channel(&other.mailbox)
    }

    /// Start a turn: answered with its id once the session's admission and the engine's have both
    /// passed. A refused start is told to its caller alone.
    pub(crate) fn start(&self, turn: NewTurn) -> Pending<TurnAdmitted> {
        self.send(|answer| Command::Start { turn, answer })
    }

    /// Stop the running turn for `reason`, or only if it is `turn` when one is named.
    pub(crate) fn stop(&self, turn: Option<Uuid>, reason: CancelReason) -> Pending<Stopped> {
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
    pub(crate) fn answer(
        &self,
        by: ObserverId,
        prompt: PromptId,
        answer: PromptAnswer,
    ) -> Pending<()> {
        self.send(|reply| Command::Answer {
            by,
            prompt,
            given: answer,
            answer: reply,
        })
    }

    pub(crate) fn status(&self) -> Pending<SessionStatus> {
        self.send(|answer| Command::Status { answer })
    }

    /// Watch the session: the subscription's first event is the session as it is now.
    pub(crate) fn attach(&self, observer: Observer) -> Pending<Subscription> {
        self.send(|answer| Command::Attach { observer, answer })
    }

    /// Change a setting, answered with the session's record after it. The level, the approvals
    /// switch, the title and the pin change any time; the profile, the project and the directory
    /// only while no turn runs ([`MekaError::TurnInFlight`]). A change is written to the row
    /// before anything a turn reads moves, so a write the store refuses is a refused change.
    pub(crate) fn set(&self, change: SettingChange) -> Pending<SessionRecord> {
        self.send(|answer| Command::Set { change, answer })
    }

    /// The tools the session's turns may call.
    pub(crate) fn tools(&self) -> Pending<Vec<ToolEntry>> {
        self.send(|answer| Command::Tools { answer })
    }

    /// Leave an item for the session: answered with it as the store has it, and whether its key
    /// was used before. One that arrives while no turn runs opens a turn when the session may
    /// open one; one that arrives mid-turn is the turn's to read at its next pause.
    pub(crate) fn enqueue(&self, item: NewInboxItem) -> Pending<Enqueued> {
        self.send(|answer| Command::Enqueue { item, answer })
    }

    /// Take back an item of this session's that is still waiting, answered with it as it is
    /// after.
    pub(crate) fn withdraw(&self, item: Uuid) -> Pending<InboxItem> {
        self.send(|answer| Command::Withdraw { item, answer })
    }

    /// Say that work may wait for the session, which opens a turn for it if the session is idle
    /// and may: what the watcher sends.
    pub(crate) fn wake(&self) {
        if self.mailbox.send(Command::Wake).is_err() {
            tracing::debug!("a wake reached a session that is gone");
        }
    }

    /// Stop the turn, see it settled, and let the session go: every subscription ends with
    /// `Closed`. The outcomes not delivered yet are handed back, marked delivered, only when
    /// `undelivered` asks; otherwise they stay for the session's next turn, wherever it runs.
    /// Never refused: a release that reaches a session already gone answers that nothing was
    /// stopped, and once the session has closed every other command is answered
    /// [`MekaError::SessionClosed`].
    pub(crate) fn release(&self, undelivered: Undelivered) -> Pending<Released> {
        self.send(|answer| Command::Release {
            reason: CancelReason::Client,
            undelivered,
            answer,
        })
        .when_gone(|| Released {
            stopped: None,
            outcomes: Vec::new(),
        })
    }

    /// Abort the running turn's task from outside, as a task that is dropped or panics ends.
    #[cfg(test)]
    pub(crate) fn abort_turn_for_test(&self) {
        if self.mailbox.send(Command::AbortTurn).is_err() {
            tracing::debug!("an abort reached a session that is gone");
        }
    }

    /// Put the command `make` builds in the mailbox now, and answer with where its answer comes.
    /// A session that is gone drops the command, and with it the answer's sender.
    fn send<T>(&self, make: impl FnOnce(Answer<T>) -> Command) -> Pending<T> {
        let (answer, answered) = oneshot::channel();
        if self.mailbox.send(make(answer)).is_err() {
            tracing::debug!("a command reached a session that is gone");
        }
        Pending {
            answered,
            gone: None,
        }
    }
}

/// The answer to a command already sent: awaiting it, or not, changes nothing about when the
/// command is served. A session that is gone answers [`MekaError::SessionClosed`], unless the
/// command has an answer of its own for that.
pub(crate) struct Pending<T> {
    answered: oneshot::Receiver<Result<T>>,
    /// What the command answers when the session is gone.
    gone: Option<fn() -> T>,
}

/// An answer that is not a session's: where it is sent, and the [`Pending`] it arrives at.
pub(super) fn answer_later<T>() -> (Answer<T>, Pending<T>) {
    let (answer, answered) = oneshot::channel();
    (answer, Pending {
        answered,
        gone: None,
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
        let gone = self.gone;
        Pin::new(&mut self.answered).poll(context).map(|answered| {
            answered
                .unwrap_or_else(|_| gone.map_or(Err(MekaError::SessionClosed), |gone| Ok(gone())))
        })
    }
}

// What a command carries and answers.

/// A turn to start, built and checked before it is sent.
pub(crate) struct NewTurn {
    pub(crate) input: TurnInput,
    pub(crate) origin: TurnOrigin,
    /// Keep the prompt, or take it back if the turn produces nothing.
    pub(crate) if_unanswered: PromptRetention,
    /// Stopped as abandoned once the session has had no observer at all for the grace; a turn
    /// that is not held is detached and goes on.
    pub(crate) held: bool,
}

/// What a turn opens on, as a host sends it. An empty prompt is refused as it is built, before any
/// session is asked.
pub(crate) struct TurnInput(meka_agent::TurnInput);

impl TurnInput {
    /// Words, with the images attached to them; [`MekaError::EmptyPrompt`] for blank words with no
    /// image.
    pub(crate) fn words(words: String, images: Vec<ImageSource>) -> Result<Self> {
        meka_agent::TurnInput::from_parts(words, images).map(Self)
    }

    /// The engine's input, for the turn's task.
    pub(super) fn into_engine(self) -> meka_agent::TurnInput {
        self.0
    }
}

/// Who opens a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnOrigin {
    /// A person, or a client acting for one, whichever host it arrived through.
    Person,
}

/// A start that was admitted: the turn's id, which every event of the turn carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TurnAdmitted {
    pub(crate) turn_id: Uuid,
}

/// Whether a turn was running when a stop arrived, and which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stopped {
    pub(crate) turn: Option<Uuid>,
}

/// What becomes, at a release, of the session's outcomes not delivered yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Undelivered {
    /// They stay undelivered, for the session's next turn: a session let go for idleness or at a
    /// shutdown has nobody to show them to.
    Stay,
    /// They are handed back, marked delivered: a run that ends with its session shows them itself.
    HandBack,
}

/// What a release stopped, and the outcomes it handed back.
#[derive(Debug, Clone)]
pub(crate) struct Released {
    /// The turn that was running, which was stopped and seen to its end first.
    pub(crate) stopped: Option<Uuid>,
    /// The outcomes not delivered yet, marked delivered, when the release asked for them.
    pub(crate) outcomes: Vec<BackgroundTask>,
}

/// An item to leave for a session, as a host sends it: the store refuses a blank one.
#[derive(Debug, Clone)]
pub(crate) struct NewInboxItem {
    pub(crate) class: InboxClass,
    /// Who sent it, as the model is shown.
    pub(crate) source: Option<String>,
    pub(crate) body: String,
    /// The token that sent it and its idempotency key: a key already used on the session by the
    /// same token answers the earlier item.
    pub(crate) key: Option<(String, String)>,
}

/// An item left for a session.
#[derive(Debug, Clone)]
pub(crate) struct Enqueued {
    /// The item as the store has it.
    pub(crate) item: InboxItem,
    /// The key was used before on this session, so the item is the earlier one.
    pub(crate) replayed: bool,
}

/// The session as it is now.
#[derive(Debug, Clone)]
pub(crate) struct SessionStatus {
    /// Its settings, and its row as the store has it now.
    pub(crate) record: SessionRecord,
    pub(crate) state: SessionState,
    /// How many prompts are open, waiting on an answer.
    pub(crate) prompts_open: usize,
}

/// A change of one of a session's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SettingChange {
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

/// A tool a session's turns may call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolEntry {
    pub(crate) name: String,
    pub(crate) description: String,
    /// The level a call needs.
    pub(crate) permission: Permission,
    /// Whether the model is offered it only once it loads it.
    pub(crate) deferred: bool,
}
