//! The session's sink: what the engine does in a session, as it does it, turned into what the
//! session tells its observers.
//!
//! Only what takes time has parts: a reply's blocks as they stream, and a tool call's result while
//! the call runs. Every other message is published as its row, read back from the write that made
//! it, and nothing ahead of it.
//!
//! Two sides, because a turn runs on a task of its own and only the session's task publishes. The
//! turn's side is the [`Sink`]: the `Events` the engine emits to and the `Journal` it writes
//! through. It translates and sends, over one bounded channel, in the order the engine acts, and
//! neither publishes, reads history nor waits for anyone but the session's side. The session's side
//! is the [`Intake`], which the session's task owns: it takes what the channel carries, reads each
//! write back through [`history`], and answers what to publish, in the order to publish it.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::TryFutureExt;
use meka_agent::{Journal, NewSessionRow, StoreJournal};
use meka_base::{
    conversation::{ContentBlock, Event as LogEvent, Message, Role},
    error::{MekaError, Result},
    fs::FileLock,
    permission::Permission,
    ports::EngineEvent,
    task::BackgroundTask,
    turn::{TurnEnding, TurnSource},
};
use meka_store::{CompactionRows, RecordedEvent, Store, TurnSweep, inbox::ChangedItem};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::{
    arrivals::Take,
    event::{
        CheckpointCall, CompactionEvent, Event, HistoryChange, InboxChange, LiveExtras, MessageRef,
        Notice, NoticeKind, PartDelta, PartEvent, PartKind, PartRef, Preview, Recorded, Row,
        RowPosition,
    },
    history::{HistoryEdge, history},
    prompt::Ask,
    tree::RunRequest,
};

/// How many reports the turn's side may have sent that the session's side has not taken, before
/// the turn's side waits. Far more than a round sends between two of the session's reads, so it
/// holds back only a session that has stopped reading, and bounds what a provider streaming faster
/// than the session takes can pile up between them.
const SINK_BUFFER_REPORTS: usize = 1024;

/// How many entries of history one read back asks for; a write that wrote more is read in
/// several.
const READ_BACK_ENTRIES: usize = 64;

/// The shortest time between two events of one call's running command's output. The first chunk
/// goes at once; what arrives within this of the last event sent is held, and goes when it ends,
/// or just ahead of the call's result when that comes first. A chatty command writes thousands of
/// small chunks a second, and an event each would fill an observer's queue and push out of it the
/// numbered events it holds; a command that prints and goes quiet has printed what a person is
/// waiting on, so what is held never waits for the command to speak again.
const OUTPUT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);

// What the channel carries.

/// What the turn's side tells the session's side, in the order the engine did it.
#[derive(Debug)]
pub(crate) enum Report {
    /// An event to publish as it is.
    Event(Box<Event>),
    /// What the engine says of the session and its turn, for the session to fold into its own
    /// events.
    Fact(EngineFact),
    /// Inbox items a write changed without a row of the conversation, each as the write answered
    /// it.
    Items { items: Vec<ChangedItem> },
    /// Rows the journal wrote.
    Wrote(Written),
    /// Background tasks a write delivered whose rows go unreported.
    Delivered { tasks: Vec<BackgroundTask> },
    /// The session's row was written.
    SessionCreated { session: Uuid },
    /// A turn sweep deleted rows of the session.
    Swept { session: Uuid },
    /// A question the session's work asks the people attached to it, sent by its asker behind
    /// what the engine said before asking.
    Asked(Box<Ask>),
    /// What a round's boundary takes, asked of the session behind what the engine said before
    /// asking.
    Take(Box<Take>),
    /// The outcomes ready for a turn's opening, asked of the session by the turn's task.
    Claim(oneshot::Sender<Vec<BackgroundTask>>),
    /// What the engine asks of the session's background runs, behind what it said before.
    Run(Box<RunRequest>),
}

impl Report {
    fn event(event: Event) -> Self {
        Self::Event(Box::new(event))
    }

    /// This report of a write, with the background `tasks` the write delivered.
    fn delivering(mut self, tasks: Vec<BackgroundTask>) -> Self {
        if let Self::Wrote(written) = &mut self {
            written.tasks = tasks;
        }
        self
    }
}

/// `saved`, a write of the conversation, answered as the sink's ordered write takes it: what it
/// wrote with the background tasks it delivered, beside the inbox items it changed.
async fn delivering<Wrote>(
    saved: impl Future<Output = Result<(Wrote, meka_store::Stamped)>>,
) -> Result<((Wrote, Vec<BackgroundTask>), Vec<ChangedItem>)> {
    let (wrote, stamped) = saved.await?;
    Ok(((wrote, stamped.tasks), stamped.items))
}

/// What the engine says that the session says in its own words: the turn's start and end are the
/// session's to publish, once it knows what the engine does not.
#[derive(Debug, Clone)]
pub(crate) enum EngineFact {
    /// The journal wrote the session's row: said ahead of anything the engine does after, its own
    /// `SessionStarted` included, which a task that dies between the two never says.
    SessionRowWritten {
        id: Uuid,
    },
    SessionStarted {
        id: Uuid,
    },
    TurnStarted {
        turn_id: Uuid,
    },
    TurnOpened,
    TurnFinished,
    TurnEnded {
        turn_id: Uuid,
        ending: TurnEnding,
    },
    TokenUsage,
    PromptWithdrawn,
    /// A turn's row was written, a compaction's run between turns included: what its start says.
    TurnRowOpened {
        turn_id: Uuid,
        source: TurnSource,
        permission: Permission,
        started_at: DateTime<Utc>,
    },
    /// A turn's row was closed.
    TurnRowClosed,
}

/// One write of the conversation: its rows, in the order written, and what it stamped with them,
/// each as the write answered it: the inbox items it changed, and the background tasks it
/// delivered, whose report a row of it carries.
#[derive(Debug)]
pub(crate) struct Written {
    session: Uuid,
    rows: Vec<WrittenRow>,
    items: Vec<ChangedItem>,
    tasks: Vec<BackgroundTask>,
}

/// One row a write wrote, and what the turn's side pairs it with.
#[derive(Debug, Clone)]
struct WrittenRow {
    position: RowPosition,
    /// What was published ahead of the row, under which it stands.
    preview: Option<Preview>,
    /// Whether the row is an empty repair, whose meaning the row after it can change.
    takes_back: bool,
}

