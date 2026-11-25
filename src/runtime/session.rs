//! The session's task, the one writer of a session's state and the one code that runs a turn's
//! life, for every origin: admit, enter busy, run the turn on a task of its own, take its result
//! however the task ended, settle, return to idle and give the turn's slot back, then say the turn
//! has ended (`target.md` 4.6).
//!
//! The session owns the conversation and lends it to the turn's task by moving it in; it comes back
//! in the task's result. "Busy" is that one fact. The engine speaks through the session's sink,
//! over a bounded channel that only this task reads, so this task never makes an engine call that
//! can emit or write: such a call runs on a task of its own, which the loop joins while it goes on
//! reading the channel.

use std::{
    collections::HashMap,
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use chrono::{DateTime, Utc};
use meka_agent::{Agent, TurnCancellation, TurnLedger, TurnOutcome, TurnSettlement};
use meka_base::{
    checklist::ChecklistItem,
    conversation::{Conversation, Role},
    error::{MekaError, Result},
    permission::Permission,
    turn::{CancelReason, TurnEnding, TurnSource, TurnStatus, TurnUsage},
};
use meka_store::Store;
use tokio::{
    sync::mpsc,
    task::{JoinError, JoinHandle},
};
use uuid::Uuid;

use super::{
    event::{
        ClosedBecause, Event, EventId, HighWaterMark, ObserverId, OpenedOn, PartDelta, PartEvent,
        PartRef, Preview, Publisher, Recorded, Row, RowPosition, SessionRecord, SessionState,
        Snapshot, TurnClosing, TurnEvent, TurnInFlight, TurnOpening, Work,
    },
    handle::{
        Answer, Command, NewTurn, Released, SessionHandle, SessionStatus, Stopped, TurnAdmitted,
        TurnOrigin, reply,
    },
    observer::{Observer, Subscription},
    sink::{EngineFact, Intake, Report, Taken},
};

// What the process lends a turn.

/// The turns the process may run at once, which a session asks for one before it starts a turn.
pub(crate) trait TurnSlots: Send + Sync {
    /// A slot for one turn, held until the turn has ended: [`MekaError::Leaving`] while the
    /// process is leaving, then [`MekaError::TooManyTurns`] while every slot is taken.
    fn take(&self) -> Result<TurnSlot>;
}

/// One turn's slot, given back when it is dropped.
pub(crate) struct TurnSlot(Option<Box<dyn FnOnce() + Send + Sync>>);

impl TurnSlot {
    /// A slot that `give_back` returns to whatever lent it.
    pub(crate) fn new(give_back: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(give_back)))
    }

    /// A slot nothing counts.
    pub(crate) fn uncounted() -> Self {
        Self(None)
    }
}

impl Drop for TurnSlot {
    fn drop(&mut self) {
        if let Some(give_back) = self.0.take() {
            give_back();
        }
    }
}

/// Slots without a limit, for a process that sets none and never leaves.
pub(crate) struct Unlimited;

impl TurnSlots for Unlimited {
    fn take(&self) -> Result<TurnSlot> {
        Ok(TurnSlot::uncounted())
    }
}

// Opening.

/// A session that is open: what its task is given.
pub(crate) struct SessionParts {
    /// The engine, built on the sink whose channel `reports` reads.
    pub(crate) agent: Arc<Agent>,
    pub(crate) store: Store,
    pub(crate) conversation: Conversation,
    /// The session's row, or none until it is written.
    pub(crate) record: Option<SessionRecord>,
    pub(crate) intake: Intake,
    pub(crate) reports: mpsc::Receiver<Report>,
    /// Whether an attached observer is shown reasoning as it streams: the flag the sink was built
    /// with, which only the session writes.
    pub(crate) shows_reasoning: Arc<AtomicBool>,
    pub(crate) slots: Arc<dyn TurnSlots>,
    pub(crate) mark: HighWaterMark,
    /// How many events are kept for an observer that comes back.
    pub(crate) replay_events: usize,
}

/// Start a session's task on what `opening` yields, and answer with its handle at once: commands
/// sent before it has opened wait in the mailbox, and are served in the order they were sent.
pub(crate) fn spawn(opening: impl Future<Output = SessionParts> + Send + 'static) -> SessionHandle {
    let (sender, mailbox) = mpsc::unbounded_channel();
    let id = Arc::new(OnceLock::new());
    tokio::spawn({
        let id = Arc::clone(&id);
        async move {
            let parts = opening.await;
            Session::new(parts, mailbox, id).run().await;
        }
    });
    SessionHandle::new(sender, id)
}

