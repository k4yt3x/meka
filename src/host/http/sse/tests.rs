use super::*;

/// Reasoning the provider withheld reaches the feed as an event of its own, as the history
/// types the block, and only for a client that asked for reasoning.
#[test]
fn withheld_reasoning_is_its_own_event() {
    let capabilities = SessionCapabilities {
        supports_reasoning_stream: true,
        ..SessionCapabilities::default()
    };
    let Some((kind, data)) = translate(FrontendEvent::RedactedThinking, capabilities) else {
        panic!("a client that asked for reasoning hears of it");
    };
    assert_eq!(kind.as_str(), "thinking.redacted");
    assert_eq!(data, serde_json::json!({}));
    assert!(
        translate(
            FrontendEvent::RedactedThinking,
            SessionCapabilities::default()
        )
        .is_none()
    );
}

/// The opening is one shape on this API, the one `GET /history` reads back, and an image
/// attached to it is named by the hash the store files its bytes under, though the message in
/// hand still holds them inline.
#[test]
fn translate_message_appended_as_the_messages_endpoint_types_it() {
    use base64::Engine as _;
    let bytes = b"not really a png";
    let message = meka_base::conversation::Message::turn_opening(
        "[Context]",
        vec![meka_base::conversation::ContentBlock::Text {
            text: "look".into(),
            provider_fields: None,
        }],
        vec![meka_base::image::ImageSource::Base64 {
            media_type: "image/png".into(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        }],
    );
    let (event_type, data) = translate(
        FrontendEvent::MessageAppended {
            message,
            outcomes: Vec::new(),
            late: Vec::new(),
        },
        SessionCapabilities::default(),
    )
    .expect("translates");
    assert_eq!(event_type, SseEventType::MessageAppended);
    assert_eq!(event_type.as_str(), "message.appended");
    assert_eq!(data["role"], "user");
    assert_eq!(data["content"][0]["type"], "turn_context");
    assert_eq!(
        data["content"][1],
        serde_json::json!({"type": "text", "text": "look"})
    );
    assert_eq!(data["content"][2]["type"], "image");
    assert_eq!(data["content"][2]["media_type"], "image/png");
    assert_eq!(
        data["content"][2]["hash"],
        crate::store::content_hash(bytes),
        "{data}"
    );
}

/// The three compaction events name one compaction by id, the first with what set it going,
/// the second with the whole record, the third with why it did not land.
#[test]
fn translate_the_compaction_events_under_one_id() {
    use meka_base::conversation::{CompactionRecord, CompactionSource, CompactionTrigger};
    let (kind, data) = translate(
        FrontendEvent::CompactionStarted {
            id: "c1".to_string(),
            trigger: CompactionTrigger::Proactive,
        },
        SessionCapabilities::default(),
    )
    .expect("an event");
    assert_eq!(kind.as_str(), "context.compacting");
    assert_eq!(data["compaction_id"], "c1");
    assert_eq!(data["trigger"], "proactive");

    let (kind, data) = translate(
        FrontendEvent::Compacted {
            id: "c1".to_string(),
            record: CompactionRecord {
                trigger: CompactionTrigger::Proactive,
                source: CompactionSource::Checkpoint,
                memories_written: vec!["notes".to_string()],
                kept_recent: false,
                person_keeps_recent: None,
                written_summary: String::new(),
                checkpoint: Vec::new(),
                summarizer: Vec::new(),
            },
            generation: 2,
        },
        SessionCapabilities::default(),
    )
    .expect("an event");
    assert_eq!(kind.as_str(), "context.compacted");
    assert_eq!(data["compaction_id"], "c1");
    assert_eq!(data["trigger"], "proactive");
    assert_eq!(data["source"], "checkpoint");
    assert_eq!(data["memories_written"], serde_json::json!(["notes"]));
    assert_eq!(data["kept_recent"], false);
    assert!(
        data.get("person_keeps_recent").is_none(),
        "nobody asked for this one: {data}"
    );
    assert!(data.get("replaced_count").is_none());
    assert_eq!(data["generation"], 2);
    assert!(
        data.get("summary").is_none(),
        "the summary is on `GET /history`: {data}"
    );

    // A person's compaction says what they asked for, which is what tells a default
    // `/compact` from one that asked for a tail and found none fitting.
    for asked in [false, true] {
        let (_, data) = translate(
            FrontendEvent::Compacted {
                id: "c2".to_string(),
                record: CompactionRecord {
                    trigger: CompactionTrigger::Manual,
                    source: CompactionSource::Checkpoint,
                    memories_written: Vec::new(),
                    kept_recent: false,
                    person_keeps_recent: Some(asked),
                    written_summary: String::new(),
                    checkpoint: Vec::new(),
                    summarizer: Vec::new(),
                },
                generation: 3,
            },
            SessionCapabilities::default(),
        )
        .expect("an event");
        assert_eq!(data["person_keeps_recent"], asked, "{data}");
    }

    let (kind, data) = translate(
        FrontendEvent::CompactionFailed {
            id: "c1".to_string(),
            trigger: CompactionTrigger::Proactive,
            error: meka_base::error::RecordedFailure::Sentence("Interrupted".to_string()),
            interrupted: true,
        },
        SessionCapabilities::default(),
    )
    .expect("an event");
    assert_eq!(kind.as_str(), "context.compaction_failed");
    assert_eq!(data["compaction_id"], "c1");
    assert_eq!(data["interrupted"], true);
    assert_eq!(data["error"], "Interrupted");
}

/// A fire a tool call withdrew is said as any other withdrawal is, by the item's id.
#[test]
fn translate_inbox_withdrawn() {
    let item_id = uuid::Uuid::new_v4();
    let (event_type, data) = translate(
        FrontendEvent::InboxWithdrawn { item_id },
        SessionCapabilities::default(),
    )
    .expect("translates");
    assert_eq!(event_type.as_str(), "inbox.withdrawn");
    assert_eq!(data, serde_json::json!({ "item_id": item_id.to_string() }));
}

#[test]
fn translate_text_delta() {
    let event = FrontendEvent::AssistantTextDelta("hello".into());
    let (event_type, data) = translate(event, SessionCapabilities::default()).expect("translates");
    assert_eq!(event_type, SseEventType::AssistantTextDelta);
    assert_eq!(data["text"], "hello");
}

/// The composing event carries the name and nothing else, because nothing else has streamed
/// yet. A client pairs it with the `tool_call.executing` on the same id.
#[test]
fn translate_tool_call_composing() {
    let event = FrontendEvent::ToolCallComposing {
        id: "tu_1".into(),
        name: "file_read".into(),
    };
    let (event_type, data) = translate(event, SessionCapabilities::default()).expect("translates");
    assert_eq!(event_type, SseEventType::ToolCallComposing);
    assert_eq!(event_type.as_str(), "tool_call.composing");
    assert_eq!(data["id"], "tu_1");
    assert_eq!(data["name"], "file_read");
}

/// Output streams under the call's own id, so a client appends it to that call; the shape is
/// the coalesced chunk and nothing else.
#[test]
fn translate_tool_call_output_delta() {
    let event = FrontendEvent::ToolCallOutputDelta {
        id: "tu_1".into(),
        chunk: "one\ntwo\n".into(),
    };
    let (event_type, data) = translate(event, SessionCapabilities::default()).expect("translates");
    assert_eq!(event_type, SseEventType::ToolCallOutputDelta);
    assert_eq!(event_type.as_str(), "tool_call.output_delta");
    assert!(event_type.is_transient());
    assert_eq!(data["id"], "tu_1");
    assert_eq!(data["chunk"], "one\ntwo\n");
}

/// A sub-agent's activity is not an event on the parent's feed: its tool calls stream on the
/// sub-agent's own feed, where each is a full `tool_call.executing` with its arguments.
#[test]
fn translate_sub_agent_activity() {
    let event = FrontendEvent::SubAgentActivity {
        tool_call_id: "tu_1".into(),
        summary: "file_read: notes.txt\nfile_search: todo".into(),
    };
    assert!(translate(event, SessionCapabilities::default()).is_none());
}

#[test]
fn translate_tool_call_started() {
    let event = FrontendEvent::ToolCallStarted {
        id: "tu_1".into(),
        name: "file_read".into(),
        input: serde_json::json!({"path": "/etc/hosts"}),
        display_summary: Some("/etc/hosts".into()),
        unparsed: None,
    };
    let (event_type, data) = translate(event, SessionCapabilities::default()).expect("translates");
    assert_eq!(event_type, SseEventType::ToolCallExecuting);
    assert_eq!(data["id"], "tu_1");
    assert_eq!(data["display_summary"], "/etc/hosts");
}

/// A call without a label omits `display_summary` rather than sending `null`, like every
/// optional field on this API.
#[test]
fn translate_tool_call_started_without_a_summary_omits_it() {
    let event = FrontendEvent::ToolCallStarted {
        id: "tu_1".into(),
        name: "checklist_add".into(),
        input: serde_json::json!({}),
        display_summary: None,
        unparsed: None,
    };
    let (_, data) = translate(event, SessionCapabilities::default()).expect("translates");
    assert!(
        data.get("display_summary").is_none(),
        "an absent summary must be omitted, not null: {data}"
    );
}

/// A call that changed an entry carries the text before and after on its completion, an
/// absent side omitted rather than `null`; a call that changed nothing carries no field.
#[test]
fn translate_tool_call_completed_carries_the_change() {
    let completed = |metadata| FrontendEvent::ToolCallCompleted {
        id: "tu_1".into(),
        name: "memory_write".into(),
        is_error: false,
        content: vec![meka_base::conversation::ToolResultContent::Text {
            text: "Saved".into(),
        }],
        metadata,
        display: None,
    };
    let translated = |metadata| {
        translate(completed(metadata), SessionCapabilities::default()).expect("translates")
    };
    let (event_type, data) = translated(Some(meka_base::frontend::ToolOutputMetadata::Diff {
        path: None,
        old_text: None,
        new_text: Some("---\ndescription: d\n---\n\nbody\n".into()),
    }));
    assert_eq!(event_type, SseEventType::ToolCallCompleted);
    assert_eq!(data["change"]["new"], "---\ndescription: d\n---\n\nbody\n");
    assert!(
        data["change"].get("path").is_none() && data["change"].get("old").is_none(),
        "a memory has no file and a create no before: {data}"
    );
    let (_, data) = translated(Some(meka_base::frontend::ToolOutputMetadata::Diff {
        path: Some("/s/demo/SKILL.md".into()),
        old_text: Some("gone\n".into()),
        new_text: None,
    }));
    assert_eq!(data["change"]["path"], "/s/demo/SKILL.md");
    assert_eq!(data["change"]["old"], "gone\n");
    assert!(
        data["change"].get("new").is_none(),
        "a delete has no after: {data}"
    );
    let (_, data) = translated(None);
    assert!(
        data.get("change").is_none(),
        "a call that changed nothing carries no field: {data}"
    );
}

/// An MCP call's progress reaches a streaming client as its own event, keyed to the call, with
/// the fields a server did not send left out rather than sent as `null`.
#[test]
fn translate_mcp_progress_as_a_tool_call_progress_event() {
    let event = FrontendEvent::McpProgress(ProgressUpdate {
        server_name: "exa".into(),
        tool_name: "web_search_exa".into(),
        tool_use_id: "tu_1".into(),
        progress: 3.0,
        total: None,
        message: Some("fetching".into()),
    });
    let (event_type, data) = translate(event, SessionCapabilities::default()).expect("translates");
    assert_eq!(event_type, SseEventType::ToolCallProgress);
    assert_eq!(event_type.as_str(), "tool_call.progress");
    assert_eq!(
        data,
        serde_json::json!({
            "id": "tu_1",
            "progress": 3.0,
            "message": "fetching",
        })
    );
}

#[test]
fn translate_session_started_drops() {
    let event = FrontendEvent::SessionStarted {
        id: uuid::Uuid::nil(),
    };
    assert!(translate(event, SessionCapabilities::default()).is_none());
}

#[test]
fn translate_thinking_block_drops_when_capability_disabled() {
    let event = FrontendEvent::ThinkingBlock {
        content: "musing".into(),
    };
    let capabilities = SessionCapabilities {
        supports_reasoning_stream: false,
        ..Default::default()
    };
    assert!(translate(event, capabilities).is_none());
}

#[test]
fn translate_thinking_delta_emits_when_capability_enabled() {
    let capabilities = SessionCapabilities {
        supports_reasoning_stream: true,
        ..Default::default()
    };
    let (event_type, data) =
        translate(FrontendEvent::ThinkingDelta("musing".into()), capabilities).expect("translates");
    assert_eq!(event_type, SseEventType::ThinkingDelta);
    assert_eq!(data["text"], "musing");
}

/// The deltas above already carried the block's text, and the agent emits them for every block
/// that has any, so forwarding the block as well would put the reasoning on the wire twice.
#[test]
fn translate_drops_the_whole_thinking_block_the_deltas_already_carried() {
    let capabilities = SessionCapabilities {
        supports_reasoning_stream: true,
        ..Default::default()
    };
    assert!(
        translate(
            FrontendEvent::ThinkingBlock {
                content: "musing".into(),
            },
            capabilities,
        )
        .is_none()
    );
}

/// A feed's ids rise one at a time, and a feed started after another, the same session's
/// next incarnation, starts above every id the earlier one issued.
#[test]
fn event_ids_rise_and_a_later_feed_starts_above_an_earlier_one() {
    let earlier = EventIdGenerator::default();
    let first = earlier.next();
    assert_eq!(first, earlier.origin());
    assert_eq!(earlier.next(), first + 1);
    let last = earlier.next();
    let later = EventIdGenerator::default();
    assert!(later.next() > last);
}
