use std::sync::Arc;

use meka_base::ports::{Asks, EngineEvent, testing::Recorder};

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
        events: Arc::new(meka_base::ports::Unattended),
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
    let srv = registry.open_connection();
    let token = minted(1);
    {
        let _guard = registry.register(&token, srv, "tool".into(), None, None, far());
        assert!(
            registry.is_registered(srv, &token),
            "token missing from registry while guard is still alive"
        );
    }
    assert!(
        !registry.is_registered(srv, &token),
        "the token lingered after the guard dropped: ProgressGuard::drop didn't clean up"
    );
}

#[tokio::test]
async fn dispatch_without_registration_is_noop() {
    let registry = ProgressRegistry::default();
    let srv = registry.open_connection();
    registry
        .dispatch(
            srv,
            "srv",
            ProgressNotificationParam::new(
                ProgressToken(NumberOrString::String(Arc::from("unknown"))),
                1.0,
            ),
        )
        .await;
    // If it didn't panic we're fine.
}

/// The new contract: progress dispatch routes through the per-call caller stored on the registry
/// entry, not a process-global sink. This proves session A's caller can receive an update while a
/// hypothetical session B running the same test concurrently doesn't.
#[tokio::test]
async fn dispatch_forwards_to_per_call_caller() {
    let recorder: Arc<Recorder> = Arc::new(Recorder::new());
    let caller = caller(&recorder);

    let registry = ProgressRegistry::default();
    let srv = registry.open_connection();
    let _guard = registry.register(
        &minted(7),
        srv,
        "tool".into(),
        Some("tu-1".into()),
        Some(caller),
        far(),
    );

    // The token as a server echoes it: the number rmcp minted, unchanged.
    registry
        .dispatch(
            srv,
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
        .expect("the caller should have received exactly one McpProgress");
    assert_eq!(update.tool_use_id, "tu-1");
    assert_eq!(update.progress, 0.5);
    assert_eq!(update.message.as_deref(), Some("halfway"));
}

/// A call with no live view open on it, one in the background, shows no progress: a screen would
/// draw it on whichever call is running. Its caller stays on the entry, where an elicitation finds
/// it.
#[tokio::test]
async fn a_call_with_no_live_view_shows_no_progress() {
    let recorder: Arc<Recorder> = Arc::new(Recorder::new());
    let caller = caller(&recorder);
    let registry = ProgressRegistry::default();
    let srv = registry.open_connection();
    let _guard = registry.register(&minted(7), srv, "tool".into(), None, Some(caller), far());

    registry
        .dispatch(srv, "srv", ProgressNotificationParam::new(minted(7), 0.5))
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
        registry.elicitation_route(srv),
        ElicitationRoute::To { .. }
    ));
}

/// Multi-session isolation: two concurrent calls with distinct callers must each receive only their
/// own progress updates. This is the property that makes per-session ACP routing safe: session A's
/// MCP server progress can't leak to session B.
#[tokio::test]
async fn dispatch_isolates_concurrent_calls() {
    let recorder_a: Arc<Recorder> = Arc::new(Recorder::new());
    let recorder_b: Arc<Recorder> = Arc::new(Recorder::new());
    let caller_a = caller(&recorder_a);
    let caller_b = caller(&recorder_b);

    let registry = ProgressRegistry::default();
    let srv = registry.open_connection();
    let _guard_a = registry.register(
        &minted(1),
        srv,
        "tool-a".into(),
        Some("ta".into()),
        Some(caller_a),
        far(),
    );
    let _guard_b = registry.register(
        &minted(2),
        srv,
        "tool-b".into(),
        Some("tb".into()),
        Some(caller_b),
        far(),
    );

    registry
        .dispatch(
            srv,
            "srv",
            ProgressNotificationParam::new(minted(1), 1.0).with_message("for-a"),
        )
        .await;
    // A server that writes the number back as a string names the same call.
    registry
        .dispatch(
            srv,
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
        "caller A must receive only its own update"
    );
    assert_eq!(
        progress_messages(&recorder_b),
        vec![("tool-b".to_string(), Some("for-b".to_string()))],
        "caller B must receive only its own update"
    );
}

