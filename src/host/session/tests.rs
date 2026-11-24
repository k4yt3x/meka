use super::*;

/// Derived from the timeout rather than an evocative hour. `Instant` is measured from boot on
/// both Linux and Windows, and subtracting more than the host's uptime panics, which is how
/// this failed on a Windows box 55 minutes after a reboot. Any age past the timeout proves the
/// same thing, so the test asks for the smallest one that does.
fn aged(timeout: std::time::Duration) -> tokio::time::Instant {
    tokio::time::Instant::now()
        .checked_sub(timeout * 10)
        .expect("the host must have been up longer than a few seconds")
}

#[test]
fn an_untouched_session_with_nothing_running_is_idle() {
    let timeout = std::time::Duration::from_secs(1);
    assert!(
        idle_on(timeout, 0, true, 0, aged(timeout)),
        "untouched for longer than the timeout and nothing running: evictable"
    );
    assert!(
        !idle_on(timeout, 0, false, 0, aged(timeout)),
        "a turn holds the runtime lock, so the session is in use"
    );
    assert!(
        !idle_on(timeout, 1, true, 0, aged(timeout)),
        "a turn admitted but not yet holding the runtime is in use too"
    );
    assert!(
        !idle_on(timeout, 0, true, 1, aged(timeout)),
        "a background task still running keeps its session"
    );
    assert!(
        !idle_on(std::time::Duration::ZERO, 0, true, 0, aged(timeout)),
        "a zero timeout never evicts"
    );
}

/// And a session used recently stays, so the sweep does not evict the one the user is on.
#[test]
fn a_recently_touched_session_is_not_idle() {
    assert!(!idle_on(
        std::time::Duration::from_secs(60 * 60),
        0,
        true,
        0,
        tokio::time::Instant::now()
    ));
}

