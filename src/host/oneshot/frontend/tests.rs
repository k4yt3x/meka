use super::*;

fn text(words: &str) -> FrontendEvent {
    FrontendEvent::AssistantTextDelta(words.to_string())
}

fn call() -> FrontendEvent {
    FrontendEvent::ToolCallStarted {
        id: "t1".into(),
        name: "schedule_list".into(),
        input: serde_json::json!({}),
        display_summary: None,
        unparsed: None,
    }
}

async fn answer_after(events: Vec<FrontendEvent>) -> String {
    let frontend = PlainFrontend::new();
    for event in events {
        frontend.emit(event).await;
    }
    frontend.answer()
}

/// The answer is the block after the last tool call, whole, and nothing before it.
#[tokio::test]
async fn the_answer_is_the_last_text_block() {
    let answer = answer_after(vec![
        text("Let me "),
        text("check."),
        call(),
        text("Nothing "),
        text("is due."),
    ])
    .await;
    assert_eq!(answer, "Nothing is due.");
}

/// A turn that ends on a tool call keeps the block before it, so an answer is never lost to a
/// call that said nothing after itself.
#[tokio::test]
async fn a_turn_ending_on_a_call_keeps_the_block_before_it() {
    assert_eq!(answer_after(vec![text("Done."), call()]).await, "Done.");
    assert_eq!(answer_after(vec![call()]).await, "");
}

/// A nudge ends a block as a call does: what the model writes after it is the answer.
#[tokio::test]
async fn a_nudge_starts_a_new_block() {
    let nudge = FrontendEvent::Nudged {
        kind: meka_base::conversation::NudgeKind::Checklist,
        text: String::new(),
    };
    assert_eq!(
        answer_after(vec![text("Planned."), nudge, text("Finished.")]).await,
        "Finished."
    );
}

/// There is nobody to ask, so a call that needs approval is denied, and the refusal is not
/// mistaken for text the model wrote.
#[tokio::test]
async fn a_call_nobody_can_approve_is_denied() {
    let frontend = PlainFrontend::new();
    let outcome = frontend
        .request_permission(PermissionRequest {
            tool_name: "shell_execute".to_string(),
            primary_param: Some("rm -rf /".to_string()),
            input: serde_json::json!({"command": "rm -rf /"}),
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
            subagent_id: None,
        })
        .await;
    assert_eq!(outcome, PermissionOutcome::Deny);
    assert_eq!(frontend.answer(), "");
}

/// Same for a server's question: declined, and no part of the answer.
#[tokio::test]
async fn an_elicitation_nobody_can_answer_is_declined() {
    let frontend = PlainFrontend::new();
    let response = frontend
        .handle_elicitation(ElicitationPrompt {
            server_name: "notion".to_string(),
            message: "authorize?".to_string(),
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            subagent_id: None,
            kind: meka_base::frontend::ElicitationKind::Url {
                url: "https://example.com/".to_string(),
            },
        })
        .await;
    assert!(matches!(response, ElicitationResponse::Decline));
    assert_eq!(frontend.answer(), "");
}