// The state.

/// What the session is doing: the only answer to whether it is busy.
enum State {
    /// The conversation is here. None when it died with a turn and could not be read again: the
    /// next turn's task reads it first.
    Idle { conversation: Option<Conversation> },
    /// The conversation is lent to the flight's task.
    Busy { flight: Box<Flight> },
    /// A release was asked: the flight, when one runs, is stopped and seen to its end, and then the
    /// session is let go.
    Closing {
        flight: Option<Box<Flight>>,
        release: Release,
    },
}

/// The releases waiting for the session to close, and the turn the first one stopped.
struct Release {
    answers: Vec<Answer<Released>>,
    stopped: Option<Uuid>,
}

/// A turn in flight, and the task the session waits for.
struct Flight {
    turn: Turn,
    task: Task,
}

/// The engine's work on a task of its own.
enum Task {
    /// The turn itself, which hands the conversation back in its result.
    Running(JoinHandle<Ran>),
    /// The settle of a turn whose task died.
    Settling(JoinHandle<Settled>),
}

/// What a turn's task answers: the conversation (none when it could not be read before the turn)
/// and the turn's result.
type Ran = (Option<Conversation>, Result<TurnOutcome>);

/// What the settle of a dead turn answers: what it recorded, and the conversation read again.
struct Settled {
    settlement: Option<TurnSettlement>,
    conversation: Result<Conversation>,
}

/// What the session knows of the turn in flight.
struct Turn {
    id: Uuid,
    /// What the session opened it as; the row says what the engine recorded.
    source: TurnSource,
    opened_on: OpenedOn,
    /// Whether its caller holds it: the absence rules read it.
    held: bool,
    cancellation: TurnCancellation,
    /// What the engine records of the turn as it goes, read however its task ends.
    ledger: TurnLedger,
    slot: TurnSlot,
    /// Where `start` is answered, until the engine's admission has answered.
    admitted: Option<Answer<TurnAdmitted>>,
    /// The row's facts, once the engine has written it.
    row: Option<RowOpened>,
    /// Whether `Turn(Started)` has been published.
    announced: bool,
    /// How the engine says the turn ended, which the session keeps to itself.
    ended: Option<TurnEnding>,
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
}

// The session.

struct Session {
    agent: Arc<Agent>,
    store: Store,
    intake: Intake,
    publisher: Publisher,
    reports: mpsc::Receiver<Report>,
    mailbox: mpsc::UnboundedReceiver<Command>,
    /// Whether a handle is left to send: once every one is dropped, nothing more arrives.
    mailbox_open: bool,
    state: State,
    record: Option<SessionRecord>,
    /// The session's id, which its handles read.
    id: Arc<OnceLock<Uuid>>,
    slots: Arc<dyn TurnSlots>,
    shows_reasoning: Arc<AtomicBool>,
    observers: HashMap<ObserverId, Observer>,
    /// The turn in flight as a late joiner is told it, kept as the session publishes.
    in_flight: Option<InFlight>,
    last_turn: Option<TurnClosing>,
    checklist: Vec<ChecklistItem>,
    context: Option<(u64, Option<u64>)>,
}

impl Session {
    fn new(
        parts: SessionParts,
        mailbox: mpsc::UnboundedReceiver<Command>,
        id: Arc<OnceLock<Uuid>>,
    ) -> Self {
        let SessionParts {
            agent,
            store,
            conversation,
            record,
            intake,
            reports,
            shows_reasoning,
            slots,
            mark,
            replay_events,
        } = parts;
        let publisher = Publisher::new(store.clock(), &mark, replay_events);
        let mut session = Self {
            agent,
            store,
            intake,
            publisher,
            reports,
            mailbox,
            mailbox_open: true,
            state: State::Idle {
                conversation: Some(conversation),
            },
            record: None,
            id,
            slots,
            shows_reasoning,
            observers: HashMap::new(),
            in_flight: None,
            last_turn: None,
            checklist: Vec::new(),
            context: None,
        };
        if let Some(record) = record {
            session.know_id(record.summary.id);
            session.record = Some(record);
        }
        session
    }