/// rmcp mints tokens from a counter that starts at zero on every connection, so two connections
/// with calls in flight share numbers, two of one server among them (a server restarted or
/// reconnected while a call still runs on its first connection). Each connection's call keeps its
/// own entry: a notification finds the call on the connection it came on, an elicitation finds the
/// caller of that connection's call and never the other's, and one call ending leaves the other's
/// entry standing.
#[tokio::test]
async fn a_token_names_a_request_only_beside_its_connection() {
    let recorder_a: Arc<Recorder> = Arc::new(Recorder::new());
    let recorder_b: Arc<Recorder> = Arc::new(Recorder::new());
    let caller_a = caller(&recorder_a);
    let caller_b = caller(&recorder_b);

    let registry = ProgressRegistry::default();
    let (first, second) = (registry.open_connection(), registry.open_connection());
    let guard_a = registry.register(
        &minted(1),
        first,
        "tool-a".into(),
        Some("ta".into()),
        Some(caller_a.clone()),
        far(),
    );
    let _guard_b = registry.register(
        &minted(1),
        second,
        "tool-b".into(),
        Some("tb".into()),
        Some(caller_b.clone()),
        far(),
    );

    registry
        .dispatch(
            first,
            "srv",
            ProgressNotificationParam::new(minted(1), 1.0).with_message("for-a"),
        )
        .await;
    assert_eq!(
        progress_messages(&recorder_a),
        vec![("tool-a".to_string(), Some("for-a".to_string()))],
        "the first connection's progress is its call's, shown to that call's caller"
    );
    assert!(
        progress_messages(&recorder_b).is_empty(),
        "the second connection's caller saw a notification from the first"
    );
    for (connection, caller, which) in [(first, &caller_a, "first"), (second, &caller_b, "second")]
    {
        assert!(
            matches!(
                registry.elicitation_route(connection),
                ElicitationRoute::To { caller: ref found, .. }
                    if std::ptr::addr_eq(Arc::as_ptr(&found.asks), Arc::as_ptr(&caller.asks))
            ),
            "the {which} connection's elicitation goes to the caller of its own call alone"
        );
    }

    drop(guard_a);
    assert!(!registry.is_registered(first, &minted(1)));
    assert!(
        registry.is_registered(second, &minted(1)),
        "the first connection's call ending took the second's entry with it"
    );
    assert!(matches!(
        registry.elicitation_route(first),
        ElicitationRoute::Nobody
    ));
}

/// An elicitation routes to the caller whose call is in flight on the connection, observed by
/// emitting through the route and finding the event on the recorder registered with.
#[tokio::test]
async fn an_elicitation_routes_to_the_caller_with_a_call_in_flight() {
    let recorder: Arc<Recorder> = Arc::new(Recorder::new());
    let caller = caller(&recorder);
    let registry = ProgressRegistry::default();
    let srv = registry.open_connection();
    let _guard = registry.register(&minted(3), srv, "tool".into(), None, Some(caller), far());
    let ElicitationRoute::To { caller: found, .. } = registry.elicitation_route(srv) else {
        panic!("one caller with a call in flight is the route");
    };
    found
        .events
        .emit(EngineEvent::Notice(meka_base::ports::Notice::info("probe")))
        .await;
    assert!(
        recorder
            .events()
            .iter()
            .any(|e| matches!(e, EngineEvent::Notice(n) if n.text == "probe")),
        "the found caller must be the one originally registered",
    );
}

/// The route carries the latest deadline among its caller's calls on the connection, which is as
/// long as whichever of them asked can still be waiting.
#[test]
fn an_elicitation_route_ends_with_the_last_call_that_could_have_asked() {
    let caller = caller(&Arc::new(Recorder::new()));
    let registry = ProgressRegistry::default();
    let srv = registry.open_connection();
    let sooner = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let later = sooner + std::time::Duration::from_secs(10);
    let _first = registry.register(
        &minted(8),
        srv,
        "tool".into(),
        None,
        Some(caller.clone()),
        later,
    );
    let _second = registry.register(
        &minted(9),
        srv,
        "tool".into(),
        None,
        Some(caller.clone()),
        sooner,
    );
    assert!(matches!(
        registry.elicitation_route(srv),
        ElicitationRoute::To { deadline, .. } if deadline == later
    ));
}

