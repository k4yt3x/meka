use super::{
    testing::{Recorder, RecordingFrontend},
    *,
};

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
            subagent_id: None,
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

#[tokio::test]
async fn silent_frontend_emit_is_no_op_and_does_not_panic() {
    let frontend = SilentFrontend;
    frontend
        .emit(EngineEvent::TurnStarted {
            turn_id: Uuid::nil(),
        })
        .await;
    frontend
        .emit(EngineEvent::AssistantTextDelta("hello".to_string()))
        .await;
    frontend.emit(EngineEvent::TurnFinished).await;
}

#[tokio::test]
async fn silent_frontend_request_permission_denies() {
    let frontend = SilentFrontend;
    let outcome = frontend
        .request_permission(PermissionRequest {
            tool_name: "file_read".to_string(),
            primary_param: Some("/tmp/foo".to_string()),
            input: serde_json::json!({"path": "/tmp/foo"}),
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
            subagent_id: None,
        })
        .await;
    assert_eq!(outcome, PermissionOutcome::Deny);
}

/// The trait default is what every frontend without a prompt of its own answers with, so the
/// decline it makes on the user's behalf has to be said where that frontend says things. The
/// recorder does not override the method, so what it records is the default's doing.
#[tokio::test]
async fn the_default_elicitation_decline_is_announced_as_a_warn_notice() {
    let frontend = RecordingFrontend::new();
    let response = frontend
        .handle_elicitation(ElicitationPrompt {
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
    let events = frontend.events();
    assert!(
        matches!(
            events.as_slice(),
            [EngineEvent::Notice(notice)]
                if notice.level == NoticeLevel::Warn && notice.text.contains("'notion'")
        ),
        "the decline must be said once, at warn, naming the server: {events:?}"
    );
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

/// The activity record is a display aid; a panic that poisoned its lock elsewhere must not
/// blank the parent's view of the sub-agent for the rest of the run.
#[test]
fn activity_is_still_recorded_after_the_lock_was_poisoned() {
    let frontend = PermissionForwardingFrontend::new(
        Arc::new(SilentFrontend),
        Some("call-1".to_string()),
        None,
    );
    std::thread::scope(|scope| {
        let poisoner = scope.spawn(|| {
            let _held = frontend.activity.lock().expect("not yet poisoned");
            panic!("poison the activity lock");
        });
        assert!(poisoner.join().is_err(), "the panic is the point");
    });
    assert!(frontend.activity.is_poisoned());

    assert_eq!(
        frontend.record_activity("file_read: a.txt".to_string()),
        "file_read: a.txt"
    );
}

#[tokio::test]
async fn recording_frontend_records_events_in_order() {
    let frontend = RecordingFrontend::new();
    frontend
        .emit(EngineEvent::TurnStarted {
            turn_id: Uuid::nil(),
        })
        .await;
    frontend
        .emit(EngineEvent::AssistantTextDelta("hi".to_string()))
        .await;
    frontend.emit(EngineEvent::TurnFinished).await;
    let events = frontend.events();
    assert_eq!(events.len(), 3);
    assert!(matches!(events[0], EngineEvent::TurnStarted { .. }));
    assert!(matches!(events[1], EngineEvent::AssistantTextDelta(ref s) if s == "hi"));
    assert!(matches!(events[2], EngineEvent::TurnFinished));
}

#[tokio::test]
async fn recording_frontend_returns_configured_permission_outcome() {
    let frontend = RecordingFrontend::with_permission(PermissionOutcome::Deny);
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
}

/// A sub-agent's elicitation reaches the parent's frontend naming the sub-agent, as its
/// approval does, so a client can say whose tool is asking; one already named, a
/// grandchild's, is left alone.
#[tokio::test]
async fn permission_forwarding_frontend_names_the_sub_agent_on_an_elicitation() {
    struct Capturing(std::sync::Mutex<Option<ElicitationPrompt>>);

    #[async_trait]
    impl Frontend for Capturing {
        async fn emit(&self, _event: EngineEvent) {}

        async fn request_permission(&self, _request: PermissionRequest) -> PermissionOutcome {
            PermissionOutcome::Deny
        }

        async fn handle_elicitation(&self, prompt: ElicitationPrompt) -> ElicitationResponse {
            *crate::sync::lock(&self.0) = Some(prompt);
            ElicitationResponse::Decline
        }
    }

    let capturing = Arc::new(Capturing(std::sync::Mutex::new(None)));
    let delegate: Arc<dyn Frontend> = capturing.clone();
    let child = Uuid::new_v4();
    let forwarder = PermissionForwardingFrontend::new(delegate, None, Some(child));
    let prompt = |subagent_id| ElicitationPrompt {
        server_name: "notion".to_string(),
        kind: ElicitationKind::Url {
            url: "https://example.com/".to_string(),
        },
        message: "authorize?".to_string(),
        deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
        subagent_id,
    };
    let shown = |capturing: &Capturing| {
        crate::sync::lock(&capturing.0)
            .take()
            .expect("the prompt reached the delegate")
            .subagent_id
    };

    forwarder.handle_elicitation(prompt(None)).await;
    assert_eq!(shown(&capturing), Some(child));

    let grandchild = Uuid::new_v4();
    forwarder.handle_elicitation(prompt(Some(grandchild))).await;
    assert_eq!(shown(&capturing), Some(grandchild));
}

/// A sub-agent's frontend reaches the session its parent's reaches: an MCP server's question that
/// names no call takes the parent's call and the sub-agent's for one route.
#[test]
fn permission_forwarding_frontend_reaches_where_its_delegate_does() {
    struct Reaching(Uuid);

    #[async_trait]
    impl Frontend for Reaching {
        async fn emit(&self, _event: EngineEvent) {}

        async fn request_permission(&self, _request: PermissionRequest) -> PermissionOutcome {
            PermissionOutcome::Deny
        }

        fn prompts_reach(&self) -> Option<Uuid> {
            Some(self.0)
        }
    }

    let root = Uuid::new_v4();
    let forwarder =
        PermissionForwardingFrontend::new(Arc::new(Reaching(root)), None, Some(Uuid::new_v4()));
    assert_eq!(forwarder.prompts_reach(), Some(root));
}

#[tokio::test]
async fn permission_forwarding_frontend_drops_sub_agent_chrome() {
    // Sub-agent chrome (text, lifecycle, tool indicators) must NOT bubble up to the parent's
    // UI; the sub-agent's report flows back via the agent_spawn tool result instead.
    let recorder = Arc::new(RecordingFrontend::new());
    let delegate: Arc<dyn Frontend> = recorder.clone();
    let forwarder = PermissionForwardingFrontend::new(delegate, None, None);

    forwarder
        .emit(EngineEvent::TurnStarted {
            turn_id: Uuid::nil(),
        })
        .await;
    forwarder
        .emit(EngineEvent::AssistantTextDelta("ignored".into()))
        .await;

    assert!(
        recorder.events().is_empty(),
        "sub-agent chrome must not forward to the delegate",
    );
}

#[tokio::test]
async fn permission_forwarding_frontend_rolls_up_sub_agent_tool_calls() {
    let recorder = Arc::new(RecordingFrontend::new());
    let delegate: Arc<dyn Frontend> = recorder.clone();
    let forwarder = PermissionForwardingFrontend::new(delegate, Some("toolu_parent".into()), None);

    for (name, summary) in [
        ("file_read", Some("/etc/hosts".to_string())),
        ("file_find", Some("**/*.rs".to_string())),
        ("checklist_read", None),
    ] {
        forwarder
            .emit(EngineEvent::ToolCallStarted {
                id: format!("toolu_{name}"),
                name: name.to_string(),
                input: serde_json::json!({}),
                display_summary: summary,
                unparsed: None,
            })
            .await;
    }

    let events = recorder.events();
    assert_eq!(events.len(), 3, "one update per sub-agent tool call");
    // Each update carries the whole block, not a delta: ACP replaces tool call content.
    match &events[2] {
        EngineEvent::SubAgentActivity {
            tool_call_id,
            summary,
        } => {
            assert_eq!(tool_call_id, "toolu_parent");
            assert_eq!(
                summary,
                "file_read: /etc/hosts\nfile_find: **/*.rs\nchecklist_read"
            );
        }
        other => panic!("expected SubAgentActivity; got {other:?}"),
    }
}

#[tokio::test]
async fn permission_forwarding_frontend_caps_activity_lines() {
    let recorder = Arc::new(RecordingFrontend::new());
    let delegate: Arc<dyn Frontend> = recorder.clone();
    let forwarder = PermissionForwardingFrontend::new(delegate, Some("toolu_parent".into()), None);

    let total = PermissionForwardingFrontend::MAX_ACTIVITY_LINES + 5;
    for i in 0..total {
        forwarder
            .emit(EngineEvent::ToolCallStarted {
                id: format!("toolu_{i}"),
                name: "file_read".to_string(),
                input: serde_json::json!({}),
                display_summary: Some(format!("/file{i}")),
                unparsed: None,
            })
            .await;
    }

    let events = recorder.events();
    let EngineEvent::SubAgentActivity { summary, .. } = events.last().expect("an event") else {
        panic!("expected SubAgentActivity");
    };
    let lines: Vec<&str> = summary.lines().collect();
    assert_eq!(
        lines.len(),
        PermissionForwardingFrontend::MAX_ACTIVITY_LINES
    );
    assert_eq!(
        lines[0],
        format!(
            "file_read: /file{}",
            total - PermissionForwardingFrontend::MAX_ACTIVITY_LINES
        ),
        "the oldest lines are dropped, not the newest"
    );
}

#[tokio::test]
async fn permission_forwarding_frontend_without_tool_call_id_stays_silent() {
    // Outside a tool call there is nothing to correlate the activity with, so it is dropped
    // rather than sent against a guessed id.
    let recorder = Arc::new(RecordingFrontend::new());
    let delegate: Arc<dyn Frontend> = recorder.clone();
    let forwarder = PermissionForwardingFrontend::new(delegate, None, None);

    forwarder
        .emit(EngineEvent::ToolCallStarted {
            id: "toolu_1".into(),
            name: "file_read".into(),
            input: serde_json::json!({}),
            display_summary: Some("/etc/hosts".into()),
            unparsed: None,
        })
        .await;

    assert!(recorder.events().is_empty());
}

#[tokio::test]
async fn permission_forwarding_frontend_drops_nested_sub_agent_activity() {
    // A nested sub-agent's roll-up must not reach the parent: it already appears as a
    // `agent_spawn` line in this level's own record, and two writers on one tool call's
    // content would overwrite each other.
    let recorder = Arc::new(RecordingFrontend::new());
    let delegate: Arc<dyn Frontend> = recorder.clone();
    let forwarder = PermissionForwardingFrontend::new(delegate, Some("toolu_parent".into()), None);

    forwarder
        .emit(EngineEvent::SubAgentActivity {
            tool_call_id: "toolu_nested".into(),
            summary: "file_read: /deep".into(),
        })
        .await;

    assert!(recorder.events().is_empty());
}

/// The two events keyed by the sub-agent's own `tool_use_id` must not reach the parent's
/// client, which has never been told that id exists. Composing is the sharper case: the
/// `ToolCallStarted` that would close it is rolled up into a `SubAgentActivity` against the
/// parent's call, so a client pairing the two would hold an indicator open on an id it never
/// hears about again.
#[tokio::test]
async fn permission_forwarding_frontend_drops_events_keyed_by_sub_agent_call_id() {
    let recorder = Arc::new(RecordingFrontend::new());
    let delegate: Arc<dyn Frontend> = recorder.clone();
    let forwarder = PermissionForwardingFrontend::new(delegate, Some("toolu_parent".into()), None);

    forwarder
        .emit(EngineEvent::ToolCallComposing {
            id: "toolu_child".into(),
            name: "file_read".into(),
        })
        .await;
    forwarder
        .emit(EngineEvent::ToolCallOutputDelta {
            id: "toolu_child".into(),
            chunk: "building...".into(),
        })
        .await;

    assert!(recorder.events().is_empty());
}

/// A detached call's token is what frontend delegation must honor on that task.
///
/// `AcpFrontend::until_canceled` reads this before falling back to the session's cell. Without
/// it, a `session/cancel` on any later turn abandoned a background task's `fs/*` request
/// without sending it, contradicting `docs/book/src/usage/background.md`.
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

/// Notices are the one event that *does* forward through `PermissionForwardingFrontend`. Image
/// redaction during a sub-agent's provider call is a side effect the user needs to see, and the
/// sub-agent's report has no place to surface it.
#[tokio::test]
async fn permission_forwarding_frontend_forwards_notice() {
    let recorder = Arc::new(RecordingFrontend::new());
    let delegate: Arc<dyn Frontend> = recorder.clone();
    let forwarder = PermissionForwardingFrontend::new(delegate, None, None);
    forwarder
        .emit(EngineEvent::Notice(crate::frontend::Notice::info(
            "redacted 2 images",
        )))
        .await;
    let events = recorder.events();
    assert_eq!(events.len(), 1, "exactly one event should forward");
    match &events[0] {
        EngineEvent::Notice(notice) => {
            assert_eq!(notice.text, "redacted 2 images");
            assert_eq!(notice.level, crate::frontend::NoticeLevel::Info);
        }
        other => panic!("expected Notice, got {other:?}"),
    }
}

/// A stage direction is about the sub-agent's own turn: its checklist nudge, shown in the
/// parent's transcript, would read as a note on the parent's turn and the parent's list.
#[tokio::test]
async fn permission_forwarding_frontend_keeps_a_stage_direction_to_the_sub_agent() {
    let recorder = Arc::new(RecordingFrontend::new());
    let delegate: Arc<dyn Frontend> = recorder.clone();
    let forwarder = PermissionForwardingFrontend::new(delegate, None, None);
    forwarder
        .emit(EngineEvent::Notice(
            crate::frontend::Notice::checklist_nudged(1, 1, 3),
        ))
        .await;
    forwarder
        .emit(EngineEvent::Notice(
            crate::frontend::Notice::checklist_left_open(1, 3, false),
        ))
        .await;
    assert!(
        recorder.events().is_empty(),
        "the sub-agent's stage directions stay with its turn: {:?}",
        recorder.events()
    );
    forwarder
        .emit(EngineEvent::Notice(crate::frontend::Notice::warn(
            "an advisory",
        )))
        .await;
    assert_eq!(recorder.events().len(), 1, "an advisory still forwards");
}

#[tokio::test]
async fn permission_forwarding_frontend_delegates_request_permission() {
    let delegate: Arc<dyn Frontend> =
        Arc::new(RecordingFrontend::with_permission(PermissionOutcome::Allow));
    let forwarder = PermissionForwardingFrontend::new(delegate, None, None);
    let outcome = forwarder
        .request_permission(PermissionRequest {
            tool_name: "file_write".into(),
            primary_param: Some("/tmp/foo".into()),
            input: serde_json::json!({"path": "/tmp/foo"}),
            cancellation: tokio_util::sync::CancellationToken::new(),
            tool_call: None,
            subagent_id: None,
        })
        .await;
    assert_eq!(outcome, PermissionOutcome::Allow);
}

#[tokio::test]
async fn silent_frontend_default_delegate_methods_answer_local() {
    // Default impls signal "no delegate available, do it locally".
    let frontend = SilentFrontend;
    assert!(matches!(
        frontend
            .delegate_fs_read(Path::new("/tmp/x"), None, None)
            .await,
        Delegation::Local
    ));
    assert!(matches!(
        frontend.delegate_fs_write(Path::new("/tmp/x"), "hi").await,
        Delegation::Local
    ));
}

/// Test fixture that records what arguments each delegate method was called with, and lets the
/// test pick the response.
pub(super) struct DelegatingRecorder {
    pub(crate) fs_reads: Mutex<Vec<PathBuf>>,
    pub(crate) fs_writes: Mutex<Vec<(PathBuf, String)>>,
    pub(crate) fs_read_response: Mutex<Option<Delegation<String>>>,
    pub(crate) fs_write_response: Mutex<Option<Delegation<()>>>,
}

impl DelegatingRecorder {
    fn new() -> Self {
        Self {
            fs_reads: Mutex::new(Vec::new()),
            fs_writes: Mutex::new(Vec::new()),
            fs_read_response: Mutex::new(Some(Delegation::Served("from-delegate".to_string()))),
            fs_write_response: Mutex::new(Some(Delegation::Served(()))),
        }
    }
}

#[async_trait]
impl Frontend for DelegatingRecorder {
    async fn emit(&self, _event: EngineEvent) {}

    async fn request_permission(&self, _request: PermissionRequest) -> PermissionOutcome {
        PermissionOutcome::Allow
    }

    async fn delegate_fs_read(
        &self,
        path: &Path,
        _line: Option<u32>,
        _limit: Option<u32>,
    ) -> Delegation<String> {
        self.fs_reads.lock().unwrap().push(path.to_path_buf());
        self.fs_read_response
            .lock()
            .unwrap()
            .take()
            .unwrap_or(Delegation::Local)
    }

    async fn delegate_fs_write(&self, path: &Path, content: &str) -> Delegation<()> {
        self.fs_writes
            .lock()
            .unwrap()
            .push((path.to_path_buf(), content.to_string()));
        self.fs_write_response
            .lock()
            .unwrap()
            .take()
            .unwrap_or(Delegation::Local)
    }

    fn accepts_fs_writes(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn permission_forwarding_frontend_forwards_fs_read() {
    let recorder = Arc::new(DelegatingRecorder::new());
    let delegate: Arc<dyn Frontend> = recorder.clone();
    let forwarder = PermissionForwardingFrontend::new(delegate, None, None);
    let outcome = forwarder
        .delegate_fs_read(Path::new("/tmp/sub.txt"), None, None)
        .await
        .served()
        .expect("delegate result");
    assert_eq!(outcome, "from-delegate");
    assert_eq!(recorder.fs_reads.lock().unwrap().as_slice(), &[
        PathBuf::from("/tmp/sub.txt")
    ],);
}

#[tokio::test]
async fn permission_forwarding_frontend_forwards_fs_write() {
    let recorder = Arc::new(DelegatingRecorder::new());
    let delegate: Arc<dyn Frontend> = recorder.clone();
    let forwarder = PermissionForwardingFrontend::new(delegate, None, None);
    forwarder
        .delegate_fs_write(Path::new("/tmp/sub.txt"), "hi from sub-agent")
        .await
        .served()
        .expect("delegate result");
    let recorded = recorder.fs_writes.lock().unwrap().clone();
    assert_eq!(recorded, vec![(
        PathBuf::from("/tmp/sub.txt"),
        "hi from sub-agent".to_string()
    )]);
    assert!(
        forwarder.accepts_fs_writes(),
        "a sub-agent's edits read from where its writes land, as the parent's do"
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
            subagent_id: None,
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
