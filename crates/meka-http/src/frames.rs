//! What `meka serve` sends a client, translated from the runtime's events: the frames of a
//! session's feed and of a turn's stream ([`Reader`]), the answer of a held JSON turn
//! ([`HeldAnswer`]), the server feed's frames ([`ServerFeed`]) and the webhooks' deliveries
//! ([`Webhooks`]). Pure: what a translator is handed decides what it gives back, and a frame's id
//! is the id of the event it was made from.

use std::collections::{HashMap, HashSet};

use meka_base::{
    conversation::{ContentBlock, Role, StopReason},
    error::{MekaError, RecordedFailure},
    inbox::{InboxOrigin, InboxState},
    ports::{ElicitationKind, NoticeView, ToolOutputMetadata},
    turn::{CancelReason, TurnRecord, TurnSource, TurnStatus, TurnUsage},
};
use meka_runtime::{
    catalog::Listed,
    event::{
        Answer, ApprovalAnswer, Asked, ChildEvent, CompactionEvent, Event, EventId, InboxChange,
        LiveExtras, Notice, NoticeKind, OpenedOn, PartDelta, PartEvent, PartKind, PartRef, Preview,
        Prompt, PromptEvent, PromptId, PromptKind, PromptOutcome, Published, ReadFrom, Recorded,
        Row, SessionState, Snapshot, TurnClosing, TurnEvent, TurnOpening, Unanswerable, Unasked,
        Withdrawal, Work,
    },
    process::ItemErrorText,
    stream::{ProcessEvent, Sharing},
    view::{CompactionView, SessionView, TurnView},
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    errors::{ErrorKind, ProblemDetail, api_wording, log_failure, status_of},
    feed::Gap,
    messages::{message_body, recorded_history_item, tool_result_views},
    sessions::SessionResponse,
    sse::{ChangeView, ContextCompacted, ProgressView, SseEvent, SseEventType},
    turn::{TurnResponse, UsageView},
    webhook::WebhookEvent,
};

/// What a translator gives back for an event: a frame to send, or a session's record due on the
/// wire, whose body is read.
#[derive(Debug, Clone)]
pub(crate) enum Out {
    Frame(SseEvent),
    RecordDue(RecordDue),
}

/// `session.created` or `session.updated`: the event says that a session's record changed, and the
/// record is read (`Catalog::show`) to say what it is now, as `GET /v1/sessions/{id}` answers,
/// since what only the process holding the session adds to the row is on no event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordDue {
    pub(crate) session: Uuid,
    pub(crate) event_type: SseEventType,
    pub(crate) id: Option<u64>,
    /// Whether a turn runs on the session, when the event says so: a sub-agent's run starting or
    /// ending, which a read made after the event may not show yet.
    pub(crate) turn_in_flight: Option<bool>,
    /// The session and the turn in flight a session's own feed names each of its frames by; none
    /// on the server feed, where the record names its session.
    stamp: Option<(Uuid, Option<Uuid>)>,
}

impl RecordDue {
    /// The frame, with the record as `listed` says it; none for a session whose row is not written.
    pub(crate) fn frame(&self, listed: &Listed) -> Option<SseEvent> {
        let mut data = json_of(
            session_response(listed, self.turn_in_flight)?,
            "a session's record",
        );
        if let Some((session, turn)) = self.stamp {
            stamp(&mut data, session, turn);
        }
        Some(SseEvent {
            id: self.id,
            event_type: self.event_type,
            data,
        })
    }
}

/// A session's record as `GET /v1/sessions/{id}` answers for it, from what `Catalog::show` read:
/// the row, under what only the process holding the session adds when it is resident here. A
/// sub-agent's session is its parent's to hold, so it adds none of that but whether it is at work,
/// which `turn_in_flight` says instead when the caller knows better. None while the row is not
/// written.
pub(crate) fn session_response(
    listed: &Listed,
    turn_in_flight: Option<bool>,
) -> Option<SessionResponse> {
    let row = listed.record.row.as_ref()?;
    let mut session = SessionView::new(row, api_wording);
    let at_work = listed.live.as_ref().is_some_and(|live| {
        matches!(
            live.state,
            SessionState::Busy(Work::Turn { .. } | Work::Compaction)
        )
    });
    let held = listed.live.as_ref().filter(|_| row.parent_id.is_none());
    if held.is_some() {
        let settings = &listed.record.settings;
        session.permission = Some(settings.level);
        session.approvals = settings.approvals;
        session.working_directory = Some(settings.directory.clone());
    }
    Some(SessionResponse {
        session,
        capabilities: meka_runtime::process::recorded_answers(Some(row)).into(),
        turn_in_flight: turn_in_flight.unwrap_or(at_work),
        inbox_pending: held.and(listed.inbox_pending),
        requests_pending: held.map(|live| u64::try_from(live.prompts_open).unwrap_or(u64::MAX)),
        checklist: held.map(|live| live.checklist.clone()),
    })
}

/// How the process states an error on an inbox item it puts off or gives up on: the problem a
/// webhook is sent, as JSON, which the inbox listing shows as the item's `last_error`.
pub(crate) fn item_error_text(relay_provider_errors: bool) -> ItemErrorText {
    std::sync::Arc::new(move |error: &MekaError| {
        event_errors(error, relay_provider_errors).1.to_string()
    })
}

/// The `request_id` a prompt is answered by on `POST /v1/sessions/{id}/responses/{request_id}`.
pub(crate) fn request_id(prompt: PromptId) -> String {
    format!("req_{}", prompt.0)
}

/// The prompt a `request_id` names, when it names one.
pub(crate) fn prompt_of(request_id: &str) -> Option<PromptId> {
    let id = request_id.strip_prefix("req_")?;
    Uuid::parse_str(id).ok().map(PromptId)
}

// A reader's frames.

/// What a reader of a session's events is: whose, what it may be shown, and where it reads from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReaderTerms {
    /// The session whose events it reads.
    pub(crate) session: Uuid,
    /// Where its observer reads from, as it attached.
    pub(crate) reads_from: ReadFrom,
    /// Whether it is shown reasoning: the session's `supports_reasoning_stream`.
    pub(crate) reasoning: bool,
    /// Whether a failure's problem relays the provider's own text: `[serve]
    /// relay_provider_errors`.
    pub(crate) relay_provider_errors: bool,
    /// Whether the session is a sub-agent's, whose turns end in the shape its row records.
    pub(crate) sub_agent: bool,
    /// Whether the session keeps no events for a reader that comes back (`[serve]
    /// stream_replay_events = 0`), so that nothing follows a snapshot but what is published after
    /// it.
    pub(crate) ring_holds_nothing: bool,
}

/// A frame the snapshot may owe a reader, which the first event after the snapshot decides.
#[derive(Debug)]
struct Owed {
    /// The event it stands for.
    id: EventId,
    frame: SseEvent,
    /// The turn's opening, which goes ahead of a `feed.gap`; else the last turn's end, behind it.
    opening: bool,
}

/// Where a reader is between its snapshot and what is published after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Handed its snapshot and nothing since.
    Attached,
    /// Told a gap it cannot count: its position was none of this session's, so it is handed the
    /// whole ring, whose first event says where the ring begins.
    GapUncounted,
    /// Past the snapshot: what it owed is settled.
    Live,
}

