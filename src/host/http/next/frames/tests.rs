//! The translation of the runtime's events into `meka serve`'s wire, rule by rule: the old host's
//! translation tests written again over `Event`, their assertions on the wire unchanged, and the
//! joins, read off a real publisher's replay.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use chrono::Utc;
use futures::FutureExt as _;
use meka_base::{
    conversation::{
        CompactionRecord, CompactionSource, CompactionTrigger, ContentBlock, FailedCompaction,
        InboxClass, Message, NudgeKind, ToolResultContent,
    },
    frontend::{APPROVAL_TIMEOUT, ElicitationResponse, NoticeLevel},
    inbox::{Fire, InboxItem},
    permission::Permission,
    task::{BackgroundTask, TaskStatus},
    turn::{TurnEnding, TurnSource},
};
use serde_json::json;

use super::*;
use crate::{
    host::http::http_frontend::TurnStarter,
    runtime::{
        event::{
            HighWaterMark, MessageRef, Numbered, ProfileFit, Publisher, RowPosition, SessionRecord,
            SessionSettings, TurnInFlight,
        },
        handle::{ContextGauge, Live},
    },
};

const SESSION: Uuid = Uuid::from_u128(0x1);
const TURN: Uuid = Uuid::from_u128(0x20);

static NEXT_ID: AtomicU64 = AtomicU64::new(1_000);

/// `event` as published, under an id of its own.
fn numbered(event: Event) -> Published {
    Published {
        id: Some(EventId(NEXT_ID.fetch_add(1, Ordering::SeqCst))),
        event: Arc::new(event),
    }
}

fn terms() -> ReaderTerms {
    ReaderTerms {
        session: SESSION,
        reads_from: ReadFrom::Now,
        reasoning: false,
        relay_provider_errors: false,
        sub_agent: false,
        ring_holds_nothing: false,
    }
}

/// The frames `events` become for a reader under `terms`, a record due standing for nothing.
fn told(terms: ReaderTerms, events: Vec<Event>) -> Vec<SseEvent> {
    let mut reader = Reader::new(terms);
    events
        .into_iter()
        .flat_map(|event| reader.translate(&numbered(event)))
        .filter_map(|out| match out {
            Out::Frame(frame) => Some(frame),
            Out::RecordDue(_) => None,
        })
        .collect()
}

/// The one frame `event` becomes for a plain reader.
fn one(event: Event) -> SseEvent {
    let frames = told(terms(), vec![event]);
    let [frame] = frames.as_slice() else {
        panic!("one frame: {frames:#?}");
    };
    frame.clone()
}

fn part(message: u64, index: usize) -> PartRef {
    PartRef {
        turn_id: Some(TURN),
        message: MessageRef(message),
        index,
    }
}

fn opening(source: TurnSource, opened_on: OpenedOn) -> TurnOpening {
    TurnOpening {
        turn_id: TURN,
        source,
        started_at: Utc::now(),
        permission: Permission::Read,
        opened_on,
    }
}

fn closing(ending: TurnEnding) -> TurnClosing {
    TurnClosing {
        turn_id: TURN,
        ended_at: Utc::now(),
        ending,
        tree_usage: TurnUsage::default(),
        refusal_text: None,
        prompt_withdrawn: false,
        position: RowPosition(9),
        failure: None,
    }
}

fn succeeded() -> TurnClosing {
    closing(TurnEnding::succeeded(StopReason::EndTurn, TurnUsage {
        input_tokens: 7,
        ..TurnUsage::default()
    }))
}

fn row(position: i64, row: Row, preview: Option<Preview>) -> Recorded {
    Recorded {
        position: RowPosition(position),
        turn_id: Some(TURN),
        written_in: Some(TURN),
        at: Utc::now(),
        row,
        preview,
    }
}

fn user(blocks: Vec<ContentBlock>) -> Row {
    Row::Message {
        body: Arc::new(Message {
            role: Role::User,
            content: blocks,
            provider_fields: None,
        }),
        reply: None,
    }
}

fn words(text: &str) -> ContentBlock {
    ContentBlock::Text {
        text: text.to_string(),
        provider_fields: None,
    }
}

fn report(task: &str) -> ContentBlock {
    ContentBlock::BackgroundReport {
        task_ids: vec![task.to_string()],
        text: "[Background task reporting]".to_string(),
    }
}

fn item(origin: InboxOrigin) -> InboxItem {
    InboxItem {
        id: Uuid::from_u128(0x30),
        session_id: SESSION,
        class: InboxClass::Steer,
        origin,
        body: "and this".to_string(),
        created_at: Utc::now(),
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    }
}

fn sent_item() -> InboxItem {
    item(InboxOrigin::Sent { source: None })
}

fn fire() -> InboxItem {
    item(InboxOrigin::Fire(Fire {
        schedule_id: "sch_1".to_string(),
        gate_output: None,
        occurrences: 2,
        due_at: Utc::now(),
        fired_at: Utc::now(),
    }))
}

fn change(item: InboxItem, was: Option<InboxState>) -> InboxChange {
    InboxChange {
        item,
        was,
        replaces: None,
        withdrawal: None,
        failure: None,
    }
}

fn approval(id: u128, input: Value) -> Prompt {
    let opened_at = Utc::now();
    Prompt {
        id: PromptId(Uuid::from_u128(id)),
        asked_by: SESSION,
        turn_id: Some(TURN),
        opened_at,
        expires_at: Some(
            opened_at + chrono::Duration::from_std(APPROVAL_TIMEOUT).expect("a duration"),
        ),
        kind: PromptKind::Approval {
            tool_name: "file_write".to_string(),
            input,
            primary_param: None,
            call: None,
        },
    }
}

fn elicitation(id: u128) -> Prompt {
    let opened_at = Utc::now();
    Prompt {
        id: PromptId(Uuid::from_u128(id)),
        asked_by: SESSION,
        turn_id: Some(TURN),
        opened_at,
        expires_at: Some(opened_at + chrono::Duration::milliseconds(59_500)),
        kind: PromptKind::Elicitation {
            server: "exa".to_string(),
            message: "Sign in".to_string(),
            kind: ElicitationKind::Url {
                url: "https://example.com".to_string(),
            },
        },
    }
}