    /// The loop: one `select` serves the mailbox, the sink's channel, the flight's task and the
    /// observers that leave, until the session is let go.
    async fn run(mut self) {
        while !matches!(self.state, State::Closing { flight: None, .. }) {
            // Not read while a start waits for the engine's answer, so commands are served in the
            // order they were sent and nobody is shown a turn the engine may still refuse. What
            // bounds the wait is the engine's admission (the catch-up after a failed save, the MCP
            // grace, the session's row and the turn's), and for a turn whose task died meanwhile,
            // the settle of it.
            let serving = self.mailbox_open && !self.awaits_the_engine();
            tokio::select! {
                command = self.mailbox.recv(), if serving => match command {
                    Some(command) => self.serve(command),
                    // Every handle is gone: the session goes on, with nothing more to read there.
                    None => self.mailbox_open = false,
                },
                Some(report) = self.reports.recv() => self.take(report).await,
                landed = landing(&mut self.state) => self.land(landed).await,
                observer = self.publisher.next_detached() => self.detached(observer),
            }
        }
        self.close();
    }

    fn serve(&mut self, command: Command) {
        match command {
            Command::Start { turn, answer } => self.start(turn, answer),
            Command::Stop {
                turn,
                reason,
                answer,
            } => reply(answer, self.stop(turn, reason)),
            Command::Status { answer } => reply(
                answer,
                Ok(SessionStatus {
                    record: self.record.clone(),
                    state: self.state(),
                }),
            ),
            Command::Attach { observer, answer } => {
                let subscription = self.attach(observer);
                reply(answer, Ok(subscription));
            }
            Command::Release { reason, answer } => self.release(reason, answer),
            #[cfg(test)]
            Command::AbortTurn => {
                if let Some(Flight {
                    task: Task::Running(task),
                    ..
                }) = self.flight()
                {
                    task.abort();
                }
            }
        }
    }

    // The commands.

    /// Admit a turn, in this order: the session must be idle, the process must lend it a slot,
    /// and the engine's own admission, which is the first thing the turn's task does, must pass.
    /// `start` is answered once the engine has: with the turn's id when it announces the turn,
    /// with its refusal when its task ends before that.
    fn start(&mut self, turn: NewTurn, answer: Answer<TurnAdmitted>) {
        let conversation = match &mut self.state {
            State::Busy { .. } => {
                return reply(
                    answer,
                    Err(MekaError::TurnInFlight {
                        doing: "start a turn",
                    }),
                );
            }
            State::Closing { .. } => return reply(answer, Err(MekaError::SessionClosed)),
            State::Idle { conversation } => conversation,
        };
        let slot = match self.slots.take() {
            Ok(slot) => slot,
            Err(refused) => return reply(answer, Err(refused)),
        };
        // The session's profile, resolved against the config as it is now, is refused here when it
        // is gone (`ProfileGone`), and nowhere else.
        let conversation = conversation.take();
        let NewTurn {
            input,
            origin,
            if_unanswered,
            held,
        } = turn;
        let (source, opened_on) = match origin {
            TurnOrigin::Person => (TurnSource::Client, OpenedOn::Nothing),
        };
        let id = Uuid::new_v4();
        let ledger = TurnLedger::default();
        let cancellation = TurnCancellation::new();
        let input = input
            .into_engine()
            .retaining(if_unanswered)
            .identified(id)
            .ledger(ledger.clone());
        let task = tokio::spawn(run_turn(
            Arc::clone(&self.agent),
            self.store.clone(),
            conversation,
            input,
            cancellation.clone(),
        ));
        self.state = State::Busy {
            flight: Box::new(Flight {
                turn: Turn {
                    id,
                    source,
                    opened_on,
                    held,
                    cancellation,
                    ledger,
                    slot,
                    admitted: Some(answer),
                    row: None,
                    announced: false,
                    ended: None,
                },
                task: Task::Running(task),
            }),
        };
    }