/// One reader's translator, which it owns for as long as it reads: handed the `Attached` snapshot
/// and then each event, it gives back the frames to send. It joins a reader to the turn in flight:
/// told the turn has started, as resumed; then the prompts still open that it has not been
/// handed; then its opening message, or, with no turn in flight, the last turn's end, when the
/// reader has not had it and what is replayed to it does not hold it; then a `feed.gap` when its
/// position is lost; then the replay. A reader attached again after the last event it was handed
/// is replayed everything since, and told none of that unless a gap says it lost some of it.
#[derive(Debug)]
pub(crate) struct Reader {
    terms: ReaderTerms,
    /// The turn in flight, from its start, or the snapshot, to its end: whether a reader attached
    /// again follows the turn it was told started, and the turn a stream that closes before its
    /// end is told failed detached.
    turn: Option<TurnOpening>,
    /// The turn the event being translated was said in, which names a frame that names none of
    /// its own.
    said_in: Option<Uuid>,
    /// A call's id by its parts, its use and its result, for the deltas and the result that name
    /// it by the part.
    calls: HashMap<PartRef, String>,
    /// The prompts open as the reader attached: a prompt's opening replayed to it is sent only
    /// while the prompt is open.
    open_at_attach: HashSet<PromptId>,
    /// The prompts whose opening it was handed and whose close it was not: an opening replayed
    /// after it is not handed again.
    told_prompts: HashSet<PromptId>,
    /// The prompts open at its snapshot that it was not handed, which a reader whose position the
    /// replay may not reach is handed: one with no position at once, one resuming with its gap.
    prompts_owed: Vec<Prompt>,
    /// The turn in flight's start, as resumed, owed to a reader attached again after its last
    /// event while a turn it was not told of runs: its replay holds the turn's own start unless a
    /// gap says it lost it.
    start_owed: Option<SseEvent>,
    /// The last event its snapshot names: what came at or before it is replayed.
    replayed_through: Option<EventId>,
    phase: Phase,
    owed: Option<Owed>,
    /// A `feed.gap` held for the one event that decides whether the opening goes ahead of it.
    held_gap: Option<SseEvent>,
    /// How many events it lost by falling behind since its snapshot, when it did: a turn stopped
    /// for its lag ends on its stream as the failure that says so.
    lagged: Option<u64>,
    /// The lag a held turn's stream attaching again to be caught up keeps past its next snapshot.
    lag_carried: Option<u64>,
    /// The turn a lag counts against: the one in flight as it was told, or the one a held stream
    /// caught up holds. Another turn's start lets it go.
    lag_turn: Option<Uuid>,
    /// A `Join` was told: the message that follows it is the opening joined to what arrived, whose
    /// blocks the opening was announced with.
    joining: bool,
    /// Whether it has been handed a snapshot before: another is a reattach after its last event.
    attached: bool,
    /// The last numbered event it was handed, where it reads from again after falling behind.
    last_event: Option<EventId>,
}

impl Reader {
    /// A reader's translator under `terms`, before its snapshot.
    pub(crate) fn new(terms: ReaderTerms) -> Self {
        Self {
            terms,
            turn: None,
            said_in: None,
            calls: HashMap::new(),
            open_at_attach: HashSet::new(),
            told_prompts: HashSet::new(),
            prompts_owed: Vec::new(),
            start_owed: None,
            replayed_through: None,
            phase: Phase::Live,
            owed: None,
            held_gap: None,
            lagged: None,
            lag_carried: None,
            lag_turn: None,
            joining: false,
            attached: false,
            last_event: None,
        }
    }

    /// The last numbered event handed over, which a reader that fell behind attaches again after.
    pub(crate) fn last_event(&self) -> Option<EventId> {
        self.last_event
    }

    /// Read from `from` at the next snapshot: a reader attaching again after its last event.
    pub(crate) fn reads_again(&mut self, from: ReadFrom) {
        self.terms.reads_from = from;
    }

    /// [`Self::reads_again`], for the stream of the held turn `turn` caught up after losing
    /// `missed` events: the lag is kept past the snapshot and the turn's start replayed after it,
    /// so a turn the runtime stopped for it still ends on this stream as the failure that says so.
    pub(crate) fn catches_up(&mut self, from: ReadFrom, missed: Option<u64>, turn: Uuid) {
        self.reads_again(from);
        self.lag_carried = Some(missed.unwrap_or(0));
        self.lag_turn = Some(turn);
    }

    /// The frames `published` becomes for this reader, in order, the last of an event's own
    /// carrying the event's id.
    pub(crate) fn translate(&mut self, published: &Published) -> Vec<Out> {
        self.said_in = published.turn;
        let event = &*published.event;
        if published.id.is_some() {
            self.last_event = published.id;
        }
        match event {
            Event::Attached(snapshot) => return frames(self.attached(snapshot)),
            Event::Gap {
                missed,
                behind: false,
            } if self.phase == Phase::Attached => {
                return frames(self.gap_first(*missed));
            }
            _ => {}
        }
        let mut out = match self.phase {
            Phase::Live => Vec::new(),
            Phase::Attached | Phase::GapUncounted => frames(self.settle(published.id)),
        };
        let mut own = self.event_frames(published.id, event);
        if let Some(last) = own.last_mut() {
            let id = published.id.map(|id| id.0);
            match last {
                Out::Frame(frame) => frame.id = id,
                Out::RecordDue(due) => due.id = id,
            }
        }
        out.append(&mut own);
        out
    }

    /// Take the snapshot: what the reader is told at once, and what waits for the event after it.
    fn attached(&mut self, snapshot: &Snapshot) -> Vec<SseEvent> {
        let following = self
            .turn
            .as_ref()
            .map(|turn| turn.turn_id)
            .filter(|_| self.attached);
        let again = std::mem::replace(&mut self.attached, true);
        self.turn = snapshot.turn.as_ref().map(|turn| turn.opening.clone());
        self.replayed_through = Some(snapshot.event);
        self.open_at_attach = snapshot.prompts.iter().map(|prompt| prompt.id).collect();
        let open = &self.open_at_attach;
        self.told_prompts.retain(|prompt| open.contains(prompt));
        self.prompts_owed = snapshot
            .prompts
            .iter()
            .filter(|prompt| !self.told_prompts.contains(&prompt.id))
            .cloned()
            .collect();
        self.start_owed = None;
        if let Some(turn) = &snapshot.turn {
            for part in &turn.reply {
                if let PartEvent::Started { part, kind } = part
                    && let Some(call) = call_of(kind)
                {
                    self.calls.insert(*part, call);
                }
            }
        }
        self.owed = None;
        self.held_gap = None;
        self.lagged = self.lag_carried.take();
        if self.lagged.is_none() {
            self.lag_turn = None;
        }
        if self.terms.reads_from == ReadFrom::Now {
            self.phase = Phase::Live;
            self.prompts_owed.clear();
            return Vec::new();
        }
        self.phase = Phase::Attached;
        let mut told = Vec::new();
        if let Some(turn) = &snapshot.turn {
            if !again || following != Some(turn.opening.turn_id) {
                let start = self.said(
                    SseEventType::TurnStarted,
                    turn_started(&turn.opening, true),
                    Some(turn.opening.turn_id),
                );
                // Attached again after its last event, it is replayed what followed.
                if again && matches!(self.terms.reads_from, ReadFrom::After(_)) {
                    self.start_owed = Some(start);
                } else {
                    told.push(start);
                }
            }
            if let Some(message) = &turn.message
                && let Row::Message { body, .. } = &message.event.row
            {
                let mut data = json_of(message_body(body), "a turn's opening");
                if let Some(fields) = data.as_object_mut() {
                    fields.insert("resumed".into(), Value::Bool(true));
                }
                self.owed = Some(Owed {
                    id: message.id,
                    frame: self.said(
                        SseEventType::MessageAppended,
                        data,
                        Some(turn.opening.turn_id),
                    ),
                    opening: true,
                });
            }
        } else if let Some(last) = &snapshot.last_turn {
            let mut frame = self.terminal(&last.event);
            frame.id = Some(last.id.0);
            self.owed = Some(Owed {
                id: last.id,
                frame,
                opening: false,
            });
        }
        // With no position, nothing says what it was handed.
        if self.terms.reads_from == ReadFrom::Held {
            told.extend(self.prompts_owed());
            if self.terms.ring_holds_nothing {
                told.extend(self.settle(None));
            }
        }
        told
    }

    /// The openings of the prompts its snapshot owes it, as it is handed them.
    fn prompts_owed(&mut self) -> Vec<SseEvent> {
        std::mem::take(&mut self.prompts_owed)
            .iter()
            .map(|prompt| self.opened(prompt))
            .collect()
    }

    /// The first event after the snapshot is a gap: the reader's position is lost. What it may
    /// have lost of the present, the turn's start and the prompts still open, goes first, since
    /// nothing after it may say so. Counted, the gap says where the replay begins, which settles
    /// what the snapshot owes; uncounted, the event after it does, and a turn's opening owed goes
    /// ahead of the gap's frame, held until then.
    fn gap_first(&mut self, missed: Option<u64>) -> Vec<SseEvent> {
        let mut told: Vec<SseEvent> = self.start_owed.take().into_iter().collect();
        told.extend(self.prompts_owed());
        let gap = Gap { dropped: missed }.event(Some(self.terms.session));
        let (Some(missed), ReadFrom::After(after)) = (missed, self.terms.reads_from) else {
            // Nothing is replayed behind the gap, and on an idle session nothing may follow it.
            if self.terms.ring_holds_nothing {
                self.phase = Phase::Live;
                told.extend(around_the_gap(self.owed.take(), Some(gap)));
                return told;
            }
            self.phase = Phase::GapUncounted;
            if self.owed.as_ref().is_some_and(|owed| owed.opening) {
                self.held_gap = Some(gap);
            } else {
                told.push(gap);
            }
            return told;
        };
        self.phase = Phase::Live;
        let held_from = after.0.saturating_add(missed).saturating_add(1);
        let lost = self
            .owed
            .take()
            .filter(|owed| owed.id.0 > after.0 && owed.id.0 < held_from);
        told.extend(around_the_gap(lost, Some(gap)));
        told
    }