fn record(parent: Option<Uuid>) -> SessionRecord {
    SessionRecord {
        settings: SessionSettings {
            level: Permission::Workspace,
            approvals: true,
            profile: "mock".to_string(),
            project: None,
            directory: "/work/now".into(),
            roots: Vec::new(),
            title: None,
            pinned: false,
        },
        row: Some(meka_store::SessionSummary {
            id: SESSION,
            created_at: "2026-11-27T00:00:00+00:00".to_string(),
            updated_at: "2026-11-27T00:00:00+00:00".to_string(),
            title: "hi".to_string(),
            title_set: false,
            cwd: Some("/work/then".into()),
            permission: Some(Permission::Read),
            approvals: false,
            profile: "mock".to_string(),
            project: String::new(),
            capabilities_json: Some(r#"{"supports_reasoning_stream":true}"#.to_string()),
            additional_roots: Vec::new(),
            token_id: None,
            parent_id: parent,
            pinned_at: None,
            last_turn: None,
            turn_count: 1,
            usage: TurnUsage::default(),
        }),
        profile: ProfileFit {
            refused: None,
            reads_images: true,
        },
    }
}

fn snapshot(turn: Option<TurnInFlight>, last_turn: Option<Numbered<TurnClosing>>) -> Snapshot {
    let mut session = record(None);
    session.row = None;
    Snapshot {
        session,
        state: SessionState::Idle,
        turn,
        last_turn,
        prompts: Vec::new(),
        checklist: Vec::new(),
        context: None,
        children_at_work: Vec::new(),
        position: RowPosition(0),
        event: EventId(0),
    }
}

// Ported from the old host's `sse` tests.

/// Reasoning the provider withheld reaches the feed as an event of its own, as the history
/// types the block, and only for a client that asked for reasoning.
#[test]
fn withheld_reasoning_is_its_own_event() {
    let withheld = || {
        Event::Part(PartEvent::Completed {
            part: part(1, 0),
            block: Box::new(ContentBlock::RedactedThinking {
                data: "sealed".to_string(),
                provider_fields: None,
            }),
            live: None,
        })
    };
    let frames = told(
        ReaderTerms {
            reasoning: true,
            ..terms()
        },
        vec![withheld()],
    );
    let [frame] = frames.as_slice() else {
        panic!("a client that asked for reasoning hears of it: {frames:#?}");
    };
    assert_eq!(frame.event_type.as_str(), "thinking.redacted");
    assert_eq!(
        frame.data,
        json!({ "turn_id": TURN.to_string(), "session_id": SESSION.to_string() })
    );
    assert!(told(terms(), vec![withheld()]).is_empty());
}

/// The opening is one shape on this API, the one `GET /history` reads back, and an image
/// attached to it is named by the hash the store files its bytes under.
#[test]
fn translate_message_appended_as_the_messages_endpoint_types_it() {
    use base64::Engine as _;
    let bytes = b"not really a png";
    let message = Message::turn_opening("[Context]", vec![words("look")], vec![
        meka_base::image::ImageSource::Base64 {
            media_type: "image/png".into(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        },
    ]);
    let frame = one(Event::Recorded(row(
        1,
        Row::Message {
            body: Arc::new(message),
            reply: None,
        },
        None,
    )));
    assert_eq!(frame.event_type, SseEventType::MessageAppended);
    let data = frame.data;
    assert_eq!(data["role"], "user");
    assert_eq!(data["content"][0]["type"], "turn_context");
    assert_eq!(data["content"][1], json!({"type": "text", "text": "look"}));
    assert_eq!(data["content"][2]["type"], "image");
    assert_eq!(data["content"][2]["media_type"], "image/png");
    assert_eq!(
        data["content"][2]["hash"],
        meka_store::content_hash(bytes),
        "{data}"
    );
}

/// The three compaction events name one compaction by id, the first with what set it going,
/// the second with the whole record, the third with why it did not land.
#[test]
fn translate_the_compaction_events_under_one_id() {
    let frame = one(Event::Compaction(CompactionEvent::Started {
        id: "c1".to_string(),
        trigger: CompactionTrigger::Proactive,
    }));
    assert_eq!(frame.event_type.as_str(), "context.compacting");
    assert_eq!(frame.data["compaction_id"], "c1");
    assert_eq!(frame.data["trigger"], "proactive");

    let compacted = |trigger, person_keeps_recent, generation| {
        one(Event::Recorded(row(
            5,
            Row::Compaction {
                record: CompactionRecord {
                    trigger,
                    source: CompactionSource::Checkpoint,
                    memories_written: vec!["notes".to_string()],
                    kept_recent: false,
                    person_keeps_recent,
                    written_summary: String::new(),
                    checkpoint: Vec::new(),
                    summarizer: Vec::new(),
                },
                generation,
            },
            Some(Preview::Compaction("c1".to_string())),
        )))
    };
    let frame = compacted(CompactionTrigger::Proactive, None, 2);
    let data = &frame.data;
    assert_eq!(frame.event_type.as_str(), "context.compacted");
    assert_eq!(data["compaction_id"], "c1");
    assert_eq!(data["trigger"], "proactive");
    assert_eq!(data["source"], "checkpoint");
    assert_eq!(data["memories_written"], json!(["notes"]));
    assert_eq!(data["kept_recent"], false);
    assert!(data.get("person_keeps_recent").is_none(), "{data}");
    assert!(data.get("replaced_count").is_none());
    assert_eq!(data["generation"], 2);
    assert!(
        data.get("summary").is_none(),
        "the summary is on `GET /history`: {data}"
    );
    for asked in [false, true] {
        let frame = compacted(CompactionTrigger::Manual, Some(asked), 3);
        assert_eq!(frame.data["person_keeps_recent"], asked, "{}", frame.data);
    }

    let frame = one(Event::Recorded(row(
        6,
        Row::CompactionFailed {
            failure: FailedCompaction {
                trigger: CompactionTrigger::Proactive,
                memories_written: Vec::new(),
                checkpoint: Vec::new(),
                summarizer: Vec::new(),
                error: None,
            },
            interrupted: true,
        },
        Some(Preview::Compaction("c1".to_string())),
    )));
    assert_eq!(frame.event_type.as_str(), "context.compaction_failed");
    assert_eq!(frame.data["compaction_id"], "c1");
    assert_eq!(frame.data["interrupted"], true);
    assert_eq!(
        frame.data["error"],
        RecordedFailure::of(&MekaError::Interrupted).sentence(api_wording),
        "a stopped compaction is told as stopped: {}",
        frame.data
    );
}

/// A withdrawn item is said by the item's id.
#[test]
fn translate_inbox_withdrawn() {
    for withdrawal in [Withdrawal::Asked, Withdrawal::TurnStopped] {
        let frame = one(Event::Inbox(InboxChange::withdrawn(
            sent_item(),
            withdrawal,
        )));
        assert_eq!(frame.event_type.as_str(), "inbox.withdrawn");
        assert_eq!(frame.data["item_id"], Uuid::from_u128(0x30).to_string());
    }
}

#[test]
fn translate_text_delta() {
    let frame = one(Event::Part(PartEvent::Delta {
        part: part(1, 0),
        delta: PartDelta::Text("hello".into()),
    }));
    assert_eq!(frame.event_type, SseEventType::AssistantTextDelta);
    assert_eq!(frame.data["text"], "hello");
}

/// The composing event carries the name and nothing else, because nothing else has streamed
/// yet.
#[test]
fn translate_tool_call_composing() {
    let frame = one(Event::Part(PartEvent::Started {
        part: part(1, 0),
        kind: PartKind::ToolUse {
            call: "tu_1".into(),
            name: "file_read".into(),
        },
    }));
    assert_eq!(frame.event_type.as_str(), "tool_call.composing");
    assert_eq!(frame.data["id"], "tu_1");
    assert_eq!(frame.data["name"], "file_read");
}

/// A call's result part, started, and what it streams.
fn running(delta: PartDelta) -> Vec<Event> {
    vec![
        Event::Part(PartEvent::Started {
            part: part(2, 0),
            kind: PartKind::ToolResult {
                call: "tu_1".into(),
            },
        }),
        Event::Part(PartEvent::Delta {
            part: part(2, 0),
            delta,
        }),
    ]
}

/// Output streams under the call's own id, the coalesced chunk and nothing else, and carries no
/// id: it is progress, never kept.
#[test]
fn translate_tool_call_output_delta() {
    let mut reader = Reader::new(terms());
    let events = running(PartDelta::Output("one\ntwo\n".into()));
    assert!(reader.translate(&numbered(events[0].clone())).is_empty());
    let output = reader.translate(&Published::to_one(events[1].clone()));
    let [Out::Frame(frame)] = output.as_slice() else {
        panic!("one frame: {output:#?}");
    };
    assert_eq!(frame.event_type.as_str(), "tool_call.output_delta");
    assert_eq!(frame.id, None);
    assert_eq!(frame.data["id"], "tu_1");
    assert_eq!(frame.data["chunk"], "one\ntwo\n");
}

/// A sub-agent's activity is not an event on the parent's feed: its tool calls stream on the
/// sub-agent's own feed.
#[test]
fn translate_sub_agent_activity() {
    assert!(told(terms(), running(PartDelta::Activity("file_read".into()))).is_empty());
}

fn executing(display_summary: Option<&str>) -> Event {
    Event::Part(PartEvent::Completed {
        part: part(1, 0),
        block: Box::new(ContentBlock::ToolUse {
            id: "tu_1".into(),
            name: "file_read".into(),
            input: json!({"path": "/etc/hosts"}),
            unparsed: None,
            provider_fields: None,
        }),
        live: Some(LiveExtras::ToolUse {
            display_summary: display_summary.map(str::to_string),
        }),
    })
}

#[test]
fn translate_tool_call_started() {
    let frame = one(executing(Some("/etc/hosts")));
    assert_eq!(frame.event_type, SseEventType::ToolCallExecuting);
    assert_eq!(frame.data["id"], "tu_1");
    assert_eq!(frame.data["input"], json!({"path": "/etc/hosts"}));
    assert_eq!(frame.data["display_summary"], "/etc/hosts");
}

/// A call without a label omits `display_summary` rather than sending `null`.
#[test]
fn translate_tool_call_started_without_a_summary_omits_it() {
    let frame = one(executing(None));
    assert!(
        frame.data.get("display_summary").is_none(),
        "{}",
        frame.data
    );
}

/// A call that changed an entry carries the text before and after on its completion, an absent
/// side omitted; a call that changed nothing carries no field.
#[test]
fn translate_tool_call_completed_carries_the_change() {
    let completed = |metadata: Option<ToolOutputMetadata>| {
        one(Event::Part(PartEvent::Completed {
            part: part(2, 0),
            block: Box::new(ContentBlock::ToolResult {
                tool_use_id: "tu_1".into(),
                content: vec![ToolResultContent::Text {
                    text: "Saved".into(),
                }],
                is_error: false,
                display: None,
            }),
            live: metadata.map(LiveExtras::ToolResult),
        }))
    };
    let frame = completed(Some(ToolOutputMetadata::Diff {
        path: None,
        old_text: None,
        new_text: Some("body\n".into()),
    }));
    assert_eq!(frame.event_type, SseEventType::ToolCallCompleted);
    assert_eq!(frame.data["id"], "tu_1");
    assert_eq!(frame.data["is_error"], false);
    assert_eq!(frame.data["content"][0]["text"], "Saved");
    assert_eq!(frame.data["change"]["new"], "body\n");
    assert!(
        frame.data["change"].get("path").is_none() && frame.data["change"].get("old").is_none(),
        "{}",
        frame.data
    );
    let frame = completed(Some(ToolOutputMetadata::Diff {
        path: Some("/s/demo/SKILL.md".into()),
        old_text: Some("gone\n".into()),
        new_text: None,
    }));
    assert_eq!(frame.data["change"]["path"], "/s/demo/SKILL.md");
    assert_eq!(frame.data["change"]["old"], "gone\n");
    assert!(frame.data["change"].get("new").is_none(), "{}", frame.data);
    let frame = completed(None);
    assert!(frame.data.get("change").is_none(), "{}", frame.data);
}

/// An MCP call's progress is its own event, keyed to the call, the fields a server did not send
/// left out.
#[test]
fn translate_mcp_progress_as_a_tool_call_progress_event() {
    let frames = told(
        terms(),
        running(PartDelta::Progress {
            server: "exa".into(),
            tool: "web_search_exa".into(),
            progress: 3.0,
            total: None,
            message: Some("fetching".into()),
        }),
    );
    let [frame] = frames.as_slice() else {
        panic!("one frame: {frames:#?}");
    };
    assert_eq!(frame.event_type.as_str(), "tool_call.progress");
    assert_eq!(
        frame.data,
        json!({
            "id": "tu_1",
            "progress": 3.0,
            "message": "fetching",
            "turn_id": TURN.to_string(),
            "session_id": SESSION.to_string(),
        })
    );
}

/// A session's record is no frame of the event's own: it is due, and read.
#[test]
fn translate_session_started_drops() {
    let mut reader = Reader::new(terms());
    let out = reader.translate(&numbered(Event::Session(Box::new(record(None)))));
    let [Out::RecordDue(due)] = out.as_slice() else {
        panic!("a record due: {out:#?}");
    };
    assert_eq!(due.event_type, SseEventType::SessionUpdated);
    assert_eq!(due.session, SESSION);
    assert!(due.id.is_some());
    let mut unwritten = record(None);
    unwritten.row = None;
    assert!(
        reader
            .translate(&numbered(Event::Session(Box::new(unwritten))))
            .is_empty()
    );
}

fn thought_whole() -> Event {
    Event::Part(PartEvent::Completed {
        part: part(1, 0),
        block: Box::new(ContentBlock::Thinking {
            parts: Vec::new(),
            opaque: None,
            provider_fields: None,
        }),
        live: None,
    })
}

#[test]
fn translate_thinking_block_drops_when_capability_disabled() {
    assert!(told(terms(), vec![thought_whole()]).is_empty());
}

fn reasoning_delta() -> Event {
    Event::Part(PartEvent::Delta {
        part: part(1, 0),
        delta: PartDelta::Reasoning("musing".into()),
    })
}

#[test]
fn translate_thinking_delta_emits_when_capability_enabled() {
    let frames = told(
        ReaderTerms {
            reasoning: true,
            ..terms()
        },
        vec![reasoning_delta()],
    );
    assert_eq!(frames[0].event_type, SseEventType::ThinkingDelta);
    assert_eq!(frames[0].data["text"], "musing");
    assert!(
        told(terms(), vec![reasoning_delta()]).is_empty(),
        "and only then"
    );
}

/// The deltas already carried the block's text, so the block itself is never sent.
#[test]
fn translate_drops_the_whole_thinking_block_the_deltas_already_carried() {
    assert!(
        told(
            ReaderTerms {
                reasoning: true,
                ..terms()
            },
            vec![thought_whole()]
        )
        .is_empty()
    );
}

/// A reader joining while a call runs names the call's output by the call the snapshot's reply
/// started.
#[test]
fn a_reader_joining_while_a_call_runs_names_its_output_by_the_call() {
    let mut joined = snapshot(
        Some(TurnInFlight {
            opening: opening(TurnSource::Client, OpenedOn::Nothing),
            message: None,
            reply: vec![PartEvent::Started {
                part: part(2, 0),
                kind: PartKind::ToolResult {
                    call: "tu_1".into(),
                },
            }],
        }),
        None,
    );
    joined.event = EventId(u64::MAX);
    let mut reader = Reader::new(ReaderTerms {
        reads_from: ReadFrom::After(EventId(u64::MAX)),
        ..terms()
    });
    reader.translate(&Published::to_one(Event::Attached(Box::new(joined))));
    let frames = frames_of(
        reader.translate(&Published::to_one(Event::Part(PartEvent::Delta {
            part: part(2, 0),
            delta: PartDelta::Output("more".into()),
        }))),
    );
    let [frame] = frames.as_slice() else {
        panic!("one frame: {frames:#?}");
    };
    assert_eq!(frame.event_type, SseEventType::ToolCallOutputDelta);
    assert_eq!(frame.data["id"], "tu_1");
}

/// A session's record due on its own feed names the turn in flight, as every frame of it does.
#[test]
fn a_session_s_record_on_its_feed_names_the_turn_in_flight() {
    let mut reader = Reader::new(terms());
    reader.translate(&numbered(Event::Turn(TurnEvent::Started(opening(
        TurnSource::Client,
        OpenedOn::Nothing,
    )))));
    let out = reader.translate(&numbered(Event::Session(Box::new(record(None)))));
    let [Out::RecordDue(due)] = out.as_slice() else {
        panic!("a record due: {out:#?}");
    };
    let listed = Listed {
        record: record(None),
        live: None,
        inbox_pending: None,
    };
    let frame = due.frame(&listed).expect("a frame");
    assert_eq!(frame.data["turn_id"], TURN.to_string());
    assert_eq!(frame.data["session_id"], SESSION.to_string());
}

// Ported from the old host's `turn` tests.

/// A held stream that fell behind, whose turn was stopped for it, ends with `turn.failed` whose
/// `error` is the cataloged `sse-lag` problem counting what it lost.
#[test]
fn a_lag_that_cancels_the_turn_ends_the_stream_with_the_cataloged_failure() {
    let mut reader = Reader::new(terms());
    reader.translate(&Published::to_one(Event::Gap { missed: Some(7) }));
    let out = reader.translate(&numbered(Event::Turn(TurnEvent::Ended(closing(
        TurnEnding::canceled(TurnUsage::default(), CancelReason::SseLag),
    )))));
    let [Out::Frame(frame)] = out.as_slice() else {
        panic!("one frame: {out:#?}");
    };
    assert_eq!(frame.event_type, SseEventType::TurnFailed);
    let data = &frame.data;
    assert_eq!(
        data["error"]["type"],
        crate::host::http::errors::ErrorKind::SseLag.type_uri()
    );
    assert_eq!(
        data["error"]["title"],
        crate::host::http::errors::ErrorKind::SseLag.title()
    );
    assert_eq!(data["error"]["status"], 500);
    assert!(
        data["error"]["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("7 event(s)"),
        "{data}"
    );
    assert_eq!(data["turn_id"], TURN.to_string());
    assert_eq!(data["session_id"], SESSION.to_string());
    // A reader that did not fall behind is told the turn was stopped.
    let frame = one(Event::Turn(TurnEvent::Ended(closing(
        TurnEnding::canceled(TurnUsage::default(), CancelReason::SseLag),
    ))));
    assert_eq!(frame.event_type, SseEventType::TurnCanceled);
    assert_eq!(frame.data["reason"], "sse_lag");
}

fn held(events: Vec<Event>) -> Option<std::result::Result<TurnResponse, ProblemDetail>> {
    let mut answer = HeldAnswer::new(SESSION, TURN, false);
    events.iter().find_map(|event| answer.read(event))
}

/// The notices Meka said reach the response, and a refusal's words are kept apart from the
/// reply and said only on a refusal.
#[test]
fn a_reply_carries_its_notices_and_only_a_refusal_its_words() {
    let started = Event::Turn(TurnEvent::Started(opening(
        TurnSource::Client,
        OpenedOn::Nothing,
    )));
    let notice = Event::Notice(Notice {
        level: NoticeLevel::Warn,
        text: "auto-denied tool".to_string(),
        kind: NoticeKind::Advisory,
    });
    let mut refused = closing(TurnEnding::succeeded(
        StopReason::Refusal,
        TurnUsage::default(),
    ));
    refused.refusal_text = Some("policy violation".to_string());
    let answer = held(vec![
        started.clone(),
        notice.clone(),
        Event::Turn(TurnEvent::Ended(refused)),
    ])
    .expect("answered")
    .expect("a turn that ran");
    assert_eq!(answer.refusal_text.as_deref(), Some("policy violation"));
    assert_eq!(answer.notices.len(), 1);
    assert_eq!(answer.notices[0].level, "warn");
    assert_eq!(answer.notices[0].text, "auto-denied tool");
    let answer = held(vec![
        started,
        notice,
        Event::Turn(TurnEvent::Ended(succeeded())),
    ])
    .expect("answered")
    .expect("a turn that ran");
    assert_eq!(answer.refusal_text, None);
}

/// A held turn answers from what its events said, its opening and its ending, and with nothing
/// to stand for its opening it is the server's error.
#[test]
fn a_turn_whose_row_is_missing_answers_from_its_run() {
    let started = Event::Turn(TurnEvent::Started(opening(
        TurnSource::Client,
        OpenedOn::Nothing,
    )));
    let answer = held(vec![started, Event::Turn(TurnEvent::Ended(succeeded()))])
        .expect("answered")
        .expect("the run stands in for the row");
    assert_eq!(answer.record.status, Some(TurnStatus::Succeeded));
    assert_eq!(answer.record.usage.input_tokens, 7);
    assert!(answer.record.ended_at.is_some());
    assert!(
        held(vec![Event::Turn(TurnEvent::Ended(succeeded()))])
            .expect("answered")
            .is_err(),
        "without the opening there is no record to answer with"
    );
}

// Ported from the old host's `http_frontend` tests.

/// A sub-agent's turn that failed on a spent login ends its feed with the route that signs the
/// account in, as every route of this API words it.
#[test]
fn a_sub_agent_s_failed_terminal_words_a_spent_login_with_the_login_route() {
    let spent = MekaError::AccountLoginSpent {
        account: "sub".to_string(),
        message: "refresh token expired".to_string(),
    };
    let frames = told(
        ReaderTerms {
            sub_agent: true,
            ..terms()
        },
        vec![Event::Turn(TurnEvent::Ended(closing(TurnEnding::failed(
            &spent,
            TurnUsage::default(),
        ))))],
    );
    assert_eq!(frames[0].event_type, SseEventType::TurnFailed);
    let detail = frames[0].data["error"]["detail"]
        .as_str()
        .unwrap_or_default();
    assert!(
        detail.contains("POST /v1/accounts/sub/login") && !detail.contains("meka account"),
        "{}",
        frames[0].data
    );
    assert!(
        frames[0].data.get("position").is_none(),
        "{}",
        frames[0].data
    );
}

/// The prompt shows what is asked, not only which tool, and how long it stays answerable: the one
/// figure every host with a client shares.
#[test]
fn a_parked_permission_event_carries_the_arguments_and_the_shared_timeout() {
    let input = json!({"path": "notes.txt", "content": "hello"});
    let prompt = approval(0x40, input.clone());
    let expires_at = prompt.expires_at.expect("an expiry").to_rfc3339();
    let frame = one(Event::Prompt(PromptEvent::Opened(prompt)));
    assert_eq!(frame.event_type, SseEventType::ApprovalRequested);
    assert_eq!(frame.data["tool_name"], "file_write");
    assert_eq!(frame.data["input"], input);
    assert_eq!(
        frame.data["expires_in_seconds"],
        APPROVAL_TIMEOUT.as_secs(),
        "{}",
        frame.data
    );
    assert_eq!(frame.data["expires_at"], expires_at);
    assert_eq!(
        frame.data["request_id"],
        format!("req_{}", Uuid::from_u128(0x40))
    );
    assert!(frame.data.get("subagent_id").is_none(), "{}", frame.data);
    assert_eq!(
        prompt_of(frame.data["request_id"].as_str().expect("an id")),
        Some(PromptId(Uuid::from_u128(0x40)))
    );
}

/// An elicitation says how long it is answerable in whole seconds rounded up, and closes as it
/// was answered, expired or canceled; a sub-agent's prompt names the sub-agent.
#[test]
fn an_elicitation_counts_its_seconds_up_and_closes_by_its_outcome() {
    let mut prompt = elicitation(0x41);
    prompt.asked_by = Uuid::from_u128(0x9);
    let id = prompt.id;
    let frames = told(terms(), vec![
        Event::Prompt(PromptEvent::Opened(prompt)),
        Event::Prompt(PromptEvent::Closed {
            id,
            outcome: PromptOutcome::Expired,
        }),
        Event::Prompt(PromptEvent::Closed {
            id: PromptId(Uuid::from_u128(0x42)),
            outcome: PromptOutcome::Answered(Answer::Elicitation(ElicitationResponse::Decline)),
        }),
        Event::Prompt(PromptEvent::Closed {
            id: PromptId(Uuid::from_u128(0x43)),
            outcome: PromptOutcome::Answered(Answer::Approval(ApprovalAnswer::AllowForTheSession)),
        }),
    ]);
    assert_eq!(frames[0].event_type, SseEventType::ElicitationRequested);
    assert_eq!(frames[0].data["kind"], "url");
    assert_eq!(frames[0].data["expires_in_seconds"], 60);
    assert_eq!(
        frames[0].data["subagent_id"],
        Uuid::from_u128(0x9).to_string()
    );
    assert_eq!(frames[1].event_type, SseEventType::ElicitationResolved);
    assert_eq!(frames[1].data["outcome"], "expired");
    assert_eq!(frames[2].event_type, SseEventType::ElicitationResolved);
    assert_eq!(frames[2].data["outcome"], "decline");
    assert_eq!(frames[3].event_type, SseEventType::ApprovalResolved);
    assert_eq!(frames[3].data["outcome"], "allow_always");
}

/// A sub-agent's turn names, on its feed, the parent and the call that started it, in the
/// background or not; a turn the inbox or a schedule opened names what it opened on; each as
/// today's feed names it.
#[test]
fn a_turn_s_start_names_who_opened_it_as_today_s_feed_does() {
    let started = |source, opened_on, starter: TurnStarter| {
        let frame = one(Event::Turn(TurnEvent::Started(opening(source, opened_on))));
        let mut expected = json!({
            "turn_id": TURN.to_string(),
            "started_at": frame.data["started_at"].clone(),
            "session_id": SESSION.to_string(),
        });
        starter.describe(&mut expected);
        assert_eq!(frame.data, expected);
    };
    let parent = Uuid::from_u128(0x2);
    started(
        TurnSource::Parent,
        OpenedOn::Parent {
            parent,
            call: Some("tu_bg".to_string()),
        },
        TurnStarter::Parent {
            parent_id: Some(parent),
            tool_call_id: Some("tu_bg".to_string()),
        },
    );
    let items = vec![Uuid::from_u128(0x30)];
    started(
        TurnSource::Inbox,
        OpenedOn::Inbox {
            items: items.clone(),
        },
        TurnStarter::Inbox {
            item_ids: items.clone(),
        },
    );
    started(
        TurnSource::Schedule,
        OpenedOn::Schedules {
            items: items.clone(),
            schedules: vec!["sch_1".to_string()],
        },
        TurnStarter::Schedule {
            item_ids: items,
            schedule_ids: vec!["sch_1".to_string()],
        },
    );
    started(
        TurnSource::Background,
        OpenedOn::Nothing,
        TurnStarter::Background,
    );
}

// The joins, read off a publisher's replay as an observer is handed it.

/// A session's events in a publisher keeping `ring` of them: a turn that started, its opening,
/// its text, and, with `ended`, its end. The snapshot an observer attaching after them is
/// handed, and the ids of the opening and of the end.
struct SessionEvents {
    publisher: Publisher,
    opening: EventId,
    end: Option<EventId>,
    first: EventId,
}

fn session_events(ring: usize, ended: bool) -> SessionEvents {
    let mut publisher = Publisher::new(
        &meka_base::clock::Clock::system(),
        &HighWaterMark::default(),
        ring,
    );
    let first = publisher
        .publish(Event::Turn(TurnEvent::Started(opening(
            TurnSource::Client,
            OpenedOn::Nothing,
        ))))
        .id
        .expect("numbered");
    let opening = publisher
        .publish(Event::Recorded(row(1, user(vec![words("hi")]), None)))
        .id
        .expect("numbered");
    publisher.publish(Event::Part(PartEvent::Started {
        part: part(1, 0),
        kind: PartKind::Text,
    }));
    publisher.publish(Event::Part(PartEvent::Delta {
        part: part(1, 0),
        delta: PartDelta::Text("a".into()),
    }));
    let end = ended.then(|| {
        publisher
            .publish(Event::Turn(TurnEvent::Ended(succeeded())))
            .id
            .expect("numbered")
    });
    SessionEvents {
        publisher,
        opening,
        end,
        first,
    }
}

impl SessionEvents {
    fn snapshot(&self) -> Snapshot {
        let mut snapshot = match self.end {
            None => snapshot(
                Some(TurnInFlight {
                    opening: opening(TurnSource::Client, OpenedOn::Nothing),
                    message: Some(Numbered {
                        id: self.opening,
                        event: row(1, user(vec![words("hi")]), None),
                    }),
                    reply: Vec::new(),
                }),
                None,
            ),
            Some(end) => snapshot(
                None,
                Some(Numbered {
                    id: end,
                    event: succeeded(),
                }),
            ),
        };
        snapshot.event = self.publisher.last_issued();
        snapshot
    }

    /// What a reader reading `from` is sent: the frames' types and whether each carries an id.
    fn joined(&mut self, from: ReadFrom, ring_holds_nothing: bool) -> Vec<(&'static str, bool)> {
        let snapshot = self.snapshot();
        let mut queue = self.publisher.attach(from);
        let mut reader = Reader::new(ReaderTerms {
            reads_from: from,
            ring_holds_nothing,
            ..terms()
        });
        let mut frames =
            frames_of(reader.translate(&Published::to_one(Event::Attached(Box::new(snapshot)))));
        while let Some(Some(published)) = queue.next().now_or_never() {
            frames.extend(frames_of(reader.translate(&published)));
        }
        // What is published after the reader attached comes live.
        self.publisher.publish(Event::Checklist(Vec::new()));
        while let Some(Some(published)) = queue.next().now_or_never() {
            frames.extend(frames_of(reader.translate(&published)));
        }
        frames
            .iter()
            .map(|frame| (frame.event_type.as_str(), frame.id.is_some()))
            .collect()
    }
}

fn frames_of(out: Vec<Out>) -> Vec<SseEvent> {
    out.into_iter()
        .filter_map(|out| match out {
            Out::Frame(frame) => Some(frame),
            Out::RecordDue(_) => None,
        })
        .collect()
}

const RESUMED: (&str, bool) = ("turn.started", false);
const OPENING_AGAIN: (&str, bool) = ("message.appended", false);
const GAP: (&str, bool) = ("feed.gap", false);
const LIVE: (&str, bool) = ("checklist.updated", true);

/// The ring's frames from the turn's start, its end included when it ended.
fn the_ring(ended: bool) -> Vec<(&'static str, bool)> {
    let mut frames = vec![
        ("turn.started", true),
        ("message.appended", true),
        ("assistant_text.delta", true),
    ];
    if ended {
        frames.push(("turn.finished", true));
    }
    frames
}

fn and_live(mut frames: Vec<(&'static str, bool)>) -> Vec<(&'static str, bool)> {
    frames.push(LIVE);
    frames
}

/// A reader with no position is handed the whole ring, and joining mid-turn is told the turn
/// started, as resumed, and its opening only when the ring no longer holds it.
#[test]
fn a_reader_with_no_position_joining_mid_turn_is_handed_the_ring_and_the_opening_it_lacks() {
    let mut roomy = session_events(16, false);
    let mut expected = vec![RESUMED];
    expected.extend(the_ring(false));
    assert_eq!(roomy.joined(ReadFrom::Held, false), and_live(expected));

    let mut tight = session_events(1, false);
    assert_eq!(
        tight.joined(ReadFrom::Held, false),
        and_live(vec![RESUMED, OPENING_AGAIN, ("assistant_text.delta", true)]),
        "the ring let the opening go"
    );
}

/// A reader resuming after an id the ring still holds is handed what followed it, and the
/// opening only if it is behind it.
#[test]
fn a_reader_resuming_after_an_id_still_held_is_handed_what_followed_it() {
    let mut events = session_events(16, false);
    let opening = events.opening;
    assert_eq!(
        events.joined(ReadFrom::After(opening), false),
        and_live(vec![RESUMED, ("assistant_text.delta", true)]),
        "a reader resuming from the opening has it"
    );
    let mut events = session_events(16, false);
    let first = events.first;
    assert_eq!(
        events.joined(ReadFrom::After(first), false),
        and_live(vec![
            RESUMED,
            ("message.appended", true),
            ("assistant_text.delta", true)
        ]),
        "one resuming from behind it is replayed it, and not handed it twice"
    );
}

/// A reader resuming after an id the ring no longer holds is told the turn started, then the
/// opening it lost, then the gap counted, then what the ring holds.
#[test]
fn a_reader_resuming_after_an_id_no_longer_held_is_told_the_gap_then_handed_the_ring() {
    let mut events = session_events(1, false);
    let first = events.first;
    assert_eq!(
        events.joined(ReadFrom::After(first), false),
        and_live(vec![
            RESUMED,
            OPENING_AGAIN,
            GAP,
            ("assistant_text.delta", true)
        ])
    );
}

/// A reader joining after the turn ended is handed its end when it has not had it and the ring
/// does not hold it, ahead of what the ring holds; a reader past the end is not.
#[test]
fn a_reader_joining_after_the_turn_ended_is_handed_its_end_only_when_behind_it() {
    let mut held = session_events(16, true);
    assert_eq!(
        held.joined(ReadFrom::Held, false),
        and_live(the_ring(true)),
        "the ring holds the end, which comes once"
    );
    let mut lost = session_events(1, true);
    let first = lost.first;
    assert_eq!(
        lost.joined(ReadFrom::After(first), false),
        and_live(vec![GAP, ("turn.finished", true)]),
        "behind the end, past the ring: the gap, then the end the ring of one holds, once"
    );
    let mut lost = session_events(2, true);
    lost.publisher.publish(Event::Checklist(Vec::new()));
    lost.publisher.publish(Event::Checklist(Vec::new()));
    let first = lost.first;
    assert_eq!(
        lost.joined(ReadFrom::After(first), false),
        and_live(vec![
            GAP,
            ("turn.finished", true),
            ("checklist.updated", true),
            ("checklist.updated", true)
        ]),
        "behind an end the ring let go: the gap, then the end, then the ring"
    );
    let mut past = session_events(16, true);
    let end = past.end.expect("ended");
    assert_eq!(
        past.joined(ReadFrom::After(end), false),
        vec![LIVE],
        "a reader past the end is not handed it again"
    );
}

/// The last turn's end the ring let go is handed ahead of the replay to a reader with no
/// position, and at once where the session keeps no ring.
#[test]
fn a_last_end_the_ring_let_go_is_handed_ahead_of_the_replay() {
    let mut events = session_events(2, true);
    events.publisher.publish(Event::Checklist(Vec::new()));
    events.publisher.publish(Event::Checklist(Vec::new()));
    assert_eq!(events.joined(ReadFrom::Held, false), vec![
        ("turn.finished", true),
        ("checklist.updated", true),
        ("checklist.updated", true),
        LIVE
    ]);
    let nothing = session_events(0, true);
    let mut reader = Reader::new(ReaderTerms {
        reads_from: ReadFrom::Held,
        ring_holds_nothing: true,
        ..terms()
    });
    let frames = frames_of(
        reader.translate(&Published::to_one(Event::Attached(Box::new(
            nothing.snapshot(),
        )))),
    );
    assert_eq!(frames.len(), 1, "{frames:#?}");
    assert_eq!(frames[0].event_type, SseEventType::TurnFinished);
    assert_eq!(frames[0].id, nothing.end.map(|end| end.0));
}

/// A reader whose id is no position of this session's is told a gap it cannot count, and is
/// handed the whole ring: the opening again only when the ring does not hold it, ahead of the
/// gap.
#[test]
fn a_reader_resuming_from_another_process_s_id_is_told_the_gap_and_handed_the_ring() {
    let foreign = ReadFrom::After(EventId(7));
    let mut roomy = session_events(16, false);
    let mut expected = vec![RESUMED, GAP];
    expected.extend(the_ring(false));
    assert_eq!(
        roomy.joined(foreign, false),
        and_live(expected),
        "no second opening"
    );
    let mut tight = session_events(1, false);
    assert_eq!(
        tight.joined(foreign, false),
        and_live(vec![
            RESUMED,
            OPENING_AGAIN,
            GAP,
            ("assistant_text.delta", true)
        ])
    );
}

/// A prompt's opening replayed to a reader is sent only while the prompt is still open, an
/// approval's and an elicitation's alike; one told live is always sent.
#[test]
fn replay_drops_prompts_that_are_no_longer_open() {
    let mut publisher = Publisher::new(
        &meka_base::clock::Clock::system(),
        &HighWaterMark::default(),
        16,
    );
    let answered = approval(0x50, json!({}));
    let open = elicitation(0x51);
    publisher.publish(Event::Prompt(PromptEvent::Opened(answered.clone())));
    publisher.publish(Event::Prompt(PromptEvent::Closed {
        id: answered.id,
        outcome: PromptOutcome::Answered(Answer::Approval(ApprovalAnswer::Allow)),
    }));
    publisher.publish(Event::Prompt(PromptEvent::Opened(open.clone())));
    let mut snapshot = snapshot(None, None);
    snapshot.prompts = vec![open];
    snapshot.event = publisher.last_issued();
    let mut queue = publisher.attach(ReadFrom::Held);
    let mut reader = Reader::new(ReaderTerms {
        reads_from: ReadFrom::Held,
        ..terms()
    });
    let mut frames =
        frames_of(reader.translate(&Published::to_one(Event::Attached(Box::new(snapshot)))));
    while let Some(Some(published)) = queue.next().now_or_never() {
        frames.extend(frames_of(reader.translate(&published)));
    }
    publisher.publish(Event::Prompt(PromptEvent::Opened(approval(
        0x52,
        json!({}),
    ))));
    publisher.publish(Event::Prompt(PromptEvent::Closed {
        id: PromptId(Uuid::from_u128(0x51)),
        outcome: PromptOutcome::Expired,
    }));
    while let Some(Some(published)) = queue.next().now_or_never() {
        frames.extend(frames_of(reader.translate(&published)));
    }
    let kinds: Vec<_> = frames
        .iter()
        .map(|frame| frame.event_type.as_str())
        .collect();
    assert_eq!(kinds, [
        "approval.resolved",
        "elicitation.requested",
        "approval.requested",
        "elicitation.resolved"
    ]);
}

/// A prompt the snapshot names as open closes by the kind it was opened as, though its opening
/// is no longer replayed.
#[test]
fn a_prompt_open_at_the_snapshot_closes_by_its_kind() {
    let mut joined = snapshot(None, None);
    joined.prompts = vec![elicitation(0x53)];
    joined.event = EventId(u64::MAX);
    let mut reader = Reader::new(ReaderTerms {
        reads_from: ReadFrom::After(EventId(u64::MAX)),
        ..terms()
    });
    reader.translate(&Published::to_one(Event::Attached(Box::new(joined))));
    let frames = frames_of(reader.translate(&Published::to_one(Event::Prompt(
        PromptEvent::Closed {
            id: PromptId(Uuid::from_u128(0x53)),
            outcome: PromptOutcome::Canceled,
        },
    ))));
    let [frame] = frames.as_slice() else {
        panic!("one frame: {frames:#?}");
    };
    assert_eq!(frame.event_type, SseEventType::ElicitationResolved);
    assert_eq!(frame.data["outcome"], "canceled");
}

/// A reader attached again after its last event, still following the same turn, is not told
/// the turn started again.
#[test]
fn a_reader_attached_again_on_the_turn_it_follows_is_not_told_it_started_again() {
    let events = session_events(16, false);
    let snapshot = events.snapshot();
    let mut reader = Reader::new(ReaderTerms {
        reads_from: ReadFrom::Held,
        ..terms()
    });
    let first = frames_of(
        reader.translate(&Published::to_one(Event::Attached(Box::new(
            snapshot.clone(),
        )))),
    );
    assert_eq!(first[0].event_type, SseEventType::TurnStarted);
    reader.reads_again(ReadFrom::After(snapshot.event));
    let again =
        frames_of(reader.translate(&Published::to_one(Event::Attached(Box::new(snapshot)))));
    assert!(again.is_empty(), "{again:#?}");
}

// What the rest of a session's events become.

/// Every frame names its session, and the turn it is of: its own, else the turn in flight.
#[test]
fn every_frame_names_its_session_and_the_turn_in_flight() {
    let frames = told(terms(), vec![
        Event::Checklist(Vec::new()),
        Event::Turn(TurnEvent::Started(opening(
            TurnSource::Client,
            OpenedOn::Nothing,
        ))),
        Event::Context {
            used: 5,
            window: Some(0),
        },
        Event::Turn(TurnEvent::Ended(succeeded())),
        Event::Context {
            used: 6,
            window: Some(100),
        },
    ]);
    assert!(frames[0].data.get("turn_id").is_none(), "{:?}", frames[0]);
    assert_eq!(frames[0].data["session_id"], SESSION.to_string());
    assert_eq!(frames[2].data["turn_id"], TURN.to_string());
    assert!(
        frames[2].data.get("window").is_none(),
        "a window nothing measured is left out"
    );
    assert!(frames[4].data.get("turn_id").is_none(), "{:?}", frames[4]);
    assert_eq!(frames[4].data["window"], 100);
}

/// A user's message is told whole as it enters the conversation; a nudge as a nudge; a report
/// joining a message already told, by its report; a copy a compaction kept, not at all. Of the
/// frames one row makes, the last carries its id.
#[test]
fn a_user_row_is_told_by_what_it_is() {
    let nudge = user(vec![
        ContentBlock::Nudge {
            kind: NudgeKind::VisibleReply,
            text: "Answer.".to_string(),
        },
        report("t1"),
    ]);
    let mut reader = Reader::new(terms());
    let out = frames_of(reader.translate(&numbered(Event::Recorded(row(2, nudge, None)))));
    let kinds: Vec<_> = out.iter().map(|frame| frame.event_type.as_str()).collect();
    assert_eq!(kinds, ["turn.nudged", "task.reported"]);
    assert_eq!(out[0].data["kind"], "visible_reply");
    assert_eq!(out[0].id, None, "the earlier frame of a row carries no id");
    assert!(out[1].id.is_some(), "the last carries it");
    assert_eq!(out[1].data["task_ids"], json!(["t1"]));

    let results = row(
        3,
        user(vec![
            ContentBlock::ToolResult {
                tool_use_id: "tu_1".into(),
                content: Vec::new(),
                is_error: false,
                display: None,
            },
            report("t2"),
        ]),
        Some(Preview::Message(MessageRef(2))),
    );
    let out = frames_of(reader.translate(&numbered(Event::Recorded(results))));
    let kinds: Vec<_> = out.iter().map(|frame| frame.event_type.as_str()).collect();
    assert_eq!(kinds, ["task.reported"]);

    let mut copy = row(4, user(vec![words("kept")]), None);
    copy.written_in = Some(Uuid::from_u128(0x21));
    assert!(
        reader
            .translate(&numbered(Event::Recorded(copy)))
            .is_empty(),
        "a copy standing alone was told where it was said"
    );

    let joined = vec![
        Event::Recorded(row(
            5,
            Row::Join {
                rows: vec![RowPosition(1)..=RowPosition(1)],
            },
            None,
        )),
        Event::Recorded(row(6, user(vec![words("hi"), report("t3")]), None)),
        Event::Recorded(row(7, user(vec![words("later")]), None)),
    ];
    let kinds: Vec<_> = told(terms(), joined)
        .iter()
        .map(|frame| frame.event_type.as_str())
        .collect();
    assert_eq!(
        kinds,
        ["task.reported", "message.appended"],
        "the joined opening is told by what joined it; the message after it whole"
    );
}

/// A rewind is told as the history lists it, naming its session.
#[test]
fn a_rewind_is_told_as_the_history_lists_it() {
    let frame = one(Event::Recorded(row(
        8,
        Row::Rewind {
            rows: vec![RowPosition(2)..=RowPosition(5)],
            turns: 1,
        },
        None,
    )));
    assert_eq!(frame.event_type, SseEventType::ConversationRewound);
    assert_eq!(frame.data["type"], "rewind");
    assert_eq!(frame.data["ranges"], json!([{"from": 2, "through": 5}]));
    assert_eq!(frame.data["session_id"], SESSION.to_string());
}

/// An item's change is one frame an item: delivered, put off, given up on, a fire arrived; an
/// item sent and arriving, or taken into a turn, is no frame.
#[test]
fn an_inbox_change_is_told_as_what_became_of_the_item() {
    let mut delivered = sent_item();
    delivered.delivered_at = Some(Utc::now());
    let mut put_off = sent_item();
    put_off.not_before = Some(Utc::now());
    let mut given_up = sent_item();
    given_up.withdrawn_at = Some(Utc::now());
    given_up.failure = Some("waiting would not help".to_string());
    let failure = MekaError::Provider("broke".to_string());
    let mut appended = sent_item();
    appended.appended_at = Some(Utc::now());
    let frames = told(
        ReaderTerms {
            relay_provider_errors: true,
            ..terms()
        },
        vec![
            Event::Inbox(change(sent_item(), None)),
            Event::Inbox(change(appended, Some(InboxState::Pending))),
            Event::Inbox(change(delivered, Some(InboxState::Appended))),
            Event::Inbox(change(put_off.clone(), Some(InboxState::Pending)).failed(&failure)),
            Event::Inbox(InboxChange::withdrawn(given_up, Withdrawal::GivenUp).failed(&failure)),
            Event::Inbox(InboxChange::arrived(fire(), Some(Uuid::from_u128(0x31)))),
        ],
    );
    let kinds: Vec<_> = frames
        .iter()
        .map(|frame| frame.event_type.as_str())
        .collect();
    assert_eq!(kinds, [
        "inbox.delivered",
        "inbox.deferred",
        "inbox.failed",
        "schedule.fired"
    ]);
    let item = Uuid::from_u128(0x30).to_string();
    assert_eq!(frames[0].data["item_ids"], json!([item]));
    assert_eq!(frames[1].data["item_ids"], json!([item]));
    assert_eq!(
        frames[1].data["not_before"],
        put_off.not_before.expect("a time").to_rfc3339()
    );
    let (full, slim) = event_errors(&failure, true);
    assert_ne!(
        full, slim,
        "the feed's problem relays what the webhook's leaves out"
    );
    assert_eq!(frames[1].data["error"], full);
    assert_eq!(frames[2].data["item_id"], item);
    assert_eq!(frames[2].data["reason"], "waiting would not help");
    assert_eq!(frames[2].data["error"], full);
    assert_eq!(frames[3].data["schedule_id"], "sch_1");
    assert_eq!(frames[3].data["occurrences"], 2);
    assert_eq!(
        frames[3].data["replaces"],
        Uuid::from_u128(0x31).to_string()
    );
}

/// A prompt nobody could answer is said in this host's words, naming the remedy for why.
#[test]
fn a_prompt_nobody_could_answer_names_this_host_s_remedy() {
    let said = |unasked, because| {
        one(Event::Notice(Notice {
            level: NoticeLevel::Warn,
            text: "the runtime's words".to_string(),
            kind: NoticeKind::NobodyToAsk { unasked, because },
        }))
        .data["text"]
            .clone()
    };
    let approval = || Unasked::Approval {
        tool: "file_write".to_string(),
    };
    assert_eq!(
        said(approval(), Unanswerable::SessionTakesNone),
        meka_base::frontend::Notice::approval_refused_without_asking_because(
            "file_write",
            APPROVALS_DECLARED_OFF
        )
        .text
    );
    assert_eq!(
        said(approval(), Unanswerable::NobodyAttached),
        meka_base::frontend::Notice::approval_refused_without_asking_because(
            "file_write",
            NOBODY_ATTENDING
        )
        .text
    );
    let form = || Unasked::Form {
        server: "exa".to_string(),
    };
    assert_eq!(
        said(form(), Unanswerable::SessionTakesNone),
        meka_base::frontend::Notice::elicitation_declined("exa", ELICITATIONS_UNDECLARED).text
    );
    assert_eq!(
        said(form(), Unanswerable::NobodyAttached),
        meka_base::frontend::Notice::elicitation_declined("exa", NOBODY_ATTENDING).text
    );
    let advisory = one(Event::Notice(Notice {
        level: NoticeLevel::Info,
        text: "Compacted.".to_string(),
        kind: NoticeKind::StageDirection,
    }));
    assert_eq!(advisory.data["level"], "info");
    assert_eq!(advisory.data["text"], "Compacted.");
}

/// A turn's end says how it ended: how it stopped and what it spent, why it was stopped, or what
/// it failed on as the problem a response carries; each with the position and a fallback's
/// profile.
#[test]
fn a_turn_s_end_says_how_it_ended() {
    let mut finished = succeeded();
    finished.ending.profile = Some("backup".to_string());
    let (event_type, data) = terminal_parts(&finished, SESSION, false);
    assert_eq!(event_type, SseEventType::TurnFinished);
    assert_eq!(data["stop_reason"], "end_turn");
    assert_eq!(data["usage"]["input_tokens"], 7);
    assert_eq!(data["position"], 9);
    assert_eq!(data["profile"], "backup");
    assert!(data.get("refusal_text").is_none());

    let mut stopped = closing(TurnEnding::canceled(
        TurnUsage::default(),
        CancelReason::Client,
    ));
    stopped.prompt_withdrawn = true;
    let (event_type, data) = terminal_parts(&stopped, SESSION, false);
    assert_eq!(event_type, SseEventType::TurnCanceled);
    assert_eq!(data["reason"], "client");
    assert_eq!(data["message_withdrawn"], true);
    assert_eq!(data["position"], 9);

    let failure = MekaError::Provider("the upstream broke".to_string());
    let mut failed = closing(TurnEnding::failed(&failure, TurnUsage::default()));
    failed.failure = Some(Arc::new(failure.clone()));
    let (event_type, data) = terminal_parts(&failed, SESSION, false);
    assert_eq!(event_type, SseEventType::TurnFailed);
    let mut problem = json_of(
        ProblemDetail::for_error(&failure, false).instance(format!("/v1/sessions/{SESSION}/turns")),
        "a problem",
    );
    assert_eq!(data["error"], problem);
    assert_eq!(data["message_withdrawn"], false);
    // Read back with no live error, its record words it.
    failed.failure = None;
    let (_, data) = terminal_parts(&failed, SESSION, false);
    problem["detail"] = data["error"]["detail"].clone();
    assert_eq!(data["error"]["type"], problem["type"]);
    assert!(data["error"]["detail"].is_string(), "{data}");
}

/// A held turn that failed or was stopped answers the problem it ended on, with whether its
/// prompt was taken back; one that took a prompt back to join answers the join and what it
/// joined.
#[test]
fn a_held_turn_answers_its_problem_or_what_it_said() {
    let started = || {
        Event::Turn(TurnEvent::Started(opening(
            TurnSource::Client,
            OpenedOn::Nothing,
        )))
    };
    let mut stopped = closing(TurnEnding::canceled(
        TurnUsage::default(),
        CancelReason::Client,
    ));
    stopped.prompt_withdrawn = true;
    let problem = held(vec![started(), Event::Turn(TurnEvent::Ended(stopped))])
        .expect("answered")
        .expect_err("a problem");
    assert_eq!(problem.extensions["message_withdrawn"], true);
    assert_eq!(
        problem.type_uri,
        ProblemDetail::for_error(&MekaError::Interrupted, false).type_uri
    );
    let answer = held(vec![
        started(),
        Event::Recorded(row(1, user(vec![words("hi")]), None)),
        Event::Recorded(row(
            2,
            Row::Join {
                rows: vec![RowPosition(1)..=RowPosition(1)],
            },
            None,
        )),
        Event::Recorded(row(3, user(vec![words("hi"), words("and this")]), None)),
        Event::Recorded(Recorded {
            turn_id: Some(Uuid::from_u128(0x21)),
            ..row(4, user(vec![words("another turn's")]), None)
        }),
        Event::Turn(TurnEvent::Ended(succeeded())),
    ])
    .expect("answered")
    .expect("a turn that ran");
    let positions: Vec<_> = answer
        .messages
        .iter()
        .map(|message| message.position)
        .collect();
    assert_eq!(
        positions,
        [2, 3],
        "the prompt the join took is not read back"
    );
}

// The record a frame is read for.

fn live(state: SessionState) -> Live {
    Live {
        state,
        settings: None,
        prompts_open: 2,
        checklist: Vec::new(),
        gauge: ContextGauge::default(),
        turn: None,
        tasks_running: 0,
        children_at_work: 0,
    }
}

/// A resident root session's record says what its holder adds; a sub-agent's, and a dormant
/// session's, add none of it, and a sub-agent's run is what the event says.
#[test]
fn a_session_s_record_adds_what_its_holder_holds() {
    let busy = SessionState::Busy(Work::Turn {
        turn_id: TURN,
        source: TurnSource::Client,
    });
    let resident = Listed {
        record: record(None),
        live: Some(live(busy.clone())),
        inbox_pending: Some(3),
    };
    let response = session_response(&resident, None).expect("a row");
    assert!(response.turn_in_flight);
    assert_eq!(response.inbox_pending, Some(3));
    assert_eq!(response.requests_pending, Some(2));
    assert_eq!(response.checklist, Some(Vec::new()));
    assert_eq!(response.session.permission, Some(Permission::Workspace));
    assert!(response.session.approvals);
    assert_eq!(response.session.working_directory, Some("/work/now".into()));
    assert!(response.capabilities.supports_reasoning_stream);

    let worker = Listed {
        record: record(Some(Uuid::from_u128(0x9))),
        live: Some(live(busy)),
        inbox_pending: Some(3),
    };
    let response = session_response(&worker, None).expect("a row");
    assert!(response.turn_in_flight);
    assert_eq!(response.inbox_pending, None);
    assert_eq!(response.requests_pending, None);
    assert_eq!(response.checklist, None);
    assert_eq!(
        response.session.working_directory,
        Some("/work/then".into())
    );
    assert!(
        !session_response(&worker, Some(false))
            .expect("a row")
            .turn_in_flight
    );

    let dormant = Listed {
        record: record(None),
        live: None,
        inbox_pending: Some(3),
    };
    let response = session_response(&dormant, None).expect("a row");
    assert!(!response.turn_in_flight);
    assert_eq!(response.inbox_pending, None);

    let due = RecordDue {
        session: SESSION,
        event_type: SseEventType::SessionUpdated,
        id: Some(5),
        turn_in_flight: None,
        stamp: Some((SESSION, Some(TURN))),
    };
    let frame = due.frame(&dormant).expect("a frame");
    assert_eq!(frame.id, Some(5));
    assert_eq!(frame.data["turn_id"], TURN.to_string());
    assert_eq!(frame.data["id"], SESSION.to_string());
}

/// An item's error is stated as the problem a webhook is sent.
#[test]
fn an_item_s_error_is_stated_as_the_webhook_s_problem() {
    let error = MekaError::Provider("the upstream's own words".to_string());
    let stated = item_error_text(true)(&error);
    assert_eq!(stated, event_errors(&error, true).1.to_string());
    assert!(
        !stated.contains("the upstream's own words"),
        "the provider's text is never on an item: {stated}"
    );
}

// The process stream.

fn process(event: ProcessEvent) -> Published<ProcessEvent> {
    Published {
        id: Some(EventId(NEXT_ID.fetch_add(1, Ordering::SeqCst))),
        event: Arc::new(event),
    }
}

fn kinds_of(out: &[Out]) -> Vec<(&'static str, Option<bool>)> {
    out.iter()
        .map(|out| match out {
            Out::Frame(frame) => (frame.event_type.as_str(), None),
            Out::RecordDue(due) => (due.event_type.as_str(), due.turn_in_flight),
        })
        .collect()
}

/// The server feed tells every session's record and a root's turns and prompts; a sub-agent's
/// run is told by its record, its creation standing for the run it starts.
#[test]
fn the_server_feed_tells_records_and_a_root_s_turns_and_prompts() {
    let worker = Uuid::from_u128(0x9);
    let mut worker_record = record(Some(SESSION));
    if let Some(row) = &mut worker_record.row {
        row.id = worker;
    }
    let mut feed = ServerFeed::new(false);
    let mut out = Vec::new();
    for event in [
        ProcessEvent::SessionCreated(Box::new(record(None))),
        ProcessEvent::Turn {
            session: SESSION,
            event: TurnEvent::Started(opening(TurnSource::Client, OpenedOn::Nothing)),
        },
        ProcessEvent::Prompt {
            session: SESSION,
            event: PromptEvent::Opened(approval(0x60, json!({}))),
        },
        ProcessEvent::SessionCreated(Box::new(worker_record)),
        ProcessEvent::Child {
            session: SESSION,
            event: ChildEvent::Started {
                child: worker,
                call: "tu_1".to_string(),
                background: false,
            },
        },
        ProcessEvent::Turn {
            session: worker,
            event: TurnEvent::Started(opening(TurnSource::Parent, OpenedOn::Parent {
                parent: SESSION,
                call: Some("tu_1".to_string()),
            })),
        },
        ProcessEvent::Inbox {
            session: SESSION,
            change: change(sent_item(), None),
        },
        ProcessEvent::Child {
            session: SESSION,
            event: ChildEvent::Ended { child: worker },
        },
        ProcessEvent::Child {
            session: SESSION,
            event: ChildEvent::Started {
                child: worker,
                call: "tu_2".to_string(),
                background: false,
            },
        },
        ProcessEvent::Turn {
            session: SESSION,
            event: TurnEvent::Ended(succeeded()),
        },
        ProcessEvent::SessionDeleted { id: worker },
        ProcessEvent::Gap { missed: None },
    ] {
        out.extend(feed.translate(&process(event)));
    }
    assert_eq!(kinds_of(&out), [
        ("session.created", None),
        ("turn.started", None),
        ("approval.requested", None),
        ("session.created", None),
        ("session.updated", Some(false)),
        ("session.updated", Some(true)),
        ("turn.finished", None),
        ("session.deleted", None),
        ("feed.gap", None),
    ]);
    let Out::Frame(prompt) = &out[2] else {
        panic!("a frame");
    };
    assert_eq!(prompt.data["session_id"], SESSION.to_string());
    assert_eq!(prompt.data["turn_id"], TURN.to_string());
    let Out::Frame(gap) = &out[8] else {
        panic!("a frame");
    };
    assert!(gap.data.get("session_id").is_none());
}

fn task(status: TaskStatus) -> BackgroundTask {
    BackgroundTask {
        id: "task_1".to_string(),
        session_id: SESSION,
        tool: "shell_execute".to_string(),
        label: "echo SECRET".to_string(),
        status,
        outcome: None,
        scratchpad_entry: None,
        started_at: Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    }
}

/// The webhooks are told of a turn a client, the inbox or a schedule opened ending well or
/// failing, of a task's end once, of a fire queued, and of what became of a root session's items.
#[test]
fn the_webhooks_are_told_what_happened_to_which_session() {
    let mut webhooks = Webhooks::new(false);
    let mut deliveries = Vec::new();
    let mut delivered = sent_item();
    delivered.delivered_at = Some(Utc::now());
    for (source, ending) in [
        (TurnSource::Client, succeeded()),
        (
            TurnSource::Inbox,
            closing(TurnEnding::failed(
                &MekaError::Provider("broke".to_string()),
                TurnUsage::default(),
            )),
        ),
        (
            TurnSource::Schedule,
            closing(TurnEnding::canceled(
                TurnUsage::default(),
                CancelReason::Client,
            )),
        ),
        (TurnSource::Background, succeeded()),
        (TurnSource::Compaction, succeeded()),
    ] {
        deliveries.extend(webhooks.deliveries(&process(ProcessEvent::Turn {
            session: SESSION,
            event: TurnEvent::Started(opening(source, OpenedOn::Nothing)),
        })));
        if source == TurnSource::Client {
            deliveries.extend(webhooks.deliveries(&process(ProcessEvent::Inbox {
                session: SESSION,
                change: change(delivered.clone(), Some(InboxState::Appended)),
            })));
        }
        deliveries.extend(webhooks.deliveries(&process(ProcessEvent::Turn {
            session: SESSION,
            event: TurnEvent::Ended(ending),
        })));
    }
    for status in [
        TaskStatus::Running,
        TaskStatus::Completed,
        TaskStatus::Completed,
    ] {
        deliveries.extend(webhooks.deliveries(&process(ProcessEvent::Task(task(status)))));
    }
    deliveries.extend(webhooks.deliveries(&process(ProcessEvent::Inbox {
        session: SESSION,
        change: InboxChange::withdrawn(sent_item(), Withdrawal::Asked),
    })));
    deliveries.extend(webhooks.deliveries(&process(ProcessEvent::Inbox {
        session: SESSION,
        change: InboxChange::arrived(fire(), None),
    })));
    let events: Vec<_> = deliveries
        .iter()
        .map(|delivery| delivery.event.as_str())
        .collect();
    assert_eq!(events, [
        "inbox.delivered",
        "turn.finished",
        "turn.failed",
        "task.finished",
        "schedule.fired"
    ]);
    assert_eq!(deliveries[0].data["turn_id"], TURN.to_string());
    assert_eq!(deliveries[0].data["session_id"], SESSION.to_string());
    assert_eq!(
        deliveries[1].data,
        json!({ "turn_id": TURN, "session_id": SESSION })
    );
    assert_eq!(deliveries[3].claims.as_deref(), Some("task_1"));
    assert_eq!(
        deliveries[3].data,
        json!({
            "task_id": "task_1",
            "session_id": SESSION,
            "tool": "shell_execute",
            "status": "completed",
        })
    );
    assert!(deliveries[4].data.get("turn_id").is_none());

    // A sub-agent's items are its parent's business, and no delivery of their own.
    let worker = Uuid::from_u128(0x9);
    webhooks.deliveries(&process(ProcessEvent::Child {
        session: SESSION,
        event: ChildEvent::Started {
            child: worker,
            call: "tu_1".to_string(),
            background: false,
        },
    }));
    let mut workers = delivered;
    workers.session_id = worker;
    assert!(
        webhooks
            .deliveries(&process(ProcessEvent::Inbox {
                session: worker,
                change: change(workers, Some(InboxState::Appended)),
            }))
            .is_empty()
    );
}

/// An inbox change's delivery carries the error without the provider's text.
#[test]
fn an_inbox_delivery_carries_the_slim_problem() {
    let failure = MekaError::Provider("broke".to_string());
    let mut given_up = sent_item();
    given_up.withdrawn_at = Some(Utc::now());
    let mut webhooks = Webhooks::new(true);
    let out = webhooks.deliveries(&process(ProcessEvent::Inbox {
        session: SESSION,
        change: InboxChange::withdrawn(given_up, Withdrawal::GivenUp).failed(&failure),
    }));
    let [delivery] = out.as_slice() else {
        panic!("one delivery: {out:#?}");
    };
    assert_eq!(delivery.event, WebhookEvent::InboxFailed);
    assert_eq!(delivery.data["error"], event_errors(&failure, true).1);
}
