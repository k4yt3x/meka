use super::{testing::Recorder, *};

/// With nobody attending, an approval is refused and an elicitation declined, since nobody could
/// answer either; a file is the disk's; and nothing told is kept, so a retry shows nobody anything
/// twice.
#[tokio::test]
async fn nobody_attending_refuses_approvals_declines_elicitations_and_leaves_files_to_the_disk() {
    let nobody = Unattended;
    nobody
        .emit(EngineEvent::ThinkingDelta("hmm".to_string()))
        .await;
    assert!(nobody.may_retry_silently());
    let outcome = nobody
        .approve(PermissionRequest {
            tool_name: "file_write".to_string(),
            primary_param: Some("notes.txt".to_string()),
            input: serde_json::json!({"path": "notes.txt", "content": "words"}),
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
        })
        .await;
    assert_eq!(outcome, PermissionOutcome::Deny);
    let response = nobody
        .elicit(ElicitationPrompt {
            server_name: "notion".to_string(),
            kind: ElicitationKind::Url {
                url: "https://example.com/".to_string(),
            },
            message: "authorize?".to_string(),
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            subagent_id: None,
        })
        .await;
    assert!(
        matches!(response, ElicitationResponse::Decline),
        "{response:?}"
    );
    let read = nobody.read(Path::new("notes.txt"), None, None).await;
    assert!(matches!(read, Delegation::Local), "{read:?}");
    let wrote = nobody.write(Path::new("notes.txt"), "words").await;
    assert!(matches!(wrote, Delegation::Local), "{wrote:?}");
    assert!(!nobody.accepts_writes());
}

/// A sticky answer covers the tool, not the call.
#[test]
fn a_sticky_answer_covers_every_later_call_to_the_tool() {
    let sticky = StickyApprovals::default();
    assert_eq!(sticky.remembered("file_write"), None);
    sticky.remember_allow("file_write");
    sticky.remember_deny("shell_execute");
    assert_eq!(
        sticky.remembered("file_write"),
        Some(PermissionOutcome::Allow)
    );
    assert_eq!(
        sticky.remembered("shell_execute"),
        Some(PermissionOutcome::Deny)
    );
    assert_eq!(sticky.remembered("file_read"), None);
}

/// A detached call's token is the one its questions and its file requests honor on that task.
///
/// The runtime's asker reads it where no turn runs on the task, so a stop of a later turn does not
/// abandon a background task's `fs/*` request, as `docs/book/src/usage/background.md` promises.
#[tokio::test]
async fn a_scoped_call_token_overrides_the_ambient_one() {
    assert!(
        current_call_cancellation().is_none(),
        "an ordinary turn has no per-call token, so the frontend falls back to the session's"
    );

    let call = tokio_util::sync::CancellationToken::new();
    let seen = scope_call_cancellation(call.clone(), async {
        let inside = current_call_cancellation().expect("the detached call publishes its token");
        assert!(!inside.is_cancelled());
        call.cancel();
        inside.is_cancelled()
    })
    .await;
    assert!(
        seen,
        "the token seen inside the scope must be the call's own"
    );

    assert!(
        current_call_cancellation().is_none(),
        "the scope must not leak past the call"
    );
}

/// A recorder keeps what it is told, in the order it is told.
#[tokio::test]
async fn a_recorder_records_events_in_order() {
    let recorder = Recorder::new();
    recorder
        .emit(EngineEvent::TurnStarted {
            turn_id: Uuid::nil(),
        })
        .await;
    recorder
        .emit(EngineEvent::AssistantTextDelta("hi".to_string()))
        .await;
    recorder.emit(EngineEvent::TurnFinished).await;
    let events = recorder.events();
    assert_eq!(events.len(), 3);
    assert!(matches!(events[0], EngineEvent::TurnStarted { .. }));
    assert!(matches!(events[1], EngineEvent::AssistantTextDelta(ref s) if s == "hi"));
    assert!(matches!(events[2], EngineEvent::TurnFinished));
}

/// A recorder answers every approval with the outcome it was made with, and records the tool it was
/// asked about.
#[tokio::test]
async fn a_recorder_answers_approvals_with_its_outcome_and_records_the_tool() {
    let recorder = Recorder::with_permission(PermissionOutcome::Deny);
    let outcome = recorder
        .approve(PermissionRequest {
            tool_name: "shell_execute".to_string(),
            primary_param: Some("rm -rf /".to_string()),
            input: serde_json::json!({"command": "rm -rf /"}),
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
        })
        .await;
    assert_eq!(outcome, PermissionOutcome::Deny);
    assert_eq!(recorder.permission_requests(), vec!["shell_execute"]);
}

/// A recorder declines an elicitation, since nothing here can show one, and says so among its
/// events, at warn and naming the server, as a surface says a decline it makes for the person.
#[tokio::test]
async fn a_recorder_records_the_decline_of_an_elicitation() {
    let recorder = Recorder::new();
    let response = recorder
        .elicit(ElicitationPrompt {
            server_name: "notion".to_string(),
            message: "authorize?".to_string(),
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            subagent_id: None,
            kind: ElicitationKind::Url {
                url: "https://example.com/".to_string(),
            },
        })
        .await;
    assert!(matches!(response, ElicitationResponse::Decline));
    let events = recorder.events();
    assert!(
        matches!(
            events.as_slice(),
            [EngineEvent::Notice(notice)]
                if notice.level == NoticeLevel::Warn && notice.text.contains("'notion'")
        ),
        "the decline is said once, at warn, naming the server: {events:?}"
    );
}