/// Session `id` built through the assembly every host uses and holding its lock, on a manager
/// holding `servers`, with `agent_spawn` registered as `meka serve` registers it.
async fn session_for_test(
    store: &Store,
    id: uuid::Uuid,
    servers: &[meka_base::config::McpServerConfig],
) -> (ResidentSession, Arc<meka_mcp::McpClientManager>) {
    let context = meka_mcp::McpClientContext::new();
    let manager = meka_mcp::McpClientManager::prepare(
        servers,
        None,
        None,
        Arc::clone(&context),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    context.set_manager(Arc::downgrade(&manager));
    let materials = meka_tools::session::SessionMaterials {
        mcp_manager: Some(Arc::downgrade(&manager)),
        subagents: meka_base::config::ResolvedSubagentsConfig {
            max_depth: 1,
            ..Default::default()
        },
        ..meka_tools::session::SessionMaterials::for_test(store.clone())
    };
    let cells = meka_tools::session::SessionCells::for_test(
        meka_base::permission::SharedPermission::new(
            meka_base::permission::Permission::Read,
            meka_base::permission::EnabledPermissions::ALL,
        ),
        meka_base::workspace::SharedCwd::new(std::env::temp_dir()),
        meka_base::workspace::SharedRoots::default(),
        Arc::new(meka_base::frontend::SilentFrontend),
    );
    let agent = assemble_agent(
        materials,
        cells,
        meka_tools::session::AgentOptions::for_test(),
    )
    .await
    .expect("the agent builds");
    assert!(
        agent.tool_registry().get("agent_spawn").is_some(),
        "the tool holding the session's cells is registered, or this proves nothing"
    );
    let lock = store.lock_session(id).expect("the session's lock");
    let session = ResidentSession::new(
        id,
        agent,
        meka_base::conversation::Conversation::new(),
        CancelCell::default(),
        lock,
    );
    (session, manager)
}

/// A session dropped without being released, as a request cut between its build and its
/// insertion drops one, lets go of its lock: the next open takes it rather than answering
/// `session-locked` until the process restarts. With no server configured, as `meka serve`
/// always holds a manager, and with one.
#[tokio::test]
async fn a_session_dropped_unreleased_lets_go_of_its_lock() {
    for servers in [Vec::new(), vec![
        meka_base::config::McpServerConfig::for_test("stub"),
    ]] {
        let store = Store::for_test().await;
        let id = uuid::Uuid::new_v4();
        let (session, _manager) = session_for_test(&store, id, &servers).await;
        assert!(
            store.lock_session(id).is_err(),
            "the open session holds its lock"
        );
        drop(session);
        store
            .lock_session(id)
            .unwrap_or_else(|error| panic!("with {} server(s): {error}", servers.len()));
    }
}

/// A session is busy while a turn is admitted on it, and while one holds its conversation
/// before it is counted, as the inbox driver's does; with neither, it is free.
#[tokio::test]
async fn a_session_is_busy_while_a_turn_is_admitted_or_holds_its_conversation() {
    let store = Store::for_test().await;
    let (session, _manager) = session_for_test(&store, uuid::Uuid::new_v4(), &[]).await;
    assert!(!session.is_busy(), "nothing runs on a session just opened");
    let admitted = session.admit_turn(None).expect("no cap to refuse it");
    assert!(
        session.is_busy(),
        "admitted, not yet holding the conversation"
    );
    drop(admitted);
    let held = session.conversation.try_lock().expect("nothing holds it");
    assert!(
        session.is_busy(),
        "holding the conversation, not yet counted"
    );
    drop(held);
    assert!(!session.is_busy(), "both let go");
}

#[test]
fn a_cancel_during_admission_still_stops_the_turn() {
    let cell = CancelCell::default();
    let admission = cell.admit();
    assert!(
        !cell.cancel(meka_base::turn::CancelReason::Client),
        "nothing is live yet"
    );
    let token = crate::agent::TurnCancellation::new();
    let _published = cell.publish(token.clone(), admission);
    assert!(
        token.is_canceled(),
        "a cancel the caller was told succeeded left the turn running"
    );
}

#[test]
fn a_turn_admitted_with_no_cancel_pending_is_left_alone() {
    let cell = CancelCell::default();
    let admission = cell.admit();
    let token = crate::agent::TurnCancellation::new();
    let _published = cell.publish(token.clone(), admission);
    assert!(!token.is_canceled());
}

#[test]
fn a_cancel_from_before_admission_does_not_abort_the_next_turn() {
    let cell = CancelCell::default();
    cell.cancel(meka_base::turn::CancelReason::Client);
    let admission = cell.admit();
    let token = crate::agent::TurnCancellation::new();
    let _published = cell.publish(token.clone(), admission);
    assert!(
        !token.is_canceled(),
        "a stale cancel aborted a turn submitted after it"
    );
}

/// A stop carries its reason to the turn, the first reason given is the one kept, and a
/// cancel that lands during admission carries the reason it was asked with.
#[test]
fn a_cancel_carries_its_reason_to_the_turn() {
    use meka_base::turn::CancelReason;
    let cell = CancelCell::default();
    let cancellation = crate::agent::TurnCancellation::new();
    let published = cell.publish(cancellation.clone(), cell.admit());
    assert_eq!(
        cancellation.reason(),
        None,
        "a running turn has no reason yet"
    );
    assert!(cell.cancel(CancelReason::ServerShutdown));
    assert_eq!(cancellation.reason(), Some(CancelReason::ServerShutdown));
    cell.cancel(CancelReason::Client);
    assert_eq!(
        cancellation.reason(),
        Some(CancelReason::ServerShutdown),
        "a second stop does not rewrite why"
    );
    drop(published);

    let admission = cell.admit();
    cell.cancel(CancelReason::ServerShutdown);
    let late = crate::agent::TurnCancellation::new();
    let _published = cell.publish(late.clone(), admission);
    assert_eq!(
        late.reason(),
        Some(CancelReason::ServerShutdown),
        "the cancel that moved the epoch is honored with its reason"
    );
}

#[test]
fn a_cancel_reaches_the_live_turn_and_no_turn_after_it() {
    let cell = CancelCell::default();
    let token = crate::agent::TurnCancellation::new();
    let published = cell.publish(token.clone(), cell.admit());
    assert!(
        cell.cancel(meka_base::turn::CancelReason::Client),
        "the live turn is what a cancel stops"
    );
    assert!(token.is_canceled());
    drop(published);
    assert!(cell.live().is_none(), "the cell empties when the turn ends");
    assert!(
        !cell.cancel(meka_base::turn::CancelReason::Client),
        "and a cancel between turns has nothing to stop"
    );
}

/// `/fork` must own the copy's lock before the screen lets go of the one it is holding. That
/// ordering is structural: [`fork_and_lock`] is handed no lock, so it has no way to release
/// the caller's. This pins the pair of facts that make the structure sound: the returned lock
/// is genuinely held on the copy, and the source's lock is untouched.
#[tokio::test]
async fn fork_and_lock_holds_both_locks_at_the_handoff() {
    let manager = Store::for_test().await;
    let source = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let source_lock = manager.lock_session(source).expect("lock source");

    let handoff = fork_and_lock(&manager, source).await.expect("fork");
    let ForkHandoff::Switched { id, lock } = handoff else {
        panic!("expected a switch");
    };

    assert!(
        manager.lock_session(id).is_err(),
        "the returned lock must actually be held on the copy"
    );
    assert!(
        manager.lock_session(source).is_err(),
        "and the source's lock must still be held: releasing it first is the bug"
    );

    // Only once the caller drops the old guard does the source become available again.
    drop(source_lock);
    manager.lock_session(source).expect("source is free again");
    drop(lock);
}

#[tokio::test]
async fn fork_and_lock_reports_a_missing_source() {
    let manager = Store::for_test().await;
    assert!(matches!(
        fork_and_lock(&manager, uuid::Uuid::new_v4())
            .await
            .expect("fork"),
        ForkHandoff::SourceGone,
    ));
}
