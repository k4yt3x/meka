use std::sync::Arc;

use meka_base::frontend::{Asks, EngineEvent, testing::Recorder};

use super::*;

/// A token as rmcp mints it for a request: a number.
/// A call bound no test reaches.
fn far() -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(3600)
}

fn minted(number: i64) -> ProgressToken {
    ProgressToken(NumberOrString::Number(number))
}

/// A caller whose events `recorder` records and whose questions it answers.
fn caller(recorder: &Arc<Recorder>) -> Caller {
    Caller {
        events: recorder.clone(),
        asks: recorder.clone(),
    }
}

/// A caller whose questions `asks` answers, what it says told to nobody.
fn asked_by(asks: Arc<dyn Asks>) -> Caller {
    Caller {
        events: Arc::new(meka_base::frontend::Unattended),
        asks,
    }
}

/// The progress messages `recorder` was shown, in order.
fn progress_messages(recorder: &Recorder) -> Vec<(String, Option<String>)> {
    recorder
        .events()
        .iter()
        .filter_map(|event| match event {
            EngineEvent::McpProgress(update) => {
                Some((update.tool_name.clone(), update.message.clone()))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn guard_cleans_up_on_drop() {
    let registry = ProgressRegistry::default();
    let token = minted(1);
    {
        let _guard = registry.register(&token, "srv".into(), "tool".into(), None, None, far());
        assert!(
            registry.is_registered("srv", &token),
            "token missing from registry while guard is still alive"
        );
    }
    assert!(
        !registry.is_registered("srv", &token),
        "the token lingered after the guard dropped: ProgressGuard::drop didn't clean up"
    );
}

#[tokio::test]
async fn dispatch_without_registration_is_noop() {
    let registry = ProgressRegistry::default();
    registry
        .dispatch(
            "srv",
            ProgressNotificationParam::new(
                ProgressToken(NumberOrString::String(Arc::from("unknown"))),
                1.0,
            ),
        )
        .await;
    // If it didn't panic we're fine.
}

/// The new contract: progress dispatch routes through the per-call frontend stored on the
/// registry entry, not a process-global sink. This proves session A's frontend can receive an
/// update while a hypothetical session B running the same test concurrently doesn't.
#[tokio::test]
async fn dispatch_forwards_to_per_call_frontend() {
    let recorder: Arc<Recorder> = Arc::new(Recorder::new());
    let frontend = caller(&recorder);

    let registry = ProgressRegistry::default();
    let _guard = registry.register(
        &minted(7),
        "srv".into(),
        "tool".into(),
        Some("tu-1".into()),
        Some(frontend),
        far(),
    );

    // The token as a server echoes it: the number rmcp minted, unchanged.
    registry
        .dispatch(
            "srv",
            ProgressNotificationParam::new(minted(7), 0.5)
                .with_total(1.0)
                .with_message("halfway"),
        )
        .await;

    let events = recorder.events();
    let update = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::McpProgress(update) => Some(update),
            _ => None,
        })
        .next_back()
        .expect("frontend should have received exactly one McpProgress");
    assert_eq!(update.tool_use_id, "tu-1");
    assert_eq!(update.progress, 0.5);
    assert_eq!(update.message.as_deref(), Some("halfway"));
}

/// A call with no live view open on it, one in the background, shows no progress: a screen
/// would draw it on whichever call is running. Its frontend stays on the entry, where an
/// elicitation finds it.
#[tokio::test]
async fn a_call_with_no_live_view_shows_no_progress() {
    let recorder: Arc<Recorder> = Arc::new(Recorder::new());
    let frontend = caller(&recorder);
    let registry = ProgressRegistry::default();
    let _guard = registry.register(
        &minted(7),
        "srv".into(),
        "tool".into(),
        None,
        Some(frontend),
        far(),
    );

    registry
        .dispatch("srv", ProgressNotificationParam::new(minted(7), 0.5))
        .await;

    assert!(
        !recorder
            .events()
            .iter()
            .any(|event| matches!(event, EngineEvent::McpProgress(_))),
        "{:?}",
        recorder.events()
    );
    assert!(matches!(
        registry.elicitation_route("srv"),
        ElicitationRoute::To { .. }
    ));
}

/// Multi-session isolation: two concurrent calls with distinct frontends must each receive
/// only their own progress updates. This is the property that makes per-session ACP routing
/// safe: session A's MCP server progress can't leak to session B.
#[tokio::test]
async fn dispatch_isolates_concurrent_calls() {
    let recorder_a: Arc<Recorder> = Arc::new(Recorder::new());
    let recorder_b: Arc<Recorder> = Arc::new(Recorder::new());
    let frontend_a = caller(&recorder_a);
    let frontend_b = caller(&recorder_b);

    let registry = ProgressRegistry::default();
    let _guard_a = registry.register(
        &minted(1),
        "srv".into(),
        "tool-a".into(),
        Some("ta".into()),
        Some(frontend_a),
        far(),
    );
    let _guard_b = registry.register(
        &minted(2),
        "srv".into(),
        "tool-b".into(),
        Some("tb".into()),
        Some(frontend_b),
        far(),
    );

    registry
        .dispatch(
            "srv",
            ProgressNotificationParam::new(minted(1), 1.0).with_message("for-a"),
        )
        .await;
    // A server that writes the number back as a string names the same call.
    registry
        .dispatch(
            "srv",
            ProgressNotificationParam::new(
                ProgressToken(NumberOrString::String(Arc::from("2"))),
                2.0,
            )
            .with_message("for-b"),
        )
        .await;

    assert_eq!(
        progress_messages(&recorder_a),
        vec![("tool-a".to_string(), Some("for-a".to_string()))],
        "frontend A must receive only its own update"
    );
    assert_eq!(
        progress_messages(&recorder_b),
        vec![("tool-b".to_string(), Some("for-b".to_string()))],
        "frontend B must receive only its own update"
    );
}

/// rmcp mints tokens from a counter that starts at zero on every connection, so two servers
/// with calls in flight share numbers. Each server's call keeps its own entry: a notification
/// finds the call on the server it came from, an elicitation finds that server's frontend,
/// and one call ending leaves the other's entry standing.
#[tokio::test]
async fn a_token_names_a_request_only_beside_its_server() {
    let recorder_a: Arc<Recorder> = Arc::new(Recorder::new());
    let recorder_b: Arc<Recorder> = Arc::new(Recorder::new());
    let frontend_a = caller(&recorder_a);
    let frontend_b = caller(&recorder_b);

    let registry = ProgressRegistry::default();
    let guard_a = registry.register(
        &minted(1),
        "srv-a".into(),
        "tool-a".into(),
        Some("ta".into()),
        Some(frontend_a.clone()),
        far(),
    );
    let _guard_b = registry.register(
        &minted(1),
        "srv-b".into(),
        "tool-b".into(),
        Some("tb".into()),
        Some(frontend_b),
        far(),
    );

    registry
        .dispatch(
            "srv-a",
            ProgressNotificationParam::new(minted(1), 1.0).with_message("for-a"),
        )
        .await;
    assert_eq!(
        progress_messages(&recorder_a),
        vec![("tool-a".to_string(), Some("for-a".to_string()))],
        "server A's progress is A's call's, shown to A's frontend"
    );
    assert!(
        progress_messages(&recorder_b).is_empty(),
        "server B's frontend saw a notification from server A"
    );
    assert!(
        matches!(
            registry.elicitation_route("srv-a"),
            ElicitationRoute::To { caller: ref found, .. }
                if std::ptr::addr_eq(Arc::as_ptr(&found.asks), Arc::as_ptr(&frontend_a.asks))
        ),
        "server A's elicitation goes to the frontend of A's call"
    );

    drop(guard_a);
    assert!(!registry.is_registered("srv-a", &minted(1)));
    assert!(
        registry.is_registered("srv-b", &minted(1)),
        "server A's call ending took server B's entry with it"
    );
}

/// An elicitation routes to the frontend whose call is in flight on the server, observed by
/// emitting through the route and finding the event on the recorder registered with.
#[tokio::test]
async fn an_elicitation_routes_to_the_frontend_with_a_call_in_flight() {
    let recorder: Arc<Recorder> = Arc::new(Recorder::new());
    let frontend = caller(&recorder);
    let registry = ProgressRegistry::default();
    let _guard = registry.register(
        &minted(3),
        "unique-srv-for-test".into(),
        "tool".into(),
        None,
        Some(frontend),
        far(),
    );
    let ElicitationRoute::To { caller: found, .. } =
        registry.elicitation_route("unique-srv-for-test")
    else {
        panic!("one frontend with a call in flight is the route");
    };
    found
        .events
        .emit(EngineEvent::Notice(meka_base::frontend::Notice::info(
            "probe",
        )))
        .await;
    assert!(
        recorder
            .events()
            .iter()
            .any(|e| matches!(e, EngineEvent::Notice(n) if n.text == "probe")),
        "the found frontend must be the one originally registered",
    );
}

/// The route carries the latest deadline among its frontend's calls on the server, which is
/// as long as whichever of them asked can still be waiting.
#[test]
fn an_elicitation_route_ends_with_the_last_call_that_could_have_asked() {
    let frontend = caller(&Arc::new(Recorder::new()));
    let registry = ProgressRegistry::default();
    let sooner = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let later = sooner + std::time::Duration::from_secs(10);
    let _first = registry.register(
        &minted(8),
        "srv".into(),
        "tool".into(),
        None,
        Some(frontend.clone()),
        later,
    );
    let _second = registry.register(
        &minted(9),
        "srv".into(),
        "tool".into(),
        None,
        Some(frontend.clone()),
        sooner,
    );
    assert!(matches!(
        registry.elicitation_route("srv"),
        ElicitationRoute::To { deadline, .. } if deadline == later
    ));
}

/// Routed only when every call in flight on the server belongs to one frontend: parallel
/// calls from one session route, calls from two sessions do not, and the handler declines
/// rather than guess which editor to ask. Another server's calls do not count.
#[test]
fn an_elicitation_with_calls_from_two_frontends_in_flight_is_not_routed() {
    let frontend_a = caller(&Arc::new(Recorder::new()));
    let frontend_b = caller(&Arc::new(Recorder::new()));
    let registry = ProgressRegistry::default();
    assert!(matches!(
        registry.elicitation_route("srv"),
        ElicitationRoute::Nobody
    ));

    let _guard_a = registry.register(
        &minted(4),
        "srv".into(),
        "tool".into(),
        Some("ta".into()),
        Some(frontend_a.clone()),
        far(),
    );
    let _guard_a2 = registry.register(
        &minted(5),
        "srv".into(),
        "tool".into(),
        Some("ta2".into()),
        Some(frontend_a.clone()),
        far(),
    );
    assert!(
        matches!(
            registry.elicitation_route("srv"),
            ElicitationRoute::To { caller: ref found, .. }
                if std::ptr::addr_eq(Arc::as_ptr(&found.asks), Arc::as_ptr(&frontend_a.asks))
        ),
        "parallel calls from one frontend route to it"
    );

    let _guard_b = registry.register(
        &minted(6),
        "srv".into(),
        "tool".into(),
        Some("tb".into()),
        Some(frontend_b.clone()),
        far(),
    );
    assert!(matches!(
        registry.elicitation_route("srv"),
        ElicitationRoute::Ambiguous
    ));
    assert!(matches!(
        registry.elicitation_route("other"),
        ElicitationRoute::Nobody
    ));
}

/// An asker whose prompts the observers of session `0` answer.
struct Reaching(uuid::Uuid);

#[async_trait::async_trait]
impl Asks for Reaching {
    async fn approve(
        &self,
        _request: meka_base::frontend::PermissionRequest,
    ) -> meka_base::frontend::PermissionOutcome {
        meka_base::frontend::PermissionOutcome::Deny
    }

    async fn elicit(
        &self,
        _prompt: meka_base::frontend::ElicitationPrompt,
    ) -> meka_base::frontend::ElicitationResponse {
        meka_base::frontend::ElicitationResponse::Decline
    }

    fn prompts_reach(&self) -> Option<uuid::Uuid> {
        Some(self.0)
    }
}

/// Two frontends that name one session whose observers answer them, a parent's and its
/// sub-agent's, are one route; two that name different ones are not, nor one that names a session
/// beside one that names none.
#[test]
fn an_elicitation_with_calls_whose_prompts_reach_one_session_is_routed() {
    let root = uuid::Uuid::new_v4();
    let parent = asked_by(Arc::new(Reaching(root)));
    let child = asked_by(Arc::new(Reaching(root)));
    let registry = ProgressRegistry::default();
    let _parent = registry.register(
        &minted(10),
        "srv".into(),
        "tool".into(),
        None,
        Some(parent.clone()),
        far(),
    );
    let _child = registry.register(
        &minted(11),
        "srv".into(),
        "tool".into(),
        None,
        Some(child.clone()),
        far(),
    );
    assert!(
        matches!(
            registry.elicitation_route("srv"),
            ElicitationRoute::To { .. }
        ),
        "a parent's call and its sub-agent's reach one session"
    );

    let elsewhere = asked_by(Arc::new(Reaching(uuid::Uuid::new_v4())));
    let other = registry.register(
        &minted(12),
        "srv".into(),
        "tool".into(),
        None,
        Some(elsewhere),
        far(),
    );
    assert!(matches!(
        registry.elicitation_route("srv"),
        ElicitationRoute::Ambiguous
    ));
    drop(other);

    let its_own = caller(&Arc::new(Recorder::new()));
    let _its_own = registry.register(
        &minted(13),
        "srv".into(),
        "tool".into(),
        None,
        Some(its_own),
        far(),
    );
    assert!(matches!(
        registry.elicitation_route("srv"),
        ElicitationRoute::Ambiguous
    ));
}
