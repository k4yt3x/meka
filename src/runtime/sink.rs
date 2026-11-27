//! The session's sink: what the engine does in a session, as it does it, turned into what the
//! session tells its observers.
//!
//! Only what takes time has parts: a reply's blocks as they stream, and a tool call's result while
//! the call runs. Every other message is published as its row, read back from the write that made
//! it, and nothing ahead of it.
//!
//! Two sides, because a turn runs on a task of its own and only the session's task publishes. The
//! turn's side is the [`Sink`]: the `Frontend` the engine emits to and the `Journal` it writes
//! through. It translates and sends, over one bounded channel, in the order the engine acts, and
//! neither publishes, reads history nor waits for anyone but the session's side. The session's side
//! is the [`Intake`], which the session's task owns: it takes what the channel carries, reads each
//! write back through [`history`], and answers what to publish, in the order to publish it.

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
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
    frontend::{
        Delegation, ElicitationPrompt, ElicitationResponse, Frontend, FrontendEvent,
        PermissionOutcome, PermissionRequest,
    },
    fs::FileLock,
    permission::Permission,
    stats::TokenUsage,
    task::BackgroundTask,
    turn::{TurnEnding, TurnSource},
};
use meka_store::{CreatedSession, RecordedEvent, Store, TurnSweep, inbox::ChangedItem};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::{
    arrivals::{PutBack, Take},
    event::{
        CheckpointCall, CompactionEvent, Event, HistoryChange, InboxChange, LiveExtras, MessageRef,
        Notice, NoticeKind, PartDelta, PartEvent, PartKind, PartRef, Preview, Recorded, Row,
        RowPosition,
    },
    history::{HistoryEdge, history},
    prompt::{Ask, Asks},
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
/// goes at once; what arrives within this of the last event sent is held, and goes with the next
/// chunk that arrives after it or just ahead of the call's result. A chatty command writes
/// thousands of small chunks a second, and an event each would fill an observer's queue and push
/// out of it the numbered events it holds.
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
    /// Outcomes a turn claimed, put back.
    PutBack(Box<PutBack>),
    /// What the engine asks of the session's background runs, behind what it said before.
    Run(Box<RunRequest>),
}

impl Report {
    fn event(event: Event) -> Self {
        Self::Event(Box::new(event))
    }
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
    TurnOpened {
        permission: Permission,
    },
    TurnFinished,
    TurnEnded {
        turn_id: Uuid,
        ending: TurnEnding,
    },
    TokenUsage(TokenUsage),
    PromptWithdrawn,
    /// A turn's row was written, a compaction's run between turns included: what its start says.
    TurnRowOpened {
        turn_id: Uuid,
        source: TurnSource,
        permission: Permission,
        started_at: DateTime<Utc>,
    },
    /// A turn's row was closed.
    TurnRowClosed {
        turn_id: Uuid,
        ending: TurnEnding,
    },
}

/// One write of the conversation: its rows, in the order written, and the inbox items it changed
/// with them, each as the write answered it.
#[derive(Debug)]
pub(crate) struct Written {
    session: Uuid,
    rows: Vec<WrittenRow>,
    items: Vec<ChangedItem>,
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
    journal: StoreJournal,
    store: Store,
    /// The write order: held across each write the store answers with the inbox items it changed
    /// (every save of a row the journal makes but a compaction's, a rewind, a delivery, a stamp, a
    /// reset), whether or not it names an item, and the send of its report, so the session's own
    /// change of an item, which takes it too, is told before or after the write's and never
    /// between the two.
    order: Arc<tokio::sync::Mutex<()>>,
    asks: Arc<dyn Asks>,
    /// Whether an observer attached is shown reasoning as it streams, which only the session's
    /// task writes.
    shows_reasoning: Arc<AtomicBool>,
    /// Held across a translation and its sends, so the channel carries what the engine did in the
    /// order it did it, whichever task emitted.
    side: tokio::sync::Mutex<TurnSide>,
    /// What the next write made under the write order waits for between its write and its send.
    #[cfg(test)]
    wait: std::sync::Mutex<Option<futures::future::BoxFuture<'static, ()>>>,
    /// Who is handed each event the engine emits, as it emits it, ahead of its translation.
    #[cfg(test)]
    tap: std::sync::Mutex<Option<FrontendTap>>,
}

/// What a test hands the events the engine emits to, in the order the sink takes them: how the
/// screen's drawing from the engine's events is held equal to its drawing from the runtime's.
#[cfg(test)]
pub(crate) type FrontendTap = Arc<dyn Fn(&FrontendEvent) + Send + Sync>;

