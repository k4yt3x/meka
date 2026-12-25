use super::*;

/// The nudge's stage direction arrives between two replies as a chunk without a `messageId`,
/// which an editor joins to the message beside it, so it carries paragraph breaks and stays a
/// chunk whatever the client renders; an advisory is a `notice` at its level's severity for a
/// client that renders one, else its `[Meka]` line, a chunk without a `messageId` either.
#[test]
fn a_stage_direction_is_a_paragraph_of_its_own_and_an_advisory_a_notice_where_rendered() {
    let update = |notice: &meka_base::ports::Notice, renders_notices: bool| {
        serde_json::to_value(crate::messages::notice_update(notice, renders_notices))
            .expect("serializes")
    };
    let nudged = update(&meka_base::ports::Notice::checklist_nudged(1, 1, 3), true);
    assert_eq!(nudged["sessionUpdate"], "agent_message_chunk", "{nudged}");
    assert_eq!(
        nudged["content"]["text"],
        "\n\n(Checklist: 1 open item, continuing, nudge 1 of 3)\n\n"
    );
    assert_eq!(nudged.get("messageId"), None, "{nudged}");
    let chunk = update(
        &meka_base::ports::Notice::info("context is filling up"),
        false,
    );
    assert_eq!(chunk["sessionUpdate"], "agent_message_chunk", "{chunk}");
    assert_eq!(chunk["content"]["text"], "[Meka] context is filling up");
    assert_eq!(chunk.get("messageId"), None, "{chunk}");
    let warned = update(
        &meka_base::ports::Notice::warn("the provider retried"),
        false,
    );
    assert_eq!(
        warned["content"]["text"],
        "[Meka warn] the provider retried"
    );
    let notice = update(
        &meka_base::ports::Notice::info("context is filling up"),
        true,
    );
    assert_eq!(notice["sessionUpdate"], "notice", "{notice}");
    assert_eq!(notice["severity"], "info");
    assert_eq!(notice["title"], "context is filling up");
    assert_eq!(notice.get("description"), None, "{notice}");
    let warning = update(
        &meka_base::ports::Notice::warn("the provider retried"),
        true,
    );
    assert_eq!(warning["severity"], "warning", "{warning}");
    assert_eq!(warning["title"], "the provider retried");
}

#[test]
fn checklist_to_plan_maps_status_and_priority() {
    let items = vec![
        ChecklistItem {
            id: 1,
            text: "first".to_string(),
            status: ChecklistStatus::Pending,
            reason: None,
            task: None,
        },
        ChecklistItem {
            id: 2,
            text: "second".to_string(),
            status: ChecklistStatus::InProgress,
            reason: None,
            task: None,
        },
        ChecklistItem {
            id: 3,
            text: "third".to_string(),
            status: ChecklistStatus::Deferred,
            reason: Some("waiting on Sam".to_string()),
            task: None,
        },
    ];
    let entries = checklist_to_plan(&items);
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].content, "first");
    assert_eq!(entries[0].status, PlanEntryStatus::Pending);
    assert_eq!(entries[1].status, PlanEntryStatus::InProgress);
    assert_eq!(
        entries[2].status,
        PlanEntryStatus::Pending,
        "deferred is still open"
    );
    assert_eq!(entries[2].content, "third (deferred: waiting on Sam)");
    // Meka tracks no per-item priority, so every entry is Medium.
    assert!(
        entries
            .iter()
            .all(|entry| entry.priority == PlanEntryPriority::Medium)
    );
}

/// A replay sends a reply's words and reasoning as the live turn sent them, each a chunk of the
/// reply's message: a refusal's words as the model's, nothing for a part with nothing to read,
/// and a thought that follows another starting apart from it.
#[test]
fn a_replay_sends_what_a_reply_holds_as_the_live_turn_did() {
    use meka_base::conversation::{ContentBlock, ReasoningPart};
    let blocks = [
        ContentBlock::Thinking {
            parts: vec![ReasoningPart::reasoning("")],
            opaque: None,
            provider_fields: None,
        },
        ContentBlock::Thinking {
            parts: vec![ReasoningPart::reasoning("Weighing it.")],
            opaque: None,
            provider_fields: None,
        },
        ContentBlock::RedactedThinking {
            data: "SEALED".to_string(),
            provider_fields: None,
        },
        ContentBlock::Text {
            text: "  ".to_string(),
            provider_fields: None,
        },
        ContentBlock::Refusal {
            text: "I can't help with that.".to_string(),
            provider_fields: None,
        },
    ];
    let mut after_thought = false;
    let message_id = MessageId::new("m1");
    let said: Vec<serde_json::Value> = blocks
        .iter()
        .filter_map(|block| reply_update(block, &message_id, &mut after_thought))
        .map(|update| serde_json::to_value(update).expect("serializes"))
        .collect();
    let chunks: Vec<(&str, &str, &str)> = said
        .iter()
        .map(|update| {
            (
                update["sessionUpdate"].as_str().expect("a kind"),
                update["content"]["text"].as_str().expect("text"),
                update["messageId"].as_str().expect("its message"),
            )
        })
        .collect();
    assert_eq!(chunks, [
        ("agent_thought_chunk", "Weighing it.", "m1"),
        ("agent_thought_chunk", "\n\n[redacted thinking]", "m1"),
        ("agent_message_chunk", "I can't help with that.", "m1"),
    ]);
}