// The turn's side.

/// The turn's side: what the engine emits to and writes through, for one session. It sends each
/// translation and each write's report to the session's side, and waits only when the channel is
/// full.
pub(crate) struct Sink {
    /// The sink, for the task that sends a quiet command's held output ([`OUTPUT_INTERVAL`]).
    itself: std::sync::Weak<Self>,
    journal: StoreJournal,
    store: Store,
    /// The write order: held across each write the store answers with the inbox items it changed
    /// (every save of a row the journal makes but a compaction's, a rewind, a delivery, a stamp, a
    /// reset), whether or not it names an item, and the send of its report, so the session's own
    /// change of an item, which takes it too, is told before or after the write's and never
    /// between the two.
    order: Arc<tokio::sync::Mutex<()>>,
    /// Whether an observer attached is shown reasoning as it streams, which only the session's
    /// task writes.
    shows_reasoning: Arc<AtomicBool>,
    /// Held across a translation and its sends, so the channel carries what the engine did in the
    /// order it did it, whichever task emitted.
    side: tokio::sync::Mutex<TurnSide>,
    /// What the next write made under the write order waits for between its write and its send.
    #[cfg(any(test, feature = "testing"))]
    wait: std::sync::Mutex<Option<futures::future::BoxFuture<'static, ()>>>,
}

struct TurnSide {
    reports: mpsc::Sender<Report>,
    drafts: Drafts,
}

impl Sink {
    /// A sink writing onto `store`, and the end of its channel the session's side reads.
    #[cfg(test)]
    pub(crate) fn for_test(
        store: Store,
        shows_reasoning: Arc<AtomicBool>,
    ) -> (Arc<Self>, mpsc::Receiver<Report>) {
        let (reports, received) = Self::channel();
        (Self::on(store, reports, shows_reasoning), received)
    }

    /// The channel of one session's reports: what its sink and its asker send, and the end the
    /// session's side reads. One channel, so a question reaches the session behind what the engine
    /// said before asking it.
    pub(crate) fn channel() -> (mpsc::Sender<Report>, mpsc::Receiver<Report>) {
        mpsc::channel(SINK_BUFFER_REPORTS)
    }

    /// A sink writing onto `store` and sending on `reports`, which the session's asker sends on
    /// too.
    pub(crate) fn on(
        store: Store,
        reports: mpsc::Sender<Report>,
        shows_reasoning: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|itself| Self {
            itself: itself.clone(),
            journal: StoreJournal::new(store.clone()),
            store,
            order: Arc::default(),
            shows_reasoning,
            side: tokio::sync::Mutex::new(TurnSide {
                reports,
                drafts: Drafts::default(),
            }),
            #[cfg(any(test, feature = "testing"))]
            wait: std::sync::Mutex::new(None),
        })
    }

    /// The write order, which the session takes to change an item itself.
    pub(crate) fn write_order(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.order)
    }

    /// Make `write`, which changes inbox items and writes no row of the conversation, and send
    /// what it changed, in the order of every such write: the sink's ordered write. Answers what
    /// the write answers beside the items it changed.
    pub(crate) async fn ordered_write<Written>(
        &self,
        write: impl Future<Output = Result<(Written, Vec<ChangedItem>)>>,
    ) -> Result<Written> {
        self.in_order(write, |_, _, items| {
            (!items.is_empty()).then_some(Report::Items { items })
        })
        .await
    }

    /// Make `write`, which the store answers with the inbox items it changed, none or some, under
    /// the write order, and send what `report` makes of what it answered before the order is let
    /// go. A write that fails changed nothing and sends nothing.
    ///
    /// A fire among the items that this process queued and nobody has told is told as arrived
    /// ahead of the report ([`InboxChange::untold_fire`]): the engine reads the inbox from the
    /// store, where a fire shows before any message about it arrives, so its opening or a round
    /// can carry one the session has not been told of. Its note is taken here, as the write
    /// answers and ahead of anything the turn does next, and not where the session reads the
    /// report: the session reads its messages and its reports in no fixed order, and a message
    /// read first, the fire delivered by then, would take the note and tell nothing.
    async fn in_order<Written>(
        &self,
        write: impl Future<Output = Result<(Written, Vec<ChangedItem>)>>,
        report: impl FnOnce(&mut Drafts, &Written, Vec<ChangedItem>) -> Option<Report>,
    ) -> Result<Written> {
        let _order = self.order.lock().await;
        let (written, items) = write.await?;
        let memory = self.store.scheduler_memory();
        let arrived: Vec<Report> = items
            .iter()
            .filter_map(|changed| InboxChange::untold_fire(memory, &changed.item))
            .map(|arrived| Report::Event(Box::new(Event::Inbox(arrived))))
            .collect();
        #[cfg(any(test, feature = "testing"))]
        {
            let wait = meka_base::sync::lock(&self.wait).take();
            if let Some(wait) = wait {
                wait.await;
            }
        }
        self.send(|drafts| {
            arrived
                .into_iter()
                .chain(report(drafts, &written, items))
                .collect()
        })
        .await;
        Ok(written)
    }

    /// Have the next write made under the write order wait for `wait` between its write and its
    /// send.
    #[cfg(test)]
    pub(crate) fn wait_before_send_for_test(&self, wait: futures::future::BoxFuture<'static, ()>) {
        *meka_base::sync::lock(&self.wait) = Some(wait);
    }

    /// Send what the output of `call` holds once its interval ends, at `due`. Until then every
    /// chunk of it is held for this send, so no two events of one call's output are closer than the
    /// interval; a call that has ended by then has nothing left to send.
    fn send_held_output(&self, call: String, due: tokio::time::Instant) {
        let itself = self.itself.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(due).await;
            if let Some(sink) = itself.upgrade() {
                sink.send(|drafts| {
                    drafts
                        .take_held_output(&call, tokio::time::Instant::now())
                        .into_iter()
                        .collect()
                })
                .await;
            }
        });
    }

    /// Work out what to send under the lock, then send it, in order. A session's side that is gone
    /// takes nothing more: the engine goes on, and what it says is lost to nobody.
    async fn send(&self, translate: impl FnOnce(&mut Drafts) -> Vec<Report>) {
        let mut side = self.side.lock().await;
        let reports = translate(&mut side.drafts);
        for report in reports {
            if side.reports.send(report).await.is_err() {
                tracing::debug!(
                    "the session's side of a sink is gone; what the engine says is dropped"
                );
                return;
            }
        }
    }
}