struct TurnSide {
    reports: mpsc::Sender<Report>,
    drafts: Drafts,
}

impl Sink {
    /// A sink writing onto `store`, and the end of its channel the session's side reads.
    pub(crate) fn new(
        store: Store,
        asks: Arc<dyn Asks>,
        shows_reasoning: Arc<AtomicBool>,
    ) -> (Arc<Self>, mpsc::Receiver<Report>) {
        let (reports, received) = Self::channel();
        (Self::on(store, reports, asks, shows_reasoning), received)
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
        asks: Arc<dyn Asks>,
        shows_reasoning: Arc<AtomicBool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            journal: StoreJournal::new(store.clone()),
            store,
            order: Arc::default(),
            asks,
            shows_reasoning,
            side: tokio::sync::Mutex::new(TurnSide {
                reports,
                drafts: Drafts::default(),
            }),
            #[cfg(test)]
            wait: std::sync::Mutex::new(None),
            #[cfg(test)]
            tap: std::sync::Mutex::new(None),
        })
    }

    /// Hand each event the engine emits from now on to `tap`, as it is emitted.
    #[cfg(test)]
    pub(crate) fn tap_for_test(&self, tap: FrontendTap) {
        *meka_base::sync::lock(&self.tap) = Some(tap);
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
    async fn in_order<Written>(
        &self,
        write: impl Future<Output = Result<(Written, Vec<ChangedItem>)>>,
        report: impl FnOnce(&mut Drafts, &Written, Vec<ChangedItem>) -> Option<Report>,
    ) -> Result<Written> {
        let _order = self.order.lock().await;
        let (written, items) = write.await?;
        #[cfg(test)]
        {
            let wait = meka_base::sync::lock(&self.wait).take();
            if let Some(wait) = wait {
                wait.await;
            }
        }
        self.send(|drafts| report(drafts, &written, items).into_iter().collect())
            .await;
        Ok(written)
    }

    /// Have the next write made under the write order wait for `wait` between its write and its
    /// send.
    #[cfg(test)]
    pub(crate) fn wait_before_send_for_test(&self, wait: futures::future::BoxFuture<'static, ()>) {
        *meka_base::sync::lock(&self.wait) = Some(wait);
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
impl Frontend for Sink {
    async fn emit(&self, event: FrontendEvent) {
        self.send(|drafts| {
            #[cfg(test)]
            if let Some(tap) = meka_base::sync::lock(&self.tap).as_ref() {
                tap(&event);
            }
            drafts.translate(event, tokio::time::Instant::now())
        })
        .await;
    }

    async fn request_permission(&self, request: PermissionRequest) -> PermissionOutcome {
        self.asks.approve(request).await
    }

    fn elicitation_timeout(&self) -> std::time::Duration {
        self.asks.elicitation_timeout()
    }

    async fn delegate_fs_read(
        &self,
        path: &Path,
        line: Option<u32>,
        limit: Option<u32>,
    ) -> Delegation<String> {
        self.asks.read_file(path, line, limit).await
    }

    async fn delegate_fs_write(&self, path: &Path, content: &str) -> Delegation<()> {
        self.asks.write_file(path, content).await
    }

    fn accepts_fs_writes(&self) -> bool {
        self.asks.writes_files()
    }

    fn retains_reasoning(&self) -> bool {
        self.shows_reasoning.load(Ordering::SeqCst)
    }

    async fn handle_elicitation(&self, prompt: ElicitationPrompt) -> ElicitationResponse {
        self.asks.elicit(prompt).await
    }

    fn prompts_reach(&self) -> Option<Uuid> {
        self.asks.prompts_reach()
    }
}

#[async_trait]
impl Journal for Sink {
    async fn ensure_session(
        &self,
        row: NewSessionRow,
    ) -> Result<(CreatedSession, std::result::Result<FileLock, MekaError>)> {
        let created = self.journal.ensure_session(row).await?;
        let session = created.0.id;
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
        let ending = ending.clone();
        self.send(|drafts| {
            if drafts.turn == Some(turn_id) {
                drafts.turn = None;
            }
            vec![Report::Fact(EngineFact::TurnRowClosed { turn_id, ending })]
        })
        .await;
        Ok(())
    }

    async fn save_event(
        &self,
        session_id: Uuid,
        event: &LogEvent,
        marking: &[Uuid],
        turn: Option<Uuid>,
    ) -> Result<i64> {
        let saved = self
            .store
            .save_event_marking_inbox(session_id, event, marking, turn);
        self.in_order(saved, |drafts, position, items| {
            Some(drafts.wrote(session_id, &[(event, false)], &[*position], items))
        })
        .await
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
        turn: Option<Uuid>,
    ) -> Result<Vec<i64>> {
        let written: Vec<LogEvent> = events.iter().map(|event| event.event.clone()).collect();
        let saved = self
            .store
            .save_events_atomic_marking_inbox(session_id, events, marking, turn);
        self.in_order(saved, |drafts, positions, items| {
            let rows: Vec<(&LogEvent, bool)> = written.iter().map(|event| (event, false)).collect();
            Some(drafts.wrote(session_id, &rows, positions, items))
        })
        .await
    }

    async fn save_compaction(
        &self,
        session_id: Uuid,
        boundary: &LogEvent,
        kept: &[Message],
        turn: Option<Uuid>,
    ) -> Result<Vec<i64>> {
        let positions = self
            .journal
            .save_compaction(session_id, boundary, kept, turn)
            .await?;
        let copies: Vec<LogEvent> = kept
            .iter()
            .map(|message| LogEvent::Append(message.clone()))
            .collect();
        self.send(|drafts| {
            let rows: Vec<(&LogEvent, bool)> = std::iter::once((boundary, false))
                .chain(copies.iter().map(|copy| (copy, true)))
                .collect();
            vec![drafts.wrote(session_id, &rows, &positions, Vec::new())]
        })
        .await;
        Ok(positions)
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
    /// The compaction in progress, by the id its events carry.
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
    /// when it arrived.
    fn translate(&mut self, event: FrontendEvent, now: tokio::time::Instant) -> Vec<Report> {
        let mut out = Vec::new();
        match event {
            FrontendEvent::SessionStarted { id } => {
                out.push(Report::Fact(EngineFact::SessionStarted { id }));
            }
            FrontendEvent::TurnStarted { turn_id } => {
                self.begin_turn(turn_id);
                out.push(Report::Fact(EngineFact::TurnStarted { turn_id }));
            }
            FrontendEvent::TurnOpened { permission } => {
                out.push(Report::Fact(EngineFact::TurnOpened { permission }));
            }
            FrontendEvent::TurnEnded { turn_id, ending } => {
                self.end_reply();
                out.push(Report::Fact(EngineFact::TurnEnded { turn_id, ending }));
            }
            FrontendEvent::TurnFinished => out.push(Report::Fact(EngineFact::TurnFinished)),
            FrontendEvent::PromptWithdrawn => out.push(Report::Fact(EngineFact::PromptWithdrawn)),
            FrontendEvent::TokenUsage(usage) => {
                out.push(Report::Fact(EngineFact::TokenUsage(usage)));
            }
            // A user-role message does not stream: its row is written as it enters the
            // conversation, and is what announces it, with the tasks it reports and the items it
            // carries ahead of it.
            FrontendEvent::MessageAppended { .. }
            | FrontendEvent::InboxAppended { .. }
            | FrontendEvent::BackgroundReported { .. }
            | FrontendEvent::Nudged { .. } => {}
            // The write that made it reported what it changed: the journal's of a delivery, the
            // schedules port's of a withdrawal.
            FrontendEvent::InboxDelivered { .. } | FrontendEvent::InboxWithdrawn { .. } => {}
            FrontendEvent::AssistantTextDelta(text) => {
                let part = self.streaming_part(Streaming::Text, &mut out);
                out.push(part_event(PartEvent::Delta {
                    part,
                    delta: PartDelta::Text(text),
                }));
            }
            FrontendEvent::ThinkingProgress { estimated_tokens } => {
                let part = self.streaming_part(Streaming::Reasoning, &mut out);
                out.push(part_event(PartEvent::Delta {
                    part,
                    delta: PartDelta::ReasoningEstimate(estimated_tokens),
                }));
            }
            FrontendEvent::ThinkingDelta(text) => {
                let part = self.streaming_part(Streaming::Reasoning, &mut out);
                out.push(part_event(PartEvent::Delta {
                    part,
                    delta: PartDelta::Reasoning(text),
                }));
            }
            FrontendEvent::ThinkingBlock { content } => {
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
            FrontendEvent::ThinkingEnded => {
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
            FrontendEvent::RedactedThinking => {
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
            FrontendEvent::ToolCallComposing { id, name } => {
                self.streaming = None;
                let part = self.next_reply_part();
                self.calls.insert(id.clone(), (part, None));
                out.push(part_event(PartEvent::Started {
                    part,
                    kind: PartKind::ToolUse { call: id, name },
                }));
            }
            FrontendEvent::ToolCallStarted {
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
            FrontendEvent::ToolCallDropped { id, started: _ } => {
                self.output.remove(&id);
                if let Some((part, result)) = self.calls.remove(&id) {
                    out.push(part_event(PartEvent::Dropped { part }));
                    if let Some(part) = result {
                        out.push(part_event(PartEvent::Dropped { part }));
                    }
                }
            }
            FrontendEvent::ToolCallOutputDelta { id, chunk } => {
                if let Some(part) = self.result_of(&id) {
                    let output = self.output.entry(id).or_default();
                    output.held.push_str(&chunk);
                    let held = output
                        .sent_at
                        .is_some_and(|sent| now.duration_since(sent) < OUTPUT_INTERVAL);
                    if !held {
                        output.sent_at = Some(now);
                        out.push(part_event(PartEvent::Delta {
                            part,
                            delta: PartDelta::Output(std::mem::take(&mut output.held)),
                        }));
                    }
                }
            }
            FrontendEvent::McpProgress(progress) => {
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
            FrontendEvent::SubAgentActivity {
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
            FrontendEvent::ToolCallCompleted {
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
            FrontendEvent::ReplyStopped { .. } | FrontendEvent::NoAnswer => {}
            FrontendEvent::ChecklistUpdated { items } => {
                out.push(Report::event(Event::Checklist(items)));
            }
            FrontendEvent::ContextMeasured { used, window } => {
                out.push(Report::event(Event::Context {
                    used,
                    window: (window > 0).then_some(window),
                }));
            }
            FrontendEvent::Notice(notice) => {
                let kind = match notice.redaction {
                    Some(redaction) => NoticeKind::Redaction(redaction),
                    None => match notice.kind {
                        meka_base::frontend::NoticeKind::Advisory => NoticeKind::Advisory,
                        meka_base::frontend::NoticeKind::StageDirection => {
                            NoticeKind::StageDirection
                        }
                    },
                };
                out.push(Report::event(Event::Notice(Notice {
                    level: notice.level,
                    text: notice.text,
                    kind,
                })));
            }
            FrontendEvent::CompactionStarted { id, trigger } => {
                self.compaction = Some(id.clone());
                out.push(Report::event(Event::Compaction(CompactionEvent::Started {
                    id,
                    trigger,
                })));
            }
            FrontendEvent::CheckpointCallCompleted {
                id,
                name,
                input,
                content,
                is_error,
                display,
            } => {
                let compaction = self.compaction.clone().unwrap_or_else(|| id.clone());
                out.push(Report::event(Event::Compaction(CompactionEvent::Call {
                    id: compaction,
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
            FrontendEvent::Compacted { .. } | FrontendEvent::CompactionFailed { .. } => {
                self.compaction = None;
            }
        }
        out
    }

    /// The part of the result of call `id`, while its call can still be shown.
    fn result_of(&self, id: &str) -> Option<PartRef> {
        self.calls.get(id).and_then(|(_, result)| *result)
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
                    LogEvent::CompactBoundary { .. } | LogEvent::CompactionFailed(_) => {
                        self.compaction.clone().map(Preview::Compaction)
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
/// what arrives for it (a take, a claim, a put-back), or a request of its runs.
#[derive(Debug)]
pub(crate) enum Taken {
    Publish(Box<Event>),
    Fact(EngineFact),
    Ask(Box<Ask>),
    Take(Box<Take>),
    Claim(oneshot::Sender<Vec<BackgroundTask>>),
    PutBack(Box<PutBack>),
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
            Report::PutBack(put) => out.push(Taken::PutBack(put)),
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
                | Taken::PutBack(_)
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
        } = written;
        self.session = Some(session);
        changed(items, out);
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
    /// it claimed them, before the turn could write the row.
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

/// Where a log read for the first time is settled, its last row, and whether that is an empty
/// repair, whose meaning the next row can change: then the log is settled below it.
async fn settled_end(store: &Store, session: Uuid) -> Result<(RowPosition, RowPosition, bool)> {
    let page = store.log_page_before(session, None, 2).await?;
    let mut rows = page.rows.iter().rev();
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