    /// What the snapshot owes, settled by the first event after it, or after its uncounted gap,
    /// whose id is `first`: a reader resuming after an id with no gap was replayed everything
    /// after it; any other is handed the whole ring, which holds what is at or after the first
    /// event it replays, and nothing when what comes first was published after the snapshot.
    fn settle(&mut self, first: Option<EventId>) -> Vec<SseEvent> {
        let phase = std::mem::replace(&mut self.phase, Phase::Live);
        // Still owed, these were lost to no gap: the replay holds them, or the reader had them.
        self.start_owed = None;
        self.prompts_owed.clear();
        let replayed = first.filter(|first| {
            self.replayed_through
                .is_some_and(|through| *first <= through)
        });
        let owed = self.owed.take().filter(|owed| match phase {
            Phase::Attached if matches!(self.terms.reads_from, ReadFrom::After(_)) => false,
            _ => replayed.is_none_or(|first| first > owed.id),
        });
        around_the_gap(owed, self.held_gap.take())
    }

    /// The frames of one event after the snapshot, without their ids.
    fn event_frames(&mut self, id: Option<EventId>, event: &Event) -> Vec<Out> {
        match event {
            Event::Attached(_) => Vec::new(),
            Event::Turn(TurnEvent::Started(opening)) => {
                self.turn = Some(opening.clone());
                self.joining = false;
                // A lag before it was another span's: the turn it stopped has ended.
                if self.lag_turn != Some(opening.turn_id) {
                    self.lagged = None;
                    self.lag_turn = None;
                }
                frames(vec![self.said(
                    SseEventType::TurnStarted,
                    turn_started(opening, false),
                    Some(opening.turn_id),
                )])
            }
            Event::Turn(TurnEvent::Ended(closing)) => {
                let terminal = self.terminal(closing);
                if self
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.turn_id == closing.turn_id)
                {
                    self.turn = None;
                }
                self.joining = false;
                frames(vec![terminal])
            }
            Event::Part(part) => frames(self.part(part)),
            Event::Recorded(recorded) => frames(self.recorded(recorded)),
            Event::Compaction(CompactionEvent::Started { id, trigger }) => frames(vec![self.said(
                SseEventType::ContextCompacting,
                json!({ "compaction_id": id, "trigger": trigger.name() }),
                None,
            )]),
            // Told as its row would be: the store refused the row.
            Event::Compaction(CompactionEvent::Failed {
                id,
                trigger,
                error,
                interrupted,
            }) => frames(vec![self.said(
                SseEventType::ContextCompactionFailed,
                json!({
                    "compaction_id": id,
                    "trigger": trigger.name(),
                    "error": error.sentence(api_wording),
                    "interrupted": interrupted,
                }),
                None,
            )]),
            Event::Inbox(change) => frames(
                inbox_said(change, self.terms.relay_provider_errors)
                    .map(|said| self.said(said.event_type, said.frame, None))
                    .into_iter()
                    .collect(),
            ),
            Event::Session(record) => match record.row.as_ref() {
                Some(row) => vec![Out::RecordDue(RecordDue {
                    session: row.id,
                    event_type: SseEventType::SessionUpdated,
                    id: None,
                    turn_in_flight: None,
                    stamp: Some((self.terms.session, self.said_in)),
                })],
                None => Vec::new(),
            },
            Event::Checklist(items) => frames(vec![self.said(
                SseEventType::ChecklistUpdated,
                json!({ "items": items }),
                None,
            )]),
            Event::Context { used, window } => {
                let mut data = Map::from_iter([("used".into(), json!(used))]);
                if let Some(window) = window.filter(|window| *window > 0) {
                    data.insert("window".into(), json!(window));
                }
                frames(vec![self.said(
                    SseEventType::ContextMeasured,
                    Value::Object(data),
                    None,
                )])
            }
            Event::Prompt(prompt) => frames(self.prompt(id, prompt)),
            Event::Notice(notice) => frames(vec![self.said(
                SseEventType::Notice,
                json_of(notice_view(notice), "a notice"),
                None,
            )]),
            Event::Gap { missed, .. } => {
                self.lagged = Some(missed.unwrap_or(0));
                self.lag_turn = self.turn.as_ref().map(|turn| turn.turn_id);
                frames(vec![
                    Gap { dropped: *missed }.event(Some(self.terms.session)),
                ])
            }
            Event::Closed => self
                .turn
                .take()
                .map(|turn| Out::Frame(detached(turn.turn_id, self.terms.session)))
                .into_iter()
                .collect(),
            Event::Compaction(CompactionEvent::Call { .. })
            | Event::Task(_)
            | Event::Child(_)
            | Event::HistoryChanged { .. } => Vec::new(),
        }
    }

    /// A part of a message as it is written: a reply's text, its reasoning when the reader is
    /// shown it, a call composed, run and answered.
    fn part(&mut self, part: &PartEvent) -> Vec<SseEvent> {
        let own = |reference: &PartRef| reference.turn_id;
        match part {
            PartEvent::Started { part, kind } => {
                if let Some(call) = call_of(kind) {
                    self.calls.insert(*part, call);
                }
                match kind {
                    PartKind::ToolUse { call, name } => vec![self.said(
                        SseEventType::ToolCallComposing,
                        json!({ "id": call, "name": name }),
                        own(part),
                    )],
                    PartKind::Text | PartKind::Reasoning | PartKind::ToolResult { .. } => {
                        Vec::new()
                    }
                }
            }
            PartEvent::Delta { part, delta } => {
                let call = self.calls.get(part).cloned();
                let (event_type, data) = match (delta, call) {
                    (PartDelta::Text(text), _) => {
                        (SseEventType::AssistantTextDelta, json!({ "text": text }))
                    }
                    // Told to every reader: it says the model is thinking and shows none of it.
                    (PartDelta::ReasoningEstimate(estimated_tokens), _) => {
                        (SseEventType::ThinkingProgress, match estimated_tokens {
                            Some(estimated_tokens) => {
                                json!({ "estimated_tokens": estimated_tokens })
                            }
                            None => json!({}),
                        })
                    }
                    (PartDelta::Reasoning(text), _) if self.terms.reasoning => {
                        (SseEventType::ThinkingDelta, json!({ "text": text }))
                    }
                    (PartDelta::Output(chunk), Some(call)) => (
                        SseEventType::ToolCallOutputDelta,
                        json!({ "id": call, "chunk": chunk }),
                    ),
                    (
                        PartDelta::Progress {
                            progress,
                            total,
                            message,
                            ..
                        },
                        Some(call),
                    ) => (
                        SseEventType::ToolCallProgress,
                        json_of(
                            ProgressView {
                                id: call,
                                progress: *progress,
                                total: *total,
                                message: message.clone(),
                            },
                            "a call's progress",
                        ),
                    ),
                    _ => return Vec::new(),
                };
                vec![self.said(event_type, data, own(part))]
            }
            PartEvent::Completed { part, block, live } => {
                self.calls.remove(part);
                completed(block, live.as_ref(), self.terms.reasoning)
                    .map(|(event_type, data)| self.said(event_type, data, own(part)))
                    .into_iter()
                    .collect()
            }
            PartEvent::Dropped { part } => {
                self.calls.remove(part);
                Vec::new()
            }
        }
    }

    /// A row of the conversation once it is durable. A message the person or Meka put in the
    /// conversation is told whole as it enters it; what joins a message already told (a report
    /// at a round's end, what joined the opening) is told by what it reports; a reply was told by
    /// its parts.
    fn recorded(&mut self, recorded: &Recorded) -> Vec<SseEvent> {
        let own = recorded.written_in.or(recorded.turn_id);
        match &recorded.row {
            // A copy a compaction kept standing alone was told where it was said.
            Row::Message { body, .. }
                if body.role == Role::User && recorded.turn_id == recorded.written_in =>
            {
                let joined = std::mem::take(&mut self.joining);
                let nudge = body.content.iter().find_map(|block| match block {
                    ContentBlock::Nudge { kind, text } => Some((*kind, text.clone())),
                    _ => None,
                });
                let mut told = Vec::new();
                match &nudge {
                    Some((kind, text)) => told.push(self.said(
                        SseEventType::Nudged,
                        json!({ "kind": kind.name(), "text": text }),
                        own,
                    )),
                    None if recorded.preview.is_none() && !joined => told.push(self.said(
                        SseEventType::MessageAppended,
                        json_of(message_body(body), "a message"),
                        own,
                    )),
                    None => {}
                }
                if nudge.is_some() || recorded.preview.is_some() || joined {
                    for block in &body.content {
                        if let ContentBlock::BackgroundReport { task_ids, text } = block {
                            told.push(self.said(
                                SseEventType::BackgroundReported,
                                json!({ "task_ids": task_ids, "text": text }),
                                own,
                            ));
                        }
                    }
                }
                told
            }
            Row::Message { .. } => Vec::new(),
            Row::Compaction { record, generation } => match &recorded.preview {
                Some(Preview::Compaction(id)) => vec![self.said(
                    SseEventType::ContextCompacted,
                    json_of(
                        ContextCompacted {
                            compaction_id: id.clone(),
                            compaction: CompactionView::new(record, *generation),
                        },
                        "a compaction",
                    ),
                    own,
                )],
                // A live compaction's row names the events that led to it; a row read back from the
                // store, which no subscription hands over, names none.
                _ => Vec::new(),
            },
            Row::CompactionFailed {
                failure,
                interrupted,
            } => match &recorded.preview {
                Some(Preview::Compaction(id)) => {
                    // A compaction that was stopped records no error, and is told as stopped.
                    let error = failure
                        .error
                        .clone()
                        .unwrap_or_else(|| RecordedFailure::of(&MekaError::Interrupted));
                    vec![self.said(
                        SseEventType::ContextCompactionFailed,
                        json!({
                            "compaction_id": id,
                            "trigger": failure.trigger.name(),
                            "error": error.sentence(api_wording),
                            "interrupted": interrupted,
                        }),
                        own,
                    )]
                }
                _ => Vec::new(),
            },
            Row::Rewind { .. } => vec![self.said(
                SseEventType::ConversationRewound,
                json_of(recorded_history_item(recorded), "a rewind"),
                own,
            )],
            Row::Join { .. } => {
                self.joining = true;
                Vec::new()
            }
        }
    }

    /// A prompt opening, sent when it is told live or replayed while it is still open and the
    /// reader was not handed it, and closing.
    fn prompt(&mut self, id: Option<EventId>, prompt: &PromptEvent) -> Vec<SseEvent> {
        match prompt {
            PromptEvent::Opened(opened) => {
                let replayed =
                    id.is_some_and(|id| self.replayed_through.is_some_and(|through| id <= through));
                if replayed
                    && (!self.open_at_attach.contains(&opened.id)
                        || self.told_prompts.contains(&opened.id))
                {
                    return Vec::new();
                }
                vec![self.opened(opened)]
            }
            PromptEvent::Closed { id, outcome, asked } => {
                self.told_prompts.remove(id);
                let (event_type, data) = prompt_closed(*id, outcome, *asked);
                vec![self.said(event_type, data, None)]
            }
        }
    }

    /// The opening of `prompt`, which the reader is handed once.
    fn opened(&mut self, prompt: &Prompt) -> SseEvent {
        self.told_prompts.insert(prompt.id);
        let session = self.terms.session;
        let own = prompt.turn_id.filter(|_| prompt.asked_by == session);
        let (event_type, data) = prompt_opened(prompt, session, self.terms.sub_agent);
        self.said(event_type, data, own)
    }

    /// A turn's end on this reader's wire: a sub-agent's in the shape its row records, a turn
    /// stopped for this reader's lag as the failure that says so, any other as the turn's end.
    fn terminal(&self, closing: &TurnClosing) -> SseEvent {
        let session = self.terms.session;
        let (event_type, data) = if self.terms.sub_agent {
            subagent_terminal(closing.turn_id, session, &closing.ending)
        } else if let Some(skipped) = self.lagged.filter(|_| {
            closing.ending.status == TurnStatus::Canceled
                && closing.ending.reason == Some(CancelReason::SseLag)
        }) {
            lag_terminal_parts(skipped, closing, session)
        } else {
            terminal_parts(closing, session, self.terms.relay_provider_errors)
        };
        SseEvent {
            id: None,
            event_type,
            data,
        }
    }

    /// A frame, without its id, naming this reader's session and the turn it is of: `own`, the
    /// turn the event names, else the turn it was said in, as every frame of a feed is named.
    fn said(&self, event_type: SseEventType, mut data: Value, own: Option<Uuid>) -> SseEvent {
        stamp(&mut data, self.terms.session, own.or(self.said_in));
        SseEvent {
            id: None,
            event_type,
            data,
        }
    }
}