    /// Stop the turn in flight for `reason`: a dead one being settled has nothing left to stop,
    /// and is the turn that was running all the same.
    fn stop(&mut self, named: Option<Uuid>, reason: CancelReason) -> Result<Stopped> {
        let Some(flight) = self.flight() else {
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

    /// A subscription whose first event is the session as it is now, built in the same step as the
    /// reader it puts in front of, so nothing is published between the two.
    fn attach(&mut self, observer: Observer) -> Subscription {
        let snapshot = self.snapshot(self.publisher.last_issued());
        let reader = self.publisher.attach(observer.after);
        let subscription = Subscription::new(snapshot, reader);
        self.observers.insert(subscription.id(), observer);
        self.show_reasoning_if_anyone_does();
        subscription
    }

    fn detached(&mut self, observer: ObserverId) {
        self.observers.remove(&observer);
        self.show_reasoning_if_anyone_does();
    }

    fn show_reasoning_if_anyone_does(&self) {
        let shown = self
            .observers
            .values()
            .any(|observer| observer.shows_reasoning);
        self.shows_reasoning.store(shown, Ordering::SeqCst);
    }

    /// Stop the turn in flight for `reason`, and close once it has ended; at once when nothing
    /// runs. A release while closing is answered with the first.
    fn release(&mut self, reason: CancelReason, answer: Answer<Released>) {
        self.state = match std::mem::replace(&mut self.state, State::Idle { conversation: None }) {
            State::Idle { .. } => State::Closing {
                flight: None,
                release: Release {
                    answers: vec![answer],
                    stopped: None,
                },
            },
            State::Busy { flight } => {
                flight.turn.cancellation.cancel(reason);
                let stopped = Some(flight.turn.id);
                State::Closing {
                    flight: Some(flight),
                    release: Release {
                        answers: vec![answer],
                        stopped,
                    },
                }
            }
            State::Closing {
                flight,
                mut release,
            } => {
                release.answers.push(answer);
                State::Closing { flight, release }
            }
        };
    }

    /// Let the session go: every subscription ends with `Closed`, after what it has not read, and
    /// every release is answered.
    fn close(self) {
        let Self {
            state, publisher, ..
        } = self;
        let State::Closing { release, .. } = state else {
            return;
        };
        // The outcomes that had not been delivered are handed back here, marked delivered (step
        // 3.3b); the background runs and the children are stopped here (step 3.8); and the
        // session's lock is given up here, last (step 3.5).
        publisher.close(ClosedBecause::Released);
        let stopped = release.stopped;
        for answer in release.answers {
            reply(answer, Ok(Released { stopped }));
        }
    }

    // The channel.

    async fn take(&mut self, report: Report) {
        for taken in self.intake.take(report).await {
            match taken {
                Taken::Publish(event) => self.publish(*event),
                Taken::Fact(fact) => self.fold(fact),
            }
        }
    }

    /// Take everything the channel holds now.
    async fn drain(&mut self) {
        while let Ok(report) = self.reports.try_recv() {
            self.take(report).await;
        }
    }

    /// Fold what the engine says of the session and its turn into the session's own knowledge.
    fn fold(&mut self, fact: EngineFact) {
        match fact {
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
            EngineFact::TurnOpened { .. }
            | EngineFact::TokenUsage(_)
            | EngineFact::PromptWithdrawn
            | EngineFact::TurnFinished
            | EngineFact::TurnRowClosed { .. } => {}
        }
    }

    /// Say that the turn in flight has started, once: from its row's facts, or when the store
    /// refused the row, from the ledger's opening and the clock; with what it was opened on, which
    /// is the session's own knowledge. Then answer `start` with its id.
    fn announce(&mut self) {
        let now = self.store.clock().now();
        let level = self.agent.cells().permission.get();
        let Some(flight) = self.flight() else {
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
        let admitted = turn.admitted.take();
        self.publish(Event::Turn(TurnEvent::Started(opening)));
        if let Some(answer) = admitted {
            reply(answer, Ok(TurnAdmitted { turn_id }));
        }
    }

    // A turn's end.

    /// The flight's task has ended. What it said is all in the channel by now, and is taken first.
    async fn land(&mut self, landed: Landed) {
        self.drain().await;
        match landed {
            Landed::Ran(Ok((conversation, result))) => {
                self.end(conversation, Outcome::Returned(result)).await;
            }
            Landed::Ran(Err(died)) => self.settle(&died),
            Landed::Settled(settled) => {
                let (settlement, conversation, settled) = match settled {
                    Ok(Settled {
                        settlement,
                        conversation,
                    }) => {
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
        }
    }

    /// Settle the turn whose task died, from its ledger, and read the conversation again: on a task
    /// of its own, since both write and emit through the sink, while the loop goes on.
    fn settle(&mut self, died: &JoinError) {
        tracing::warn!("the turn's task died: {died}; the turn is settled from its ledger");
        let agent = Arc::clone(&self.agent);
        let store = self.store.clone();
        let Some(flight) = self.flight() else {
            return;
        };
        let task = tokio::spawn(settle_dead(
            agent,
            store,
            flight.turn.ledger.clone(),
            task_died(),
        ));
        flight.task = Task::Settling(task);
    }

    /// The turn in flight has ended, however its task did. One not admitted is answered to its
    /// caller and told to nobody. One admitted gets its one `Turn(Ended)`: what the channel held is
    /// taken, the parts of what no row came for are dropped, the session goes back to idle and the
    /// slot is given back, and then the end is published, with nothing between.
    async fn end(&mut self, conversation: Option<Conversation>, outcome: Outcome) {
        let Some(flight) = self.flight() else {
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
            if let Some(answer) = self
                .take_flight(conversation)
                .and_then(|flight| flight.turn.admitted)
            {
                reply(answer, Err(refusal));
            }
            return;
        }
        self.announce();
        let position = self.log_end().await;
        // The store finishes a write whose caller stopped waiting, so a task that died inside one
        // left a row whose report never came: it is read back with the rest, ahead of the end.
        if matches!(outcome, Outcome::Died { .. }) {
            self.intake.owed_through(position);
        }
        for event in self.intake.finish_turn().await {
            self.publish(event);
        }
        // What becomes of the work that opened the turn is decided here, by one policy for every
        // origin (step 3.3b).
        let ended_at = self.store.clock().now();
        let Some(flight) = self.flight() else {
            return;
        };
        let closing = closing_of(&flight.turn, outcome, position, ended_at);
        // The ending is on record by now: the engine closed the turn's row, or the settle of the
        // dead turn did.
        drop(self.take_flight(conversation));
        self.publish(Event::Turn(TurnEvent::Ended(closing)));
        // Work that waits for the session opens its turn here, in the same pass (step 3.3b).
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
        self.note(&event);
        self.publisher.publish(event);
    }

    /// Keep what an observer that attaches later is told of `event`.
    fn note(&mut self, event: &Event) {
        match event {
            Event::Session(record) => {
                self.know_id(record.summary.id);
                self.record = Some(record.clone());
            }
            Event::Checklist(items) => self.checklist.clone_from(items),
            Event::Context { used, window } => self.context = Some((*used, *window)),
            Event::Turn(TurnEvent::Started(opening)) => {
                self.in_flight = Some(InFlight::new(opening.clone()));
            }
            Event::Turn(TurnEvent::Ended(closing)) => {
                self.in_flight = None;
                self.last_turn = Some(closing.clone());
            }
            Event::Part(part) => {
                if let Some(in_flight) = &mut self.in_flight {
                    in_flight.keep(part);
                }
            }
            Event::Recorded(recorded) => {
                if let Some(in_flight) = &mut self.in_flight {
                    in_flight.recorded(recorded);
                }
            }
            _ => {}
        }
    }

    fn know_id(&self, id: Uuid) {
        if self.id.set(id).is_err() && self.id.get() != Some(&id) {
            tracing::warn!("session {id} was told an id other than the one it has");
        }
    }

    fn snapshot(&self, event: EventId) -> Snapshot {
        Snapshot {
            session: self.record.clone(),
            state: self.state(),
            turn: self.in_flight.as_ref().map(InFlight::view),
            last_turn: self.last_turn.clone(),
            prompts: Vec::new(),
            checklist: self.checklist.clone(),
            context: self.context,
            children_at_work: Vec::new(),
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
            State::Busy { flight } => SessionState::Busy(Work::Turn {
                turn_id: flight.turn.id,
                source: flight.turn.source,
            }),
            State::Closing { .. } => SessionState::Closing,
        }
    }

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

    /// The turn in flight, when it is `turn_id`.
    fn turn(&mut self, turn_id: Uuid) -> Option<&mut Turn> {
        self.flight()
            .map(|flight| &mut flight.turn)
            .filter(|turn| turn.id == turn_id)
    }

    /// Whether a start waits for the engine's answer.
    fn awaits_the_engine(&self) -> bool {
        matches!(&self.state, State::Busy { flight } if flight.turn.admitted.is_some())
    }

    /// Take the flight out, the session idle again with `conversation`, or closing with nothing
    /// left in flight.
    fn take_flight(&mut self, conversation: Option<Conversation>) -> Option<Box<Flight>> {
        match std::mem::replace(&mut self.state, State::Idle { conversation }) {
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
    match &mut flight.task {
        Task::Running(task) => Landed::Ran(task.await),
        Task::Settling(task) => Landed::Settled(task.await),
    }
}

/// A turn's task: the conversation read first when the last turn's death left it unread, then the
/// turn, whose first act is the engine's own admission.
async fn run_turn(
    agent: Arc<Agent>,
    store: Store,
    conversation: Option<Conversation>,
    input: meka_agent::TurnInput,
    cancellation: TurnCancellation,
) -> Ran {
    let mut conversation = match conversation {
        Some(conversation) => conversation,
        None => match read_again(&agent, &store).await {
            Ok(conversation) => conversation,
            Err(error) => return (None, Err(error)),
        },
    };
    let result = agent.run_turn(&mut conversation, input, cancellation).await;
    (Some(conversation), result)
}

/// Settle a turn whose task died, then read the conversation again, which died with the task.
async fn settle_dead(
    agent: Arc<Agent>,
    store: Store,
    ledger: TurnLedger,
    failure: MekaError,
) -> Settled {
    let settlement = agent.settle_dead_turn(&ledger, &failure).await;
    let conversation = read_again(&agent, &store).await;
    Settled {
        settlement,
        conversation,
    }
}

/// The conversation as the store holds it, with what the agent keeps against it reset: the two
/// calls [`Agent::settle_dead_turn`] names, in its order.
async fn read_again(agent: &Agent, store: &Store) -> Result<Conversation> {
    let conversation = match agent.session_id() {
        Some(session) => store.load_conversation(session).await?,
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

/// A turn's end, built from its ending (the engine's, or the dead turn's settlement), whether its
/// prompt was taken back, the log's end and, live only, the error a failed turn ended on.
fn closing_of(
    turn: &Turn,
    outcome: Outcome,
    position: RowPosition,
    ended_at: DateTime<Utc>,
) -> TurnClosing {
    let recorded = || turn.ended.clone().or_else(|| turn.ledger.ending());
    let (ending, refusal_text, error) = match outcome {
        Outcome::Returned(Ok(outcome)) => (recorded(), outcome.refusal_text, None),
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
    // What its sub-agents spent is added here (step 3.8).
    let tree_usage = ending.usage;
    let failure = error
        .filter(|_| ending.status == TurnStatus::Failed)
        .map(Arc::new);
    TurnClosing {
        turn_id: turn.id,
        ended_at,
        ending,
        tree_usage,
        refusal_text,
        prompt_withdrawn: turn.ledger.took_its_prompt_back(),
        position,
        failure,
    }
}

// The turn in flight, as a late joiner is told it.

/// What a late joiner needs to draw the turn in flight, kept as the session publishes it.
struct InFlight {
    opening: TurnOpening,
    /// The turn's opening message, once its row is published: the turn's first user-role row that
    /// stands under no preview, or the message a join took it for.
    message: Option<Recorded>,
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

    fn recorded(&mut self, recorded: &Recorded) {
        // A join took the opening message: the message it joined, the next row, takes its place.
        if let Row::Join { rows } = &recorded.row
            && self
                .message
                .as_ref()
                .is_some_and(|message| rows.iter().any(|taken| taken.contains(&message.position)))
        {
            self.message = None;
        }
        if self.message.is_none()
            && recorded.turn_id == Some(self.opening.turn_id)
            && recorded.preview.is_none()
            && matches!(&recorded.row, Row::Message { body, .. } if body.role == Role::User)
        {
            self.message = Some(recorded.clone());
        }
        // The row holds what its parts drew, and history says it from here on.
        if let Some(Preview::Message(message)) = &recorded.preview {
            self.parts.retain(|kept| part_ref(kept).message != *message);
        }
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
mod tests;
