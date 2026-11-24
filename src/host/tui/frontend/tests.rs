use std::sync::Arc;

use super::*;

/// A stop during an approval prompt ends the prompt as canceled rather than waiting for the
/// answer the user is no longer giving.
#[tokio::test]
async fn a_stopped_turn_withdraws_its_approval_prompt() {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let frontend = TuiFrontend::new(Ui::new(sender));
    let cancellation = tokio_util::sync::CancellationToken::new();
    cancellation.cancel();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        frontend.request_permission(PermissionRequest {
            tool_name: "file_write".to_string(),
            primary_param: Some("/tmp/x".to_string()),
            input: serde_json::json!({"path": "/tmp/x"}),
            cancellation,
            tool_call: None,
            subagent_id: None,
        }),
    )
    .await
    .expect("a canceled turn must not wait on the prompt");
    assert_eq!(outcome, PermissionOutcome::Canceled);
    // The question was still put to the screen, which has one to withdraw.
    assert!(matches!(receiver.try_recv(), Ok(UiEvent::Approval(_))));
}

/// An `always` answer covers the next call to the tool without asking again, and a session
/// change forgets it.
#[tokio::test]
async fn an_always_answer_covers_the_next_call_until_the_session_changes() {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let frontend = Arc::new(TuiFrontend::new(Ui::new(sender)));
    let request = || PermissionRequest {
        tool_name: "shell_execute".to_string(),
        primary_param: None,
        input: serde_json::json!({"command": "ls"}),
        cancellation: tokio_util::sync::CancellationToken::new(),
        tool_call: None,
        subagent_id: None,
    };
    let asking = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        async move { frontend.request_permission(request()).await }
    });
    let Some(UiEvent::Approval(question)) = receiver.recv().await else {
        panic!("the screen is asked");
    };
    question
        .responder
        .send(ApprovalDecision::AllowAlways)
        .expect("answered");
    assert_eq!(asking.await.expect("joined"), PermissionOutcome::Allow);
    assert_eq!(
        frontend.request_permission(request()).await,
        PermissionOutcome::Allow,
        "the second call is not asked"
    );
    assert!(receiver.try_recv().is_err(), "nothing reached the screen");
    frontend
        .emit(FrontendEvent::SessionStarted {
            id: uuid::Uuid::new_v4(),
        })
        .await;
    let asking = tokio::spawn({
        let frontend = Arc::clone(&frontend);
        async move { frontend.request_permission(request()).await }
    });
    receiver.recv().await.expect("the session start");
    assert!(
        matches!(receiver.recv().await, Some(UiEvent::Approval(_))),
        "a new session asks again"
    );
    asking.abort();
}