/// `frames` as what a translator gives back.
fn frames(frames: Vec<SseEvent>) -> Vec<Out> {
    frames.into_iter().map(Out::Frame).collect()
}

/// What the snapshot owes, placed about a gap's frame: a turn's opening
/// ahead of the gap, the last turn's end behind it.
fn around_the_gap(owed: Option<Owed>, gap: Option<SseEvent>) -> Vec<SseEvent> {
    match owed {
        Some(owed) if owed.opening => std::iter::once(owed.frame).chain(gap).collect(),
        Some(owed) => gap.into_iter().chain(std::iter::once(owed.frame)).collect(),
        None => gap.into_iter().collect(),
    }
}

/// The call a part is of, when it is a call's use or its result.
fn call_of(kind: &PartKind) -> Option<String> {
    match kind {
        PartKind::ToolUse { call, .. } | PartKind::ToolResult { call } => Some(call.clone()),
        PartKind::Text | PartKind::Reasoning => None,
    }
}

/// The frame of a part completed: a call composed and about to run, a call's result, a thought
/// the provider withheld when the reader is shown reasoning. Every other block was told by its
/// deltas.
fn completed(
    block: &ContentBlock,
    live: Option<&LiveExtras>,
    reasoning: bool,
) -> Option<(SseEventType, Value)> {
    match block {
        ContentBlock::ToolUse {
            id,
            name,
            input,
            unparsed,
            ..
        } => {
            let mut data = Map::from_iter([
                ("id".into(), json!(id)),
                ("name".into(), json!(name)),
                ("input".into(), input.clone()),
            ]);
            if let Some(unparsed) = unparsed {
                data.insert("unparsed".into(), json!(unparsed));
            }
            if let Some(LiveExtras::ToolUse {
                display_summary: Some(summary),
            }) = live
            {
                data.insert("display_summary".into(), json!(summary));
            }
            Some((SseEventType::ToolCallExecuting, Value::Object(data)))
        }
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => {
            let mut data = Map::from_iter([
                ("id".into(), json!(tool_use_id)),
                ("is_error".into(), json!(is_error)),
                ("content".into(), json!(tool_result_views(content))),
            ]);
            if let Some(LiveExtras::ToolResult(ToolOutputMetadata::Diff {
                path,
                old_text,
                new_text,
            })) = live
            {
                data.insert(
                    "change".into(),
                    json_of(
                        ChangeView {
                            path: path.as_ref().map(|path| path.display().to_string()),
                            old: old_text.clone(),
                            new: new_text.clone(),
                        },
                        "a call's change",
                    ),
                );
            }
            Some((SseEventType::ToolCallCompleted, Value::Object(data)))
        }
        ContentBlock::RedactedThinking { .. } if reasoning => {
            Some((SseEventType::ThinkingRedacted, json!({})))
        }
        _ => None,
    }
}