/// Routed only when every call in flight on the connection belongs to one caller: parallel calls
/// from one session route, calls from two sessions do not, and the handler declines rather than
/// guess which editor to ask. Another connection's calls do not count.
#[test]
fn an_elicitation_with_calls_from_two_callers_in_flight_is_not_routed() {
    let caller_a = caller(&Arc::new(Recorder::new()));
    let caller_b = caller(&Arc::new(Recorder::new()));
    let registry = ProgressRegistry::default();
    let srv = registry.open_connection();
    assert!(matches!(
        registry.elicitation_route(srv),
        ElicitationRoute::Nobody
    ));

    let _guard_a = registry.register(
        &minted(4),
        srv,
        "tool".into(),
        Some("ta".into()),
        Some(caller_a.clone()),
        far(),
    );
    let _guard_a2 = registry.register(
        &minted(5),
        srv,
        "tool".into(),
        Some("ta2".into()),
        Some(caller_a.clone()),
        far(),
    );
    assert!(
        matches!(
            registry.elicitation_route(srv),
            ElicitationRoute::To { caller: ref found, .. }
                if std::ptr::addr_eq(Arc::as_ptr(&found.asks), Arc::as_ptr(&caller_a.asks))
        ),
        "parallel calls from one caller route to it"
    );

    let _guard_b = registry.register(
        &minted(6),
        srv,
        "tool".into(),
        Some("tb".into()),
        Some(caller_b.clone()),
        far(),
    );
    assert!(matches!(
        registry.elicitation_route(srv),
        ElicitationRoute::Ambiguous
    ));
    assert!(matches!(
        registry.elicitation_route(registry.open_connection()),
        ElicitationRoute::Nobody
    ));
}

/// An asker whose prompts the observers of session `0` answer.
struct Reaching(uuid::Uuid);

#[async_trait::async_trait]
impl Asks for Reaching {
    async fn approve(
        &self,
        _request: meka_base::ports::PermissionRequest,
    ) -> meka_base::ports::PermissionOutcome {
        meka_base::ports::PermissionOutcome::Deny
    }

    async fn elicit(
        &self,
        _prompt: meka_base::ports::ElicitationPrompt,
    ) -> meka_base::ports::ElicitationResponse {
        meka_base::ports::ElicitationResponse::Decline
    }

    fn prompts_reach(&self) -> Option<uuid::Uuid> {
        Some(self.0)
    }
}

/// Two callers that name one session whose observers answer them, a parent's and its sub-agent's,
/// are one route; two that name different ones are not, nor one that names a session beside one
/// that names none.
#[test]
fn an_elicitation_with_calls_whose_prompts_reach_one_session_is_routed() {
    let root = uuid::Uuid::new_v4();
    let parent = asked_by(Arc::new(Reaching(root)));
    let child = asked_by(Arc::new(Reaching(root)));
    let registry = ProgressRegistry::default();
    let srv = registry.open_connection();
    let _parent = registry.register(
        &minted(10),
        srv,
        "tool".into(),
        None,
        Some(parent.clone()),
        far(),
    );
    let _child = registry.register(
        &minted(11),
        srv,
        "tool".into(),
        None,
        Some(child.clone()),
        far(),
    );
    assert!(
        matches!(registry.elicitation_route(srv), ElicitationRoute::To { .. }),
        "a parent's call and its sub-agent's reach one session"
    );

    let elsewhere = asked_by(Arc::new(Reaching(uuid::Uuid::new_v4())));
    let other = registry.register(
        &minted(12),
        srv,
        "tool".into(),
        None,
        Some(elsewhere),
        far(),
    );
    assert!(matches!(
        registry.elicitation_route(srv),
        ElicitationRoute::Ambiguous
    ));
    drop(other);

    let its_own = caller(&Arc::new(Recorder::new()));
    let _its_own = registry.register(&minted(13), srv, "tool".into(), None, Some(its_own), far());
    assert!(matches!(
        registry.elicitation_route(srv),
        ElicitationRoute::Ambiguous
    ));
}