#[async_trait]
impl meka_base::ports::Events for Sink {
    async fn emit(&self, event: EngineEvent) {
        let mut output_due = None;
        self.send(|drafts| {
            let (reports, due) = drafts.translate(event, tokio::time::Instant::now());
            output_due = due;
            reports
        })
        .await;
        if let Some((call, due)) = output_due {
            self.send_held_output(call, due);
        }
    }

    /// Not while an observer attached is shown reasoning as it streams, since it keeps what it was
    /// shown.
    fn may_retry_silently(&self) -> bool {
        !self.shows_reasoning.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Journal for Sink {
    async fn ensure_session(
        &self,
        row: NewSessionRow,
    ) -> Result<(Uuid, std::result::Result<FileLock, MekaError>)> {
        let created = self.journal.ensure_session(row).await?;
        let session = created.0;
        self.send(|_| vec![Report::SessionCreated { session }])
            .await;
        Ok(created)
    }

    async fn open_turn(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        source: TurnSource,
        permission: Permission,
        started_at: DateTime<Utc>,
    ) -> Result<()> {
        self.journal
            .open_turn(session_id, turn_id, source, permission, started_at)
            .await?;
        self.send(|drafts| {
            drafts.begin_turn(turn_id);
            vec![Report::Fact(EngineFact::TurnRowOpened {
                turn_id,
                source,
                permission,
                started_at,
            })]
        })
        .await;
        Ok(())
    }

    async fn close_turn(&self, turn_id: Uuid, ending: &TurnEnding) -> Result<()> {
        self.journal.close_turn(turn_id, ending).await?;
        self.send(|drafts| {
            if drafts.turn == Some(turn_id) {
                drafts.turn = None;
            }
            vec![Report::Fact(EngineFact::TurnRowClosed)]
        })
        .await;
        Ok(())
    }

    async fn save_event(
        &self,
        session_id: Uuid,
        event: &LogEvent,
        marking: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<i64> {
        let saved = self
            .store
            .save_event_carrying(session_id, event, marking, outcomes, turn);
        self.in_order(delivering(saved), |drafts, (position, tasks), items| {
            Some(
                drafts
                    .wrote(session_id, &[(event, false)], &[*position], items)
                    .delivering(tasks.clone()),
            )
        })
        .await
        .map(|(position, _)| position)
    }

    async fn save_event_resetting_inbox(
        &self,
        session_id: Uuid,
        event: &LogEvent,
        resetting: &[Uuid],
        not_before: DateTime<Utc>,
        turn: Option<Uuid>,
    ) -> Result<i64> {
        let saved = self
            .store
            .save_event_resetting_inbox(session_id, event, resetting, not_before, turn);
        self.in_order(saved, |drafts, position, items| {
            Some(drafts.wrote(session_id, &[(event, false)], &[*position], items))
        })
        .await
    }

    async fn save_events(
        &self,
        session_id: Uuid,
        events: Vec<RecordedEvent>,
        marking: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<Vec<i64>> {
        let written: Vec<LogEvent> = events.iter().map(|event| event.event.clone()).collect();
        let saved = self
            .store
            .save_events_atomic_carrying(session_id, events, marking, outcomes, turn);
        self.in_order(delivering(saved), |drafts, (positions, tasks), items| {
            let rows: Vec<(&LogEvent, bool)> = written.iter().map(|event| (event, false)).collect();
            Some(
                drafts
                    .wrote(session_id, &rows, positions, items)
                    .delivering(tasks.clone()),
            )
        })
        .await
        .map(|(positions, _)| positions)
    }

    async fn save_compaction(
        &self,
        session_id: Uuid,
        boundary: &LogEvent,
        kept: &[Message],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<CompactionRows> {
        let (written, delivered) = self
            .store
            .save_compaction_carrying(session_id, boundary, kept, outcomes, turn)
            .await?;
        // Told against the wrong rows, a copy would stand under another's preview; left
        // unreported, the next write's report reads it back.
        if written.copies.len() != kept.len() {
            tracing::error!(
                "failed to pair a compaction's rows with what it kept: {copies} position(s) for \
                 {count} message(s)",
                copies = written.copies.len(),
                count = kept.len()
            );
            self.send(|_| vec![Report::Delivered { tasks: delivered }])
                .await;
            return Ok(written);
        }
        let copies: Vec<LogEvent> = kept
            .iter()
            .map(|message| LogEvent::Append(message.clone()))
            .collect();
        let repair = written.repair.map(|_| LogEvent::Repair {
            replaced_count: kept.len(),
            messages: kept.to_vec(),
        });
        let positions: Vec<i64> = std::iter::once(written.boundary)
            .chain(written.copies.iter().copied())
            .chain(written.repair)
            .collect();
        self.send(|drafts| {
            let rows: Vec<(&LogEvent, bool)> = std::iter::once((boundary, false))
                .chain(copies.iter().map(|copy| (copy, true)))
                .chain(repair.iter().map(|repair| (repair, false)))
                .collect();
            vec![
                drafts
                    .wrote(session_id, &rows, &positions, Vec::new())
                    .delivering(delivered),
            ]
        })
        .await;
        Ok(written)
    }

    async fn save_rewind(&self, session_id: Uuid, event: &LogEvent) -> Result<i64> {
        let saved = self.store.save_rewind(session_id, event);
        self.in_order(saved, |drafts, position, items| {
            Some(drafts.wrote(session_id, &[(event, false)], &[*position], items))
        })
        .await
    }

    async fn mark_delivered(&self, session_id: Uuid) -> Result<Vec<Uuid>> {
        let inbox = self.store.inbox_store();
        self.ordered_write(inbox.mark_delivered(session_id).map_ok(|items| {
            let ids = items.iter().map(|changed| changed.item.id).collect();
            (ids, items)
        }))
        .await
    }

    async fn stamp_appended_after_rewrite(&self, ids: &[Uuid]) -> Result<()> {
        let inbox = self.store.inbox_store();
        self.ordered_write(
            inbox
                .stamp_appended_after_rewrite(ids)
                .map_ok(|items| ((), items)),
        )
        .await
    }

    async fn reset_pending(&self, ids: &[Uuid], not_before: DateTime<Utc>) -> Result<()> {
        let inbox = self.store.inbox_store();
        self.ordered_write(
            inbox
                .reset_pending(ids, not_before)
                .map_ok(|items| ((), items)),
        )
        .await
    }

    async fn sweep_expired_turns(
        &self,
        session_id: Uuid,
        cutoff: DateTime<Utc>,
    ) -> Result<TurnSweep> {
        let sweep = self.journal.sweep_expired_turns(session_id, cutoff).await?;
        if !sweep.is_empty() {
            self.send(|_| {
                vec![Report::Swept {
                    session: session_id,
                }]
            })
            .await;
        }
        Ok(sweep)
    }
}

/// What the turn's side knows of the messages being written: the refs it assigned and the parts
/// it published under each, the reply being streamed, and the calls whose results are.
#[derive(Default)]
struct Drafts {
    /// The turn the engine is running, a compaction's run between turns included.
    turn: Option<Uuid>,
    /// The ref the next message gets.
    last_ref: u64,
    /// How many parts each ref of the turn has had published: the index its next part takes.
    published: HashMap<MessageRef, usize>,
    /// The reply being streamed: its ref, once a part of it was published.
    reply: Option<MessageRef>,
    /// The part of the reply being streamed into, a text's or a reasoning's.
    streaming: Option<(PartRef, Streaming)>,
    /// The ref the results of the reply's calls are published under, once one started. The
    /// results belong to the reply whose calls they answer: the next reply's get a ref of their
    /// own.
    results: Option<MessageRef>,
    /// Each call by its id while it can still be shown: its part in the reply, and its result's
    /// once it started. Forgotten once its result is completed or dropped.
    calls: HashMap<String, (PartRef, Option<PartRef>)>,
    /// The ref each call's result was published under, by the call's id, for the turn: what a row
    /// holding the result finds its ref by.
    answered: HashMap<String, MessageRef>,
    /// The compaction in progress, by the id its events carry, until its row is written.
    compaction: Option<String>,
    /// Each running command's output held back, by its call's id, and when the last event of it
    /// was sent ([`OUTPUT_INTERVAL`]).
    output: HashMap<String, HeldOutput>,
}

/// One call's running command's output held back since the last event of it.
#[derive(Default)]
struct HeldOutput {
    held: String,
    /// None until the first event of it is sent, so the first chunk is never held.
    sent_at: Option<tokio::time::Instant>,
    /// Whether a task waits for the interval's end to send what is held; every chunk is held for
    /// it meanwhile.
    awaited: bool,
}

impl HeldOutput {
    /// When the interval of the last event sent ends, while it still runs at `now`: `None` once it
    /// has ended, and before any event was sent.
    fn interval_end(&self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        self.sent_at
            .map(|sent| sent + OUTPUT_INTERVAL)
            .filter(|end| now < *end)
    }

    /// What is held, as the event of `part` that tells it at `now`.
    fn release(&mut self, part: PartRef, now: tokio::time::Instant) -> Report {
        self.sent_at = Some(now);
        part_event(PartEvent::Delta {
            part,
            delta: PartDelta::Output(std::mem::take(&mut self.held)),
        })
    }
}

/// What kind of part the reply is streaming into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Streaming {
    Text,
    Reasoning,
}

impl Drafts {
    /// A turn began: nothing of an earlier one is still being written, and no ref spans turns.
    fn begin_turn(&mut self, turn_id: Uuid) {
        self.turn = Some(turn_id);
        self.published.clear();
        self.reply = None;
        self.streaming = None;
        self.results = None;
        self.calls.clear();
        self.answered.clear();
        self.output.clear();
    }

    fn new_ref(&mut self) -> MessageRef {
        self.last_ref = self.last_ref.saturating_add(1);
        MessageRef(self.last_ref)
    }

    /// The next part under `message`.
    fn next_part(&mut self, message: MessageRef) -> PartRef {
        let published = self.published.entry(message).or_default();
        let index = *published;
        *published = published.saturating_add(1);
        PartRef {
            turn_id: self.turn,
            message,
            index,
        }
    }

    /// The next part of the reply, which opens it if none of it was published. A reply opened is
    /// a new round: its calls' results are not the last round's.
    fn next_reply_part(&mut self) -> PartRef {
        let reply = match self.reply {
            Some(reply) => reply,
            None => {
                let reply = self.new_ref();
                self.reply = Some(reply);
                self.results = None;
                reply
            }
        };
        self.next_part(reply)
    }

    /// The part the reply streams `kind` into: the one open, or a new one, started in `out`.
    fn streaming_part(&mut self, kind: Streaming, out: &mut Vec<Report>) -> PartRef {
        if let Some((part, open)) = self.streaming
            && open == kind
        {
            return part;
        }
        let part = self.next_reply_part();
        self.streaming = Some((part, kind));
        out.push(part_event(PartEvent::Started {
            part,
            kind: match kind {
                Streaming::Text => PartKind::Text,
                Streaming::Reasoning => PartKind::Reasoning,
            },
        }));
        part
    }

    /// The reasoning part open, taken: its end is the next event of it.
    fn take_open_reasoning(&mut self) -> Option<PartRef> {
        match self.streaming {
            Some((part, Streaming::Reasoning)) => {
                self.streaming = None;
                Some(part)
            }
            _ => None,
        }
    }

    /// The reply's stream is over: by its row, by a row that follows it, or by the turn's end.
    fn end_reply(&mut self) -> Option<MessageRef> {
        self.streaming = None;
        self.reply.take()
    }

    /// The part of call `id`'s result, under the ref of the reply's results.
    fn result_part(&mut self, id: &str) -> PartRef {
        let results = match self.results {
            Some(results) => results,
            None => {
                let results = self.new_ref();
                self.results = Some(results);
                results
            }
        };
        self.answered.insert(id.to_string(), results);
        self.next_part(results)
    }

    /// What the engine's `event` becomes, under what the turn's side knows by now, `now` being
    /// when it arrived; and, when it is a command's output that began to be held, the call and when
    /// the interval it is held for ends ([`OUTPUT_INTERVAL`]).
    fn translate(
        &mut self,
        event: EngineEvent,
        now: tokio::time::Instant,
    ) -> (Vec<Report>, Option<(String, tokio::time::Instant)>) {
        let mut out = Vec::new();
        let mut output_due = None;
        match event {
            EngineEvent::SessionStarted { id } => {
                out.push(Report::Fact(EngineFact::SessionStarted { id }));
            }
            EngineEvent::TurnStarted { turn_id } => {
                self.begin_turn(turn_id);
                out.push(Report::Fact(EngineFact::TurnStarted { turn_id }));
            }
            EngineEvent::TurnOpened { .. } => out.push(Report::Fact(EngineFact::TurnOpened)),
            EngineEvent::TurnEnded { turn_id, ending } => {
                self.end_reply();
                out.push(Report::Fact(EngineFact::TurnEnded { turn_id, ending }));
            }
            EngineEvent::TurnFinished => out.push(Report::Fact(EngineFact::TurnFinished)),
            EngineEvent::PromptWithdrawn => out.push(Report::Fact(EngineFact::PromptWithdrawn)),
            EngineEvent::TokenUsage(_) => out.push(Report::Fact(EngineFact::TokenUsage)),
            // A user-role message does not stream: its row is written as it enters the
            // conversation, and is what announces it, with the tasks it reports and the items it
            // carries ahead of it.
            EngineEvent::MessageAppended { .. }
            | EngineEvent::InboxAppended { .. }
            | EngineEvent::BackgroundReported { .. }
            | EngineEvent::Nudged { .. } => {}
            // The write that made it reported what it changed: the journal's of a delivery, the
            // schedules port's of a withdrawal.
            EngineEvent::InboxDelivered { .. } | EngineEvent::InboxWithdrawn { .. } => {}
            EngineEvent::AssistantTextDelta(text) => {
                let part = self.streaming_part(Streaming::Text, &mut out);
                out.push(part_event(PartEvent::Delta {
                    part,
                    delta: PartDelta::Text(text),
                }));
            }
            EngineEvent::ThinkingProgress { estimated_tokens } => {
                let part = self.streaming_part(Streaming::Reasoning, &mut out);
                out.push(part_event(PartEvent::Delta {
                    part,
                    delta: PartDelta::ReasoningEstimate(estimated_tokens),
                }));
            }
            EngineEvent::ThinkingDelta(text) => {
                let part = self.streaming_part(Streaming::Reasoning, &mut out);
                out.push(part_event(PartEvent::Delta {
                    part,
                    delta: PartDelta::Reasoning(text),
                }));
            }
            EngineEvent::ThinkingBlock { content } => {
                let part = self
                    .take_open_reasoning()
                    .unwrap_or_else(|| self.next_reply_part());
                out.push(part_event(PartEvent::Completed {
                    part,
                    block: Box::new(ContentBlock::Thinking {
                        parts: vec![meka_base::conversation::ReasoningPart::reasoning(content)],
                        opaque: None,
                        provider_fields: None,
                    }),
                    live: None,
                }));
            }
            // A request sent again after a failed stream goes on under the ref it opened: nothing
            // marks where such an attempt ended.
            EngineEvent::ThinkingEnded => {
                if let Some(part) = self.take_open_reasoning() {
                    out.push(part_event(PartEvent::Completed {
                        part,
                        block: Box::new(ContentBlock::Thinking {
                            parts: Vec::new(),
                            opaque: None,
                            provider_fields: None,
                        }),
                        live: None,
                    }));
                }
            }
            EngineEvent::RedactedThinking => {
                self.streaming = None;
                let part = self.next_reply_part();
                out.push(part_event(PartEvent::Completed {
                    part,
                    block: Box::new(ContentBlock::RedactedThinking {
                        data: String::new(),
                        provider_fields: None,
                    }),
                    live: None,
                }));
            }
            EngineEvent::ToolCallComposing { id, name } => {
                self.streaming = None;
                let part = self.next_reply_part();
                self.calls.insert(id.clone(), (part, None));
                out.push(part_event(PartEvent::Started {
                    part,
                    kind: PartKind::ToolUse { call: id, name },
                }));
            }
            EngineEvent::ToolCallStarted {
                id,
                name,
                input,
                display_summary,
                unparsed,
            } => {
                self.streaming = None;
                let composing = self
                    .calls
                    .get(&id)
                    .filter(|(_, result)| result.is_none())
                    .map(|(part, _)| *part);
                let part = composing.unwrap_or_else(|| self.next_reply_part());
                out.push(part_event(PartEvent::Completed {
                    part,
                    block: Box::new(ContentBlock::ToolUse {
                        id: id.clone(),
                        name,
                        input,
                        unparsed,
                        provider_fields: None,
                    }),
                    live: Some(LiveExtras::ToolUse { display_summary }),
                }));
                let result = self.result_part(&id);
                self.calls.insert(id.clone(), (part, Some(result)));
                out.push(part_event(PartEvent::Started {
                    part: result,
                    kind: PartKind::ToolResult { call: id },
                }));
            }
            EngineEvent::ToolCallDropped { id, started: _ } => {
                self.output.remove(&id);
                if let Some((part, result)) = self.calls.remove(&id) {
                    out.push(part_event(PartEvent::Dropped { part }));
                    if let Some(part) = result {
                        out.push(part_event(PartEvent::Dropped { part }));
                    }
                }
            }
            EngineEvent::ToolCallOutputDelta { id, chunk } => {
                if let Some(part) = self.result_of(&id) {
                    let output = self.output.entry(id.clone()).or_default();
                    output.held.push_str(&chunk);
                    if output.awaited {
                        // Held for the send that waits for the interval's end.
                    } else if let Some(end) = output.interval_end(now) {
                        output.awaited = true;
                        output_due = Some((id, end));
                    } else {
                        out.push(output.release(part, now));
                    }
                }
            }
            EngineEvent::McpProgress(progress) => {
                if let Some(part) = self.result_of(&progress.tool_use_id) {
                    out.push(part_event(PartEvent::Delta {
                        part,
                        delta: PartDelta::Progress {
                            server: progress.server_name,
                            tool: progress.tool_name,
                            progress: progress.progress,
                            total: progress.total,
                            message: progress.message,
                        },
                    }));
                }
            }
            EngineEvent::SubAgentActivity {
                tool_call_id,
                summary,
            } => {
                if let Some(part) = self.result_of(&tool_call_id) {
                    out.push(part_event(PartEvent::Delta {
                        part,
                        delta: PartDelta::Activity(summary),
                    }));
                }
            }
            EngineEvent::ToolCallCompleted {
                id,
                name: _,
                is_error,
                content,
                metadata,
                display,
            } => {
                let started = self.calls.remove(&id).and_then(|(_, result)| result);
                let part = started.unwrap_or_else(|| self.result_part(&id));
                if let Some(output) = self.output.remove(&id)
                    && !output.held.is_empty()
                {
                    out.push(part_event(PartEvent::Delta {
                        part,
                        delta: PartDelta::Output(output.held),
                    }));
                }
                out.push(part_event(PartEvent::Completed {
                    part,
                    block: Box::new(ContentBlock::ToolResult {
                        tool_use_id: id,
                        content,
                        is_error,
                        display,
                    }),
                    live: metadata.map(LiveExtras::ToolResult),
                }));
            }
            // The reply's record says both, in its row.
            EngineEvent::ReplyStopped { .. } | EngineEvent::NoAnswer => {}
            EngineEvent::ChecklistUpdated { items } => {
                out.push(Report::event(Event::Checklist(items)));
            }
            EngineEvent::ContextMeasured { used, window } => {
                out.push(Report::event(Event::Context {
                    used,
                    window: (window > 0).then_some(window),
                }));
            }
            EngineEvent::Notice(notice) => {
                let kind = match notice.redaction {
                    Some(_) => NoticeKind::Redaction,
                    None => match notice.kind {
                        meka_base::ports::NoticeKind::Advisory => NoticeKind::Advisory,
                        meka_base::ports::NoticeKind::StageDirection => NoticeKind::StageDirection,
                    },
                };
                out.push(Report::event(Event::Notice(Notice {
                    level: notice.level,
                    text: notice.text,
                    kind,
                })));
            }
            EngineEvent::CompactionStarted { id, trigger } => {
                self.compaction = Some(id.clone());
                out.push(Report::event(Event::Compaction(CompactionEvent::Started {
                    id,
                    trigger,
                })));
            }
            EngineEvent::CheckpointCallCompleted {
                id,
                name,
                input,
                content,
                is_error,
                display,
            } => {
                out.push(Report::event(Event::Compaction(CompactionEvent::Call {
                    call: Box::new(CheckpointCall {
                        id,
                        name,
                        input,
                        content,
                        is_error,
                        display,
                    }),
                })));
            }
            // Its row was written before it and paired with the compaction then.
            EngineEvent::Compacted { .. } => self.compaction = None,
            // Its row, when the store took it, was written before it and paired with the
            // compaction then; one the store refused leaves the compaction open, and its end is
            // told here in the row's place.
            EngineEvent::CompactionFailed {
                id,
                trigger,
                error,
                interrupted,
            } => {
                if self.compaction.take().is_some() {
                    out.push(Report::event(Event::Compaction(CompactionEvent::Failed {
                        id,
                        trigger,
                        error,
                        interrupted,
                    })));
                }
            }
        }
        (out, output_due)
    }

    /// The part of the result of call `id`, while its call can still be shown.
    fn result_of(&self, id: &str) -> Option<PartRef> {
        self.calls.get(id).and_then(|(_, result)| *result)
    }

    /// What the output of `call` holds, as the event that tells it at `now`, the end of the
    /// interval it was held for. Nothing for a call that holds nothing, or that has ended or was
    /// dropped since.
    fn take_held_output(&mut self, call: &str, now: tokio::time::Instant) -> Option<Report> {
        let part = self.result_of(call)?;
        let output = self.output.get_mut(call)?;
        output.awaited = false;
        (!output.held.is_empty()).then(|| output.release(part, now))
    }

    /// What a write of `rows` at `positions` reports: each row with what was published ahead of
    /// it. `rows` names the copies a compaction kept, which history shows where they were said.
    fn wrote(
        &mut self,
        session: Uuid,
        rows: &[(&LogEvent, bool)],
        positions: &[i64],
        items: Vec<ChangedItem>,
    ) -> Report {
        let rows = rows
            .iter()
            .zip(positions)
            .map(|((event, kept), position)| {
                let preview = match event {
                    LogEvent::Append(_) if *kept => None,
                    LogEvent::Append(message) => self.pair(message),
                    // A compaction has the one row, which ends it.
                    LogEvent::CompactBoundary { .. } | LogEvent::CompactionFailed(_) => {
                        self.compaction.take().map(Preview::Compaction)
                    }
                    LogEvent::Repair { .. } | LogEvent::Redact { .. } | LogEvent::Unsign => None,
                };
                WrittenRow {
                    position: RowPosition(*position),
                    preview,
                    takes_back: matches!(event, LogEvent::Repair { messages, .. } if messages.is_empty()),
                }
            })
            .collect();
        Report::Wrote(Written {
            session,
            rows,
            items,
            tasks: Vec::new(),
        })
    }

    /// What was published ahead of a written `message`. Only a reply's blocks and its calls'
    /// results have parts, and every one of them is published before the write that records it:
    /// `Agent::run_rounds` draws a reply, and announces the calls the stream left unstarted, before
    /// it saves the round, and `Agent::run_tool_round` announces each call's end
    /// (`announce_completions`) before `save_carrying`.
    fn pair(&mut self, message: &Message) -> Option<Preview> {
        match message.role {
            // The reply open now is the one this row records.
            Role::Assistant => self.end_reply().map(Preview::Message),
            Role::User => {
                // A user-role row is written as its message enters the conversation, after every
                // reply row: a reply still streaming was cut with nothing to record.
                self.end_reply();
                message
                    .content
                    .iter()
                    .find_map(|block| match block {
                        ContentBlock::ToolResult { tool_use_id, .. } => {
                            self.answered.get(tool_use_id).copied()
                        }
                        _ => None,
                    })
                    .map(Preview::Message)
            }
        }
    }
}

fn part_event(event: PartEvent) -> Report {
    Report::event(Event::Part(event))
}

// The session's side.

/// What the session's side answers for a report: an event to publish, a fact of the engine's for
/// the session to fold into its own, a question for the session's prompts, what a turn asks of
/// what arrives for it (a take, a claim), a task a write delivered, or a request of its runs.
#[derive(Debug)]
pub(crate) enum Taken {
    Publish(Box<Event>),
    Fact(EngineFact),
    Ask(Box<Ask>),
    Take(Box<Take>),
    Claim(oneshot::Sender<Vec<BackgroundTask>>),
    /// A background task's record as a write of the conversation left it, delivered: told by the
    /// session, which tells every change of a task's row.
    Task(Box<BackgroundTask>),
    Run(Box<RunRequest>),
}

impl Taken {
    fn publish(event: Event) -> Self {
        Self::Publish(Box::new(event))
    }
}

/// The session's side: takes what the turn's side reports and answers what to publish, each row
/// written read back through history and published as it is read. The session's task owns one for
/// as long as the session is resident, across turns and between them.
pub(crate) struct Intake {
    store: Store,
    session: Option<Uuid>,
    /// Every row up to here is settled: what it says can no longer come to be something history
    /// shows. The next read starts after it.
    floor: RowPosition,
    /// The last row written, as far as this side was told.
    last_written: RowPosition,
    /// The highest position published: no row at or below it is published again.
    published_through: RowPosition,
    /// A trailing empty repair, whose meaning the row after it can change, and the row it read as
    /// when it was last read, when it was shown: a rewind can become a join.
    unsettled: Option<(RowPosition, Option<Row>)>,
    /// The last position reported whose read back failed, read again by the next write's or at
    /// the turn's end.
    unread: Option<RowPosition>,
    /// The rows written not yet read back, with what the turn's side paired each with.
    written: BTreeMap<RowPosition, WrittenRow>,
    /// What was published under each ref of the turn.
    drawn: HashMap<MessageRef, Drawn>,
}

/// What was published under one ref.
#[derive(Default)]
struct Drawn {
    /// Each part by its index, and whether it was dropped.
    parts: BTreeMap<usize, (PartRef, bool)>,
    /// Whether a row was written under it.
    rowed: bool,
}

impl Intake {
    /// The session's side for `session`, or for a session whose row is not written yet. Nothing at
    /// or below the log's end is published again, but a log that ends on an empty repair is not
    /// settled at its end: the row the next turn writes can make the repair a join, published
    /// then, or say `HistoryChanged` of a rewind it showed.
    pub(crate) async fn open(store: Store, session: Option<Uuid>) -> Result<Self> {
        let mut intake = Self {
            store,
            session,
            floor: RowPosition(0),
            last_written: RowPosition(0),
            published_through: RowPosition(0),
            unsettled: None,
            unread: None,
            written: BTreeMap::new(),
            drawn: HashMap::new(),
        };
        let Some(session) = session else {
            return Ok(intake);
        };
        let (floor, last, takes_back) = settled_end(&intake.store, session).await?;
        intake.floor = floor;
        intake.last_written = last;
        intake.published_through = last;
        if takes_back {
            let shown = intake
                .read_back(session, floor, last)
                .await?
                .into_iter()
                .find(|entry| entry.position == last)
                .map(|entry| entry.row);
            intake.unsettled = Some((last, shown));
        }
        Ok(intake)
    }

    /// The turn's task died and the log ends at `end`: what lies above the last write this side
    /// was told of was written by a write whose report never came, since the store finishes a
    /// write whose caller stopped waiting. Its read-back is owed, as a failed read's is, and
    /// [`Self::finish_turn`] reads it.
    pub(crate) fn owed_through(&mut self, end: RowPosition) {
        if end > self.last_written {
            self.unread = Some(self.unread.map_or(end, |unread| unread.max(end)));
        }
    }

    /// The highest position published: a row at or below it is history, and one above it is
    /// still to be published.
    pub(crate) fn published_through(&self) -> RowPosition {
        self.published_through
    }

    /// Take `report`: what to publish for it, in order, and the facts it carries.
    pub(crate) async fn take(&mut self, report: Report) -> Vec<Taken> {
        let mut out = Vec::new();
        match report {
            Report::Event(event) => {
                self.note(&event);
                out.push(Taken::Publish(event));
            }
            Report::Fact(fact) => out.push(Taken::Fact(fact)),
            Report::Items { items } => changed(items, &mut out),
            // The session's record is the session's to publish: it holds the settings, and the
            // title and the pin it writes to the row first.
            Report::SessionCreated { session } => {
                self.session = Some(session);
                out.push(Taken::Fact(EngineFact::SessionRowWritten { id: session }));
            }
            Report::Swept { session } => match self.store.last_log_row(session).await {
                // No row the sweep deleted is named, and nothing cheaper says which was the
                // highest: history is to be read again up to the log's end.
                Ok(end) => out.push(Taken::publish(Event::HistoryChanged {
                    position: RowPosition(end.unwrap_or(0)),
                    because: HistoryChange::Swept,
                })),
                Err(error) => {
                    tracing::warn!("failed to read the log's end after a turn sweep: {error}");
                }
            },
            Report::Wrote(written) => self.wrote(written, &mut out).await,
            Report::Asked(ask) => out.push(Taken::Ask(ask)),
            Report::Take(take) => out.push(Taken::Take(take)),
            Report::Claim(answer) => out.push(Taken::Claim(answer)),
            Report::Delivered { tasks } => delivered(tasks, &mut out),
            Report::Run(request) => out.push(Taken::Run(request)),
        }
        out
    }

    /// The turn has ended and its task been joined, and everything it reported taken: read once
    /// more what a failed read left unread, then drop every part of a message no row came for,
    /// since the conversation holds none of it. What is answered goes ahead of the turn's end, and
    /// nothing of the turn is published after it.
    pub(crate) async fn finish_turn(&mut self) -> Vec<Event> {
        let mut out = Vec::new();
        if let (Some(through), Some(session)) = (self.unread.take(), self.session) {
            match self.read_back(session, self.floor, through).await {
                Ok(entries) => {
                    for entry in entries {
                        self.arrive(entry, &mut out);
                    }
                    self.floor = self.floor.max(through);
                }
                // Given up as live rows: history says them, and a host reads it again.
                Err(error) => {
                    tracing::warn!("failed again to read back what the turn wrote: {error}");
                    out.push(Taken::publish(Event::HistoryChanged {
                        position: through,
                        because: HistoryChange::Unread,
                    }));
                    self.floor = self.floor.max(through);
                    self.published_through = self.published_through.max(through);
                }
            }
            let floor = self.floor;
            self.written.retain(|position, _| *position > floor);
        }
        let mut published: Vec<Event> = out
            .into_iter()
            .filter_map(|taken| match taken {
                Taken::Publish(event) => Some(*event),
                Taken::Fact(_)
                | Taken::Ask(_)
                | Taken::Take(_)
                | Taken::Claim(_)
                | Taken::Task(_)
                | Taken::Run(_) => None,
            })
            .collect();
        for (_, drawn) in std::mem::take(&mut self.drawn) {
            if drawn.rowed {
                continue;
            }
            published.extend(
                drawn
                    .parts
                    .into_values()
                    .filter(|(_, dropped)| !dropped)
                    .map(|(part, _)| Event::Part(PartEvent::Dropped { part })),
            );
        }
        published
    }

    /// Note what a part event publishes under its ref.
    fn note(&mut self, event: &Event) {
        let Event::Part(part) = event else {
            return;
        };
        let (part, dropped) = match part {
            PartEvent::Started { part, .. }
            | PartEvent::Delta { part, .. }
            | PartEvent::Completed { part, .. } => (*part, false),
            PartEvent::Dropped { part } => (*part, true),
        };
        let drawn = self.drawn.entry(part.message).or_default();
        drawn.parts.entry(part.index).or_insert((part, false)).1 |= dropped;
    }

    async fn wrote(&mut self, written: Written, out: &mut Vec<Taken>) {
        let Written {
            session,
            rows,
            items,
            tasks,
        } = written;
        self.session = Some(session);
        changed(items, out);
        delivered(tasks, out);
        let Some(last) = rows.last().cloned() else {
            return;
        };
        for row in &rows {
            if let Some(Preview::Message(message)) = &row.preview {
                self.drawn.entry(*message).or_default().rowed = true;
            }
            self.written.insert(row.position, row.clone());
        }
        // A write that ends on an empty repair leaves it unsettled until the row after it, in
        // whichever turn that comes; every row before it is settled now.
        let settled = if last.takes_back {
            rows.iter()
                .rev()
                .nth(1)
                .map_or(self.last_written, |row| row.position)
        } else {
            last.position
        };
        self.last_written = self.last_written.max(last.position);
        match self.read_back(session, self.floor, last.position).await {
            Ok(entries) => {
                let mut shown = None;
                for entry in entries {
                    if last.takes_back && entry.position == last.position {
                        shown = Some(entry.row.clone());
                    }
                    self.arrive(entry, out);
                }
                self.unsettled = last.takes_back.then_some((last.position, shown));
                self.unread = None;
                self.floor = self.floor.max(settled);
                self.written.retain(|position, _| *position > settled);
            }
            // The next write reads from the same place, and the turn's end once more.
            Err(error) => {
                tracing::warn!("failed to read back what was just written: {error}");
                self.unread = Some(last.position);
            }
        }
    }

    /// The history entries after `after`, up to `through`, the last position reported: what is
    /// above it was written after the report and is the next report's.
    async fn read_back(
        &self,
        session: Uuid,
        mut after: RowPosition,
        through: RowPosition,
    ) -> Result<Vec<Recorded>> {
        let mut entries = Vec::new();
        loop {
            let page = history(
                &self.store,
                session,
                HistoryEdge::After(after),
                READ_BACK_ENTRIES,
            )
            .await?;
            let Some(last) = page.entries.last().map(|entry| entry.position) else {
                return Ok(entries);
            };
            entries.extend(
                page.entries
                    .into_iter()
                    .filter(|entry| entry.position <= through),
            );
            if !page.more || last >= through {
                return Ok(entries);
            }
            after = last;
        }
    }

    /// An entry read back: published once, or for a trailing empty repair whose meaning a later
    /// row changed, said again as `HistoryChanged` when it was published as something else.
    fn arrive(&mut self, entry: Recorded, out: &mut Vec<Taken>) {
        if let Some((position, shown)) = self
            .unsettled
            .take_if(|(position, _)| *position == entry.position)
        {
            match shown {
                // Shown before as something else: what an earlier event said of it changed.
                Some(row) if row != entry.row => {
                    out.push(Taken::publish(Event::HistoryChanged {
                        position,
                        because: HistoryChange::Resettled,
                    }));
                }
                Some(_) => {}
                None => self.publish(entry, out),
            }
            return;
        }
        if entry.position <= self.published_through {
            return;
        }
        self.publish(entry, out);
    }

    /// Publish `entry`, with what it was paired with, and with `HistoryChanged` behind it when it
    /// changes what earlier rows mean. The tasks a report in it names were told by the session as
    /// the write that carried the row delivered them, ahead of the row.
    fn publish(&mut self, entry: Recorded, out: &mut Vec<Taken>) {
        self.published_through = self.published_through.max(entry.position);
        let preview = self
            .written
            .get(&entry.position)
            .and_then(|row| row.preview.clone());
        let changed = match entry.row {
            Row::Rewind { .. } => Some(HistoryChange::Rewound),
            Row::Compaction { .. } => Some(HistoryChange::Compacted),
            Row::Message { .. } | Row::CompactionFailed { .. } | Row::Join { .. } => None,
        };
        let position = entry.position;
        let row = Taken::publish(Event::Recorded(Recorded { preview, ..entry }));
        out.push(row);
        if let Some(because) = changed {
            out.push(Taken::publish(Event::HistoryChanged { position, because }));
        }
    }
}

/// Publish what is told of each item an engine's write changed, as the write answered it
/// ([`InboxChange::when_its_state_changed`]).
fn changed(items: Vec<ChangedItem>, out: &mut Vec<Taken>) {
    out.extend(
        items
            .into_iter()
            .filter_map(InboxChange::when_its_state_changed)
            .map(|change| Taken::publish(Event::Inbox(change))),
    );
}

/// Hand the session each task a write of the conversation delivered, as the write answered it,
/// ahead of the rows that carry its report.
fn delivered(tasks: Vec<BackgroundTask>, out: &mut Vec<Taken>) {
    out.extend(tasks.into_iter().map(|task| Taken::Task(Box::new(task))));
}

/// Where a log read for the first time is settled, its last row, and whether that is an empty
/// repair, whose meaning the next row can change: then the log is settled below it.
async fn settled_end(store: &Store, session: Uuid) -> Result<(RowPosition, RowPosition, bool)> {
    let page = store.log_page_before(session, None, 2).await?;
    let mut rows = page.iter().rev();
    let Some(last) = rows.next() else {
        return Ok((RowPosition(0), RowPosition(0), false));
    };
    let takes_back =
        matches!(&last.event, LogEvent::Repair { messages, .. } if messages.is_empty());
    let floor = if takes_back {
        rows.next().map_or(0, |row| row.id)
    } else {
        last.id
    };
    Ok((RowPosition(floor), RowPosition(last.id), takes_back))
}

#[cfg(test)]
mod tests;