/// A turn's `turn.started`: as it is published, with when it began, or for a reader joining while
/// it runs, as resumed. Each names who opened it and what it was opened on.
fn turn_started(opening: &TurnOpening, resumed: bool) -> Value {
    let mut data = Map::from_iter([("turn_id".into(), json!(opening.turn_id))]);
    if resumed {
        data.insert("resumed".into(), Value::Bool(true));
    } else {
        data.insert("started_at".into(), json!(opening.started_at.to_rfc3339()));
    }
    data.insert("source".into(), json!(opening.source.name()));
    match &opening.opened_on {
        OpenedOn::Nothing => {}
        OpenedOn::Inbox { items } => {
            data.insert("item_ids".into(), json!(items));
        }
        OpenedOn::Schedules { items, schedules } => {
            data.insert("item_ids".into(), json!(items));
            data.insert("schedule_ids".into(), json!(schedules));
        }
        OpenedOn::Parent { parent, call } => {
            data.insert("parent_id".into(), json!(parent));
            if let Some(call) = call {
                data.insert("tool_call_id".into(), json!(call));
            }
        }
    }
    Value::Object(data)
}

/// A turn's end as a session's feed and the server feed send it, `(event type, payload)`: how it
/// stopped and what it spent, why it was stopped, or what it failed on as the problem a response
/// would carry; each with the conversation's position at its end and the profile that served it
/// when that was not the session's own.
pub(crate) fn terminal_parts(
    closing: &TurnClosing,
    session: Uuid,
    relay_provider_errors: bool,
) -> (SseEventType, Value) {
    let turn_id = closing.turn_id;
    let ending = &closing.ending;
    let (event_type, mut data) = match ending.status {
        TurnStatus::Succeeded => {
            let mut data = Map::from_iter([
                ("turn_id".into(), json!(turn_id.to_string())),
                ("session_id".into(), json!(session.to_string())),
                (
                    "stop_reason".into(),
                    json!(ending.stop_reason.map(StopReason::name)),
                ),
            ]);
            if let Some(explanation) = &closing.explanation {
                data.insert("stop_explanation".into(), json!(explanation));
            }
            data.insert(
                "usage".into(),
                json_of(usage_view(ending.usage), "a turn's usage"),
            );
            (SseEventType::TurnFinished, Value::Object(data))
        }
        TurnStatus::Canceled => canceled_parts(
            ending.reason.unwrap_or(CancelReason::Client).name(),
            message_withdrawn(closing),
            turn_id,
            session,
        ),
        TurnStatus::Failed => failed_parts(
            failure_problem(closing, relay_provider_errors),
            closing,
            session,
        ),
    };
    at_its_end(closing, &mut data);
    (event_type, data)
}

/// The `turn.failed` of the turn `closing` ended, failed on `problem`, before what
/// [`at_its_end`] adds: with `message_withdrawn` when the turn began.
fn failed_parts(
    problem: ProblemDetail,
    closing: &TurnClosing,
    session: Uuid,
) -> (SseEventType, Value) {
    let problem = problem.instance(format!("/v1/sessions/{session}/turns"));
    let mut data = Map::from_iter([
        ("turn_id".into(), json!(closing.turn_id.to_string())),
        ("session_id".into(), json!(session.to_string())),
        ("error".into(), json_of(problem, "a turn's failure")),
    ]);
    if let Some(withdrawn) = message_withdrawn(closing) {
        data.insert("message_withdrawn".into(), Value::Bool(withdrawn));
    }
    (SseEventType::TurnFailed, Value::Object(data))
}

/// What every terminal of a turn that began carries of how it ended: the conversation's position
/// at its end, and the profile that served it when that was not the session's own.
fn at_its_end(closing: &TurnClosing, data: &mut Value) {
    if let Some(fields) = data.as_object_mut() {
        fields.insert("position".into(), json!(closing.position.0));
        if let Some(profile) = &closing.ending.profile {
            fields.insert("profile".into(), json!(profile));
        }
    }
}

/// Whether a turn that ended took its message back: none for a compaction's, which had no message
/// to take.
fn message_withdrawn(closing: &TurnClosing) -> Option<bool> {
    (closing.source != TurnSource::Compaction).then_some(closing.prompt_withdrawn)
}

/// The `turn.failed` a reader is sent for the turn it holds when its stream closes with no end of
/// it: the session was let go without one, aborted at shutdown or dead, so nothing recorded how
/// the turn ended.
fn detached(turn: Uuid, session: Uuid) -> SseEvent {
    let kind = ErrorKind::StreamDetached;
    SseEvent {
        id: None,
        event_type: SseEventType::TurnFailed,
        data: json!({
            "turn_id": turn.to_string(),
            "session_id": session.to_string(),
            "error": {
                "type": kind.type_uri(),
                "title": kind.title(),
                "status": 500,
                "detail": STREAM_DETACHED,
            },
        }),
    }
}

/// What a failed turn failed on, as the problem a response carries: the error itself, live, else
/// what its record keeps of it. Logs nothing, however many read it: the failure is logged once,
/// where the turn's end is seen once ([`log_turn_failure`]).
fn failure_problem(closing: &TurnClosing, relay_provider_errors: bool) -> ProblemDetail {
    match (&closing.failure, &closing.ending.error) {
        (Some(failure), _) => ProblemDetail::for_logged_error(failure, relay_provider_errors),
        (None, Some(recorded)) => ProblemDetail::new(
            recorded.kind,
            status_of(recorded.kind),
            recorded.failure.sentence(api_wording),
        ),
        (None, None) => {
            ProblemDetail::for_logged_error(&nothing_on_record(), relay_provider_errors)
        }
    }
}

/// Log what the failed turn `closing` ended failed on, for the operator: the error itself, live;
/// a turn with nothing live and nothing on record, as the fault it is; one only its record holds,
/// not at all, since it was logged where it was concluded.
pub(crate) fn log_turn_failure(closing: &TurnClosing) {
    match (&closing.failure, &closing.ending.error) {
        (Some(failure), _) => log_failure(failure),
        (None, Some(_)) => {}
        (None, None) => log_failure(&nothing_on_record()),
    }
}

/// What a failed turn with nothing live and nothing on record of why is.
fn nothing_on_record() -> MekaError {
    MekaError::Internal("the turn failed with nothing on record of why".to_string())
}

/// What a turn spent, as a turn's end says it.
fn usage_view(usage: TurnUsage) -> UsageView {
    UsageView {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_creation_input_tokens: usage.cache_creation_input_tokens,
        cache_read_input_tokens: usage.cache_read_input_tokens,
    }
}

/// A prompt's opening, `(event type, payload)`: what a client shows and answers it by, with how
/// long it stays answerable, counted in whole seconds up from when it opened, and the sub-agent
/// whose work asks when it is not the session's own, or on a sub-agent's own feed (`sub_agent`),
/// which is mirrored its root's prompts. A prompt that never expires is told without either,
/// which no observer of this host asks for.
fn prompt_opened(prompt: &Prompt, session: Uuid, sub_agent: bool) -> (SseEventType, Value) {
    let request_id = request_id(prompt.id);
    let subagent_id = (prompt.asked_by != session || sub_agent).then_some(prompt.asked_by);
    let expires_in_seconds = prompt.expires_at.map(|at| {
        u64::try_from((at - prompt.opened_at).num_milliseconds())
            .unwrap_or(0)
            .div_ceil(1000)
    });
    let expires_at = prompt
        .expires_at
        .map(|at| at.to_rfc3339())
        .unwrap_or_default();
    let (event_type, mut data) = match &prompt.kind {
        PromptKind::Approval {
            tool_name, input, ..
        } => (
            SseEventType::ApprovalRequested,
            json_of(
                ApprovalRequestedEvent {
                    request_id,
                    tool_name: tool_name.clone(),
                    input: input.clone(),
                    expires_in_seconds: expires_in_seconds.unwrap_or(0),
                    expires_at,
                    subagent_id,
                },
                "an approval prompt",
            ),
        ),
        PromptKind::Elicitation {
            server,
            message,
            kind,
        } => {
            let (kind, schema, url) = match kind {
                ElicitationKind::Form { schema } => ("form", Some(schema.clone()), None),
                ElicitationKind::Url { url } => ("url", None, Some(url.clone())),
            };
            (
                SseEventType::ElicitationRequested,
                json_of(
                    ElicitationRequestedEvent {
                        request_id,
                        server: server.clone(),
                        kind,
                        message: message.clone(),
                        schema,
                        url,
                        expires_in_seconds: expires_in_seconds.unwrap_or(0),
                        expires_at,
                        subagent_id,
                    },
                    "an elicitation",
                ),
            )
        }
    };
    if expires_in_seconds.is_none()
        && let Some(fields) = data.as_object_mut()
    {
        fields.remove("expires_in_seconds");
        fields.remove("expires_at");
    }
    (event_type, data)
}

/// A prompt's close, `(event type, payload)`: of the kind it `asked`, by how it closed.
fn prompt_closed(id: PromptId, outcome: &PromptOutcome, asked: Asked) -> (SseEventType, Value) {
    let word = match outcome {
        PromptOutcome::Answered(Answer::Approval(answer)) => match answer {
            ApprovalAnswer::Allow => "allow",
            ApprovalAnswer::AllowForTheSession => "allow_always",
            ApprovalAnswer::Deny => "deny",
            ApprovalAnswer::DenyForTheSession => "deny_always",
        },
        PromptOutcome::Answered(Answer::Elicitation(response)) => response.name(),
        PromptOutcome::Expired => "expired",
        PromptOutcome::Canceled => "canceled",
    };
    let event_type = match asked {
        Asked::Approval => SseEventType::ApprovalResolved,
        Asked::Elicitation => SseEventType::ElicitationResolved,
    };
    (
        event_type,
        json!({ "request_id": request_id(id), "outcome": word }),
    )
}

/// A notice as every JSON surface says it; one that says a prompt nobody could answer was not
/// asked names the remedy in this host's words.
fn notice_view(notice: &Notice) -> NoticeView {
    let worded = match &notice.kind {
        NoticeKind::NobodyToAsk { unasked, because } => match unasked {
            Unasked::Approval { tool } => {
                meka_base::ports::Notice::approval_refused_without_asking_because(
                    tool,
                    match because {
                        Unanswerable::SessionTakesNone => APPROVALS_DECLARED_OFF,
                        Unanswerable::NobodyAttached => NOBODY_ATTENDING,
                    },
                )
            }
            Unasked::Form { server } | Unasked::Url { server } => {
                meka_base::ports::Notice::elicitation_declined(server, match because {
                    Unanswerable::SessionTakesNone => ELICITATIONS_UNDECLARED,
                    Unanswerable::NobodyAttached => NOBODY_ATTENDING,
                })
            }
        },
        NoticeKind::Advisory | NoticeKind::StageDirection | NoticeKind::Redaction => {
            meka_base::ports::Notice {
                level: notice.level,
                text: notice.text.clone(),
                kind: meka_base::ports::NoticeKind::Advisory,
                redaction: None,
            }
        }
    };
    NoticeView::from(worded)
}

/// What an inbox change is on a session's feed and to the webhooks: the frame's type and payload,
/// and the delivery's when there is one, which carries an error's problem without the provider's
/// text. One item a frame, `item_ids` an array where an event names items.
struct InboxSaid {
    event_type: SseEventType,
    frame: Value,
    delivery: Option<(WebhookEvent, Value)>,
}

/// What `change` says: an item delivered, put off, withdrawn, given up on, or a fire arrived; none
/// for any other change.
fn inbox_said(change: &InboxChange, relay_provider_errors: bool) -> Option<InboxSaid> {
    let item = &change.item;
    let session = item.session_id.to_string();
    let errors = || {
        change
            .failure
            .as_deref()
            .map(|failure| event_errors(failure, relay_provider_errors))
    };
    let with_error = |mut frame: Map<String, Value>| {
        let mut delivery = frame.clone();
        if let Some((full, slim)) = errors() {
            frame.insert("error".into(), full);
            delivery.insert("error".into(), slim);
        }
        (Value::Object(frame), Value::Object(delivery))
    };
    match change.withdrawal {
        Some(Withdrawal::Asked | Withdrawal::TurnStopped) => {
            return Some(InboxSaid {
                event_type: SseEventType::InboxWithdrawn,
                frame: json!({ "item_id": item.id.to_string() }),
                delivery: None,
            });
        }
        Some(Withdrawal::GivenUp) => {
            let (frame, delivery) = with_error(Map::from_iter([
                ("item_id".into(), json!(item.id.to_string())),
                ("session_id".into(), json!(session)),
                (
                    "reason".into(),
                    json!(item.failure.clone().unwrap_or_default()),
                ),
            ]));
            return Some(InboxSaid {
                event_type: SseEventType::InboxFailed,
                frame,
                delivery: Some((WebhookEvent::InboxFailed, delivery)),
            });
        }
        None => {}
    }
    match (change.was, item.state(), &item.origin) {
        (was, InboxState::Delivered, _) if was != Some(InboxState::Delivered) => {
            let frame = json!({ "item_ids": [item.id] });
            Some(InboxSaid {
                event_type: SseEventType::InboxDelivered,
                delivery: Some((WebhookEvent::InboxDelivered, frame.clone())),
                frame,
            })
        }
        _ if change.is_put_off() => {
            let mut fields = Map::from_iter([
                ("item_ids".into(), json!([item.id.to_string()])),
                ("session_id".into(), json!(session)),
            ]);
            if let Some(not_before) = item.not_before {
                fields.insert("not_before".into(), json!(not_before.to_rfc3339()));
            }
            let (frame, delivery) = with_error(fields);
            Some(InboxSaid {
                event_type: SseEventType::InboxDeferred,
                frame,
                delivery: Some((WebhookEvent::InboxDeferred, delivery)),
            })
        }
        (None, _, InboxOrigin::Fire(fire)) => {
            let mut fields = Map::from_iter([
                ("schedule_id".into(), json!(fire.schedule_id)),
                ("session_id".into(), json!(item.session_id)),
                ("item_id".into(), json!(item.id)),
                ("occurrences".into(), json!(fire.occurrences)),
            ]);
            if let Some(replaces) = change.replaces {
                fields.insert("replaces".into(), json!(replaces));
            }
            let frame = Value::Object(fields);
            Some(InboxSaid {
                event_type: SseEventType::ScheduleFired,
                delivery: Some((WebhookEvent::ScheduleFired, frame.clone())),
                frame,
            })
        }
        _ => None,
    }
}

/// Name `session`, and `turn` when there is one, on a frame's payload, as every frame of a feed is
/// named, keeping what the payload names itself.
fn stamp(data: &mut Value, session: Uuid, turn: Option<Uuid>) {
    if let Some(fields) = data.as_object_mut() {
        if let Some(turn) = turn {
            fields
                .entry("turn_id")
                .or_insert_with(|| Value::String(turn.to_string()));
        }
        fields
            .entry("session_id")
            .or_insert_with(|| Value::String(session.to_string()));
    }
}

/// `value` as JSON: null, warned about, for one that does not serialize, which no payload here
/// does.
fn json_of(value: impl serde::Serialize, what: &str) -> Value {
    serde_json::to_value(value).unwrap_or_else(|error| {
        tracing::warn!("failed to serialize {what} for the wire: {error}");
        Value::Null
    })
}

// A held turn's answer.

/// What a held JSON turn answers once it has ended, gathered from the events of its turn: its
/// record, from its start and its end; the rows it said, as the history lists them; the notices
/// told meanwhile; or the problem it failed on.
#[derive(Debug)]
pub(crate) struct HeldAnswer {
    session: Uuid,
    turn: Uuid,
    relay_provider_errors: bool,
    opening: Option<TurnOpening>,
    rows: Vec<Recorded>,
    notices: Vec<NoticeView>,
}

impl HeldAnswer {
    /// The answer of `turn` on `session`, before its events.
    pub(crate) fn new(session: Uuid, turn: Uuid, relay_provider_errors: bool) -> Self {
        Self {
            session,
            turn,
            relay_provider_errors,
            opening: None,
            rows: Vec::new(),
            notices: Vec::new(),
        }
    }

    /// Take `event`: at the turn's end, the answer.
    pub(crate) fn read(&mut self, event: &Event) -> Option<Result<TurnResponse, ProblemDetail>> {
        match event {
            Event::Turn(TurnEvent::Started(opening)) if opening.turn_id == self.turn => {
                self.opening = Some(opening.clone());
            }
            Event::Recorded(recorded) if recorded.turn_id == Some(self.turn) => {
                // A prompt the turn took back to join is read back as the join and what it joined.
                if let Row::Join { rows } = &recorded.row {
                    self.rows
                        .retain(|kept| !rows.iter().any(|taken| taken.contains(&kept.position)));
                }
                self.rows.push(recorded.clone());
            }
            Event::Notice(notice) if self.opening.is_some() => {
                self.notices.push(notice_view(notice));
            }
            Event::Turn(TurnEvent::Ended(closing)) if closing.turn_id == self.turn => {
                return Some(self.answer(closing));
            }
            _ => {}
        }
        None
    }

    fn answer(&mut self, closing: &TurnClosing) -> Result<TurnResponse, ProblemDetail> {
        let withdrawn = |problem: ProblemDetail| {
            Err(match message_withdrawn(closing) {
                Some(withdrawn) => problem.with("message_withdrawn", withdrawn),
                None => problem,
            })
        };
        match closing.ending.status {
            TurnStatus::Failed => {
                return withdrawn(failure_problem(closing, self.relay_provider_errors));
            }
            TurnStatus::Canceled => {
                return withdrawn(ProblemDetail::for_logged_error(
                    &MekaError::Interrupted,
                    self.relay_provider_errors,
                ));
            }
            TurnStatus::Succeeded => {}
        }
        let Some(opening) = &self.opening else {
            return Err(ProblemDetail::internal_sanitized(
                "failed to answer the turn",
                "its start was not read",
            )
            .with("session_id", self.session.to_string()));
        };
        let record = TurnRecord {
            id: opening.turn_id,
            source: opening.source,
            started_at: opening.started_at.to_rfc3339(),
            permission: opening.permission,
            ended_at: None,
            status: None,
            stop_reason: None,
            error: None,
            reason: None,
            profile: None,
            usage: TurnUsage::default(),
        }
        .ended(&closing.ending, closing.ended_at.to_rfc3339());
        Ok(TurnResponse {
            record: TurnView::new(&record, api_wording),
            stop_explanation: closing.explanation.clone(),
            messages: self.rows.iter().map(recorded_history_item).collect(),
            notices: std::mem::take(&mut self.notices),
        })
    }
}

// The process stream: the server feed and the webhooks.

/// The server feed's translator, one a reader of `GET /v1/feed`: every session's record as it is
/// created, changed and deleted, and the turns and prompts of root sessions, each naming its
/// session.
#[derive(Debug)]
pub(crate) struct ServerFeed {
    relay_provider_errors: bool,
}

impl ServerFeed {
    /// The server feed's translator, its failures' problems relaying the provider's text as
    /// `relay_provider_errors` says.
    pub(crate) fn new(relay_provider_errors: bool) -> Self {
        Self {
            relay_provider_errors,
        }
    }

    /// The frame `published` becomes, under its id; none for what the server feed does not carry.
    pub(crate) fn translate(&mut self, published: &Published<ProcessEvent>) -> Vec<Out> {
        let event = &*published.event;
        let id = published.id.map(|id| id.0);
        let due = |session: Uuid, event_type, turn_in_flight| {
            vec![Out::RecordDue(RecordDue {
                session,
                event_type,
                id,
                turn_in_flight,
                stamp: None,
            })]
        };
        let frame = |event_type, data| {
            vec![Out::Frame(SseEvent {
                id,
                event_type,
                data,
            })]
        };
        match event {
            ProcessEvent::SessionCreated(record) => match &record.row {
                Some(row) => due(row.id, SseEventType::SessionCreated, None),
                None => Vec::new(),
            },
            ProcessEvent::Session(record) => match &record.row {
                Some(row) => due(row.id, SseEventType::SessionUpdated, None),
                None => Vec::new(),
            },
            ProcessEvent::SessionDeleted { id } => frame(
                SseEventType::SessionDeleted,
                json!({ "id": id.to_string(), "session_id": id.to_string() }),
            ),
            // What only a session this server holds shows of itself comes and goes with it. A
            // sub-agent's record shows none of it, a session created here was told with its
            // creation, and a deleted one's record cannot be read once it is let go.
            ProcessEvent::Resident {
                id,
                whose: Sharing::Root,
                created: false,
            }
            | ProcessEvent::Released {
                id,
                whose: Sharing::Root,
            } => due(*id, SseEventType::SessionUpdated, None),
            ProcessEvent::Child {
                event: ChildEvent::Started { child, .. },
            } => due(*child, SseEventType::SessionUpdated, Some(true)),
            ProcessEvent::Child {
                event: ChildEvent::Ended { child },
            } => due(*child, SseEventType::SessionUpdated, Some(false)),
            ProcessEvent::Turn {
                session,
                whose,
                event,
            } if *whose == Sharing::Root => match event {
                TurnEvent::Started(opening) => {
                    let mut data = turn_started(opening, false);
                    stamp(&mut data, *session, Some(opening.turn_id));
                    frame(SseEventType::TurnStarted, data)
                }
                TurnEvent::Ended(closing) => {
                    let (event_type, data) =
                        terminal_parts(closing, *session, self.relay_provider_errors);
                    frame(event_type, data)
                }
            },
            ProcessEvent::Prompt { session, event } => {
                let (event_type, mut data) = match event {
                    PromptEvent::Opened(prompt) => prompt_opened(prompt, *session, false),
                    PromptEvent::Closed { id, outcome, asked } => {
                        prompt_closed(*id, outcome, *asked)
                    }
                };
                stamp(&mut data, *session, published.turn);
                frame(event_type, data)
            }
            ProcessEvent::Gap { missed, .. } => {
                vec![Out::Frame(Gap { dropped: *missed }.event(None))]
            }
            ProcessEvent::Turn { .. }
            | ProcessEvent::Resident { .. }
            | ProcessEvent::Released { .. }
            | ProcessEvent::Inbox { .. }
            | ProcessEvent::Task(_) => Vec::new(),
        }
    }
}

/// One webhook delivery: the event and its data, and for a task's end the task whose announcement
/// is claimed first, so that the task is announced once, by whichever process wins the claim.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Delivery {
    pub(crate) event: WebhookEvent,
    pub(crate) data: Value,
    pub(crate) claims: Option<String>,
}

/// The webhooks' translator, the one subscriber of the process stream that delivers: a root
/// session's turn a client, the inbox or a schedule opened ending, a task's end, a fire queued,
/// and what became of the items a root session was sent.
#[derive(Debug)]
pub(crate) struct Webhooks {
    relay_provider_errors: bool,
    /// The tasks whose end was offered for delivery, by their session, each offered once while it
    /// may be told finished again: until a turn delivers it, or its session is let go or deleted.
    /// Past that, the claim a delivery makes keeps its announcement to one.
    offered: HashMap<Uuid, HashSet<String>>,
}

impl Webhooks {
    /// The webhooks' translator, an error's problem relaying nothing of the provider's text.
    pub(crate) fn new(relay_provider_errors: bool) -> Self {
        Self {
            relay_provider_errors,
            offered: HashMap::new(),
        }
    }

    /// How many tasks it holds.
    #[cfg(test)]
    pub(crate) fn held_for_test(&self) -> usize {
        self.offered.values().map(HashSet::len).sum()
    }

    /// The deliveries `published` makes. What a gap held is not delivered.
    pub(crate) fn deliveries(&mut self, published: &Published<ProcessEvent>) -> Vec<Delivery> {
        let delivery = |event, data| Delivery {
            event,
            data,
            claims: None,
        };
        match &*published.event {
            ProcessEvent::Turn {
                session,
                whose: Sharing::Root,
                event: TurnEvent::Ended(closing),
            } if matches!(
                closing.source,
                TurnSource::Client | TurnSource::Inbox | TurnSource::Schedule
            ) =>
            {
                let event = match closing.ending.status {
                    TurnStatus::Succeeded => Some(WebhookEvent::TurnFinished),
                    TurnStatus::Failed => Some(WebhookEvent::TurnFailed),
                    TurnStatus::Canceled => None,
                };
                event
                    .map(|event| {
                        delivery(
                            event,
                            json!({ "turn_id": closing.turn_id, "session_id": session }),
                        )
                    })
                    .into_iter()
                    .collect()
            }
            ProcessEvent::Task(task) => {
                let offered = self.offered.entry(task.session_id).or_default();
                let out = (task.status.is_terminal()
                    && task.announced_at.is_none()
                    && offered.insert(task.id.clone()))
                .then(|| Delivery {
                    event: WebhookEvent::TaskFinished,
                    data: json!({
                        "task_id": task.id,
                        "session_id": task.session_id,
                        "tool": task.tool,
                        "status": task.status.name(),
                    }),
                    claims: Some(task.id.clone()),
                });
                if task.delivered_at.is_some() {
                    offered.remove(&task.id);
                }
                if offered.is_empty() {
                    self.offered.remove(&task.session_id);
                }
                out.into_iter().collect()
            }
            ProcessEvent::Inbox {
                session,
                whose,
                change,
            } => {
                let fire =
                    matches!(change.item.origin, InboxOrigin::Fire(_)) && change.was.is_none();
                inbox_said(change, self.relay_provider_errors)
                    .and_then(|said| said.delivery.map(|delivery| (said.event_type, delivery)))
                    .filter(|_| fire || *whose == Sharing::Root)
                    .map(|(event_type, (event, mut data))| {
                        if event_type == SseEventType::InboxDelivered {
                            stamp(&mut data, *session, published.turn);
                        }
                        delivery(event, data)
                    })
                    .into_iter()
                    .collect()
            }
            ProcessEvent::Released { id, .. } | ProcessEvent::SessionDeleted { id } => {
                self.offered.remove(id);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }
}

/// Why an approval was refused without asking on a session that declared it shows no prompts:
/// the remedy its notice names.
pub(crate) const APPROVALS_DECLARED_OFF: &str = "the session declared \
                                                 supports_permission_prompts=false; raise its \
                                                 permission with `PATCH /v1/sessions/{id}`, or \
                                                 attend the feed with `attend=true`";

/// Why a prompt was not asked with nobody attending: the remedy its notice names.
pub(crate) const NOBODY_ATTENDING: &str = "no client is attending this turn; open the feed with \
                                           `attend=true`, or create the session with \
                                           `answers_prompts_on_return: true`";

/// Why an elicitation was declined on a session that declared it shows none.
pub(crate) const ELICITATIONS_UNDECLARED: &str = "the session did not declare supports_elicitation";

/// The `elicitation.requested` SSE event's payload: what a client needs to show the prompt and
/// answer it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub(crate) struct ElicitationRequestedEvent {
    /// Names the parked request on `POST /v1/sessions/{id}/responses/{request_id}`.
    pub(crate) request_id: String,
    /// The MCP server asking.
    pub(crate) server: String,
    /// `form`, a JSON Schema of fields to fill, or `url`, an address to open.
    pub(crate) kind: &'static str,
    pub(crate) message: String,
    /// The schema the server sent, on a `form`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) schema: Option<serde_json::Value>,
    /// The address to open, on a `url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) url: Option<String>,
    /// How long the request stays answerable before it is declined, counted from when it was
    /// parked.
    pub(crate) expires_in_seconds: u64,
    /// RFC 3339, when the request is declined unanswered.
    pub(crate) expires_at: String,
    /// The sub-agent whose MCP server asked, when one did, as `approval.requested` names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) subagent_id: Option<uuid::Uuid>,
}

/// The `approval.requested` SSE event's payload: what a client needs to show the prompt and
/// answer it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub(crate) struct ApprovalRequestedEvent {
    /// Names the parked request on `POST /v1/sessions/{id}/responses/{request_id}`.
    pub(crate) request_id: String,
    pub(crate) tool_name: String,
    /// Every argument the tool was called with, plus `background` when the call would detach: a
    /// prompt has to show what is being written, not only where.
    pub(crate) input: serde_json::Value,
    /// How long the request stays answerable before it is denied, counted from when it was
    /// parked.
    pub(crate) expires_in_seconds: u64,
    /// RFC 3339, when the request is denied unanswered. The absolute form of
    /// `expires_in_seconds`, for a client that receives the event from the replay ring minutes
    /// after it was parked.
    pub(crate) expires_at: String,
    /// The sub-agent whose call this is, when a sub-agent asked through its parent's feed.
    /// Omitted for the session's own call.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) subagent_id: Option<uuid::Uuid>,
}

/// The terminal a sub-agent's feed records from the ending its row records: the same three
/// events a session's feed carries, built from the stored facts since no host holds the result.
pub(crate) fn subagent_terminal(
    turn_id: uuid::Uuid,
    session_id: uuid::Uuid,
    ending: &meka_base::turn::TurnEnding,
) -> (SseEventType, serde_json::Value) {
    use meka_base::turn::TurnStatus;
    let mut data = serde_json::Map::from_iter([
        ("turn_id".into(), serde_json::json!(turn_id.to_string())),
        (
            "session_id".into(),
            serde_json::json!(session_id.to_string()),
        ),
    ]);
    if let Some(profile) = &ending.profile {
        data.insert("profile".into(), serde_json::Value::from(profile.as_str()));
    }
    match ending.status {
        TurnStatus::Succeeded => {
            data.insert(
                "stop_reason".into(),
                serde_json::Value::from(
                    ending
                        .stop_reason
                        .map(meka_base::conversation::StopReason::name),
                ),
            );
            data.insert(
                "usage".into(),
                serde_json::to_value(ending.usage).unwrap_or(serde_json::Value::Null),
            );
            (SseEventType::TurnFinished, serde_json::Value::Object(data))
        }
        TurnStatus::Failed => {
            if let Some(error) = &ending.error {
                data.insert(
                    "error".into(),
                    serde_json::json!({
                        "type": error.kind.type_uri(),
                        "title": error.kind.title(),
                        "status": super::errors::status_of(error.kind).as_u16(),
                        "detail": error.failure.sentence(super::errors::api_wording),
                    }),
                );
            }
            (SseEventType::TurnFailed, serde_json::Value::Object(data))
        }
        TurnStatus::Canceled => {
            // A worker stops when its parent's turn stops, whoever stopped that; the row says so.
            let reason = ending
                .reason
                .unwrap_or(meka_base::turn::CancelReason::Parent);
            data.insert("reason".into(), serde_json::Value::from(reason.name()));
            (SseEventType::TurnCanceled, serde_json::Value::Object(data))
        }
    }
}

/// The error an inbox event carries, in two copies. The feed's is the Problem Detail a response
/// would get, under the same relay switch, so the two never disagree about what the upstream's
/// text may travel in. The webhook's keeps the type, title, status and detail and never
/// `provider_response`: a webhook payload carries no content, for the reason the module of the
/// webhooks gives. It logs nothing.
pub(crate) fn event_errors(
    error: &meka_base::error::MekaError,
    relay_provider_errors: bool,
) -> (serde_json::Value, serde_json::Value) {
    let full = serde_json::to_value(crate::errors::ProblemDetail::for_logged_error(
        error,
        relay_provider_errors,
    ))
    .unwrap_or(serde_json::Value::Null);
    let slim = serde_json::json!({
        "type": full.get("type"),
        "title": full.get("title"),
        "status": full.get("status"),
        "detail": full.get("detail"),
    });
    (full, slim)
}

/// The terminal a stream ends with when its consumer fell behind and the turn `closing` ended was
/// canceled for it, as `(event type, payload)`: a `turn.failed` whose `error` is the cataloged
/// `sse-lag` problem, so a retry is the remedy it invites, carrying what every `turn.failed` does.
/// A consumer that fell behind while someone else kept reading gets no terminal, since the turn
/// goes on; it is caught up from the ring instead.
pub(crate) fn lag_terminal_parts(
    skipped: u64,
    closing: &TurnClosing,
    session_id: Uuid,
) -> (SseEventType, Value) {
    let problem = ProblemDetail::new(
        ErrorKind::SseLag,
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        format!(
            "SSE consumer fell behind and {skipped} event(s) were dropped, so the turn was \
             canceled; retry it"
        ),
    );
    let (event_type, mut data) = failed_parts(problem, closing, session_id);
    at_its_end(closing, &mut data);
    (event_type, data)
}

/// What a stream that closed under the turn its reader followed, with no outcome recorded, says
/// of it in its `turn.failed`.
pub(crate) const STREAM_DETACHED: &str = "the turn's stream closed without recording an outcome; \
                                          read `GET /v1/sessions/{id}/history` for what completed";

/// The `turn.canceled` terminal of a turn `reason` stopped, as `(event type, payload)`, with
/// `message_withdrawn` when the turn began.
pub(crate) fn canceled_parts(
    reason: &'static str,
    message_withdrawn: Option<bool>,
    turn_id: Uuid,
    session_id: Uuid,
) -> (crate::sse::SseEventType, serde_json::Value) {
    let mut data = serde_json::Map::from_iter([
        ("turn_id".into(), serde_json::json!(turn_id.to_string())),
        (
            "session_id".into(),
            serde_json::json!(session_id.to_string()),
        ),
        ("reason".into(), serde_json::json!(reason)),
    ]);
    if let Some(withdrawn) = message_withdrawn {
        data.insert(
            "message_withdrawn".into(),
            serde_json::Value::Bool(withdrawn),
        );
    }
    (
        crate::sse::SseEventType::TurnCanceled,
        serde_json::Value::Object(data),
    )
}

#[cfg(test)]
mod tests;
