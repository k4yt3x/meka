use std::sync::Arc;

use meka_base::config::{McpAuthConfig, McpServerConfig};
use tokio::sync::{Mutex, RwLock};

use super::*;
use crate::McpClientContext;

/// The probe gets half the connect timeout, and never more than ten seconds of it.
#[test]
fn the_probe_window_is_half_the_connect_timeout_up_to_ten_seconds() {
    assert_eq!(probe_window(Duration::from_secs(2)), Duration::from_secs(1));
    assert_eq!(
        probe_window(Duration::from_secs(20)),
        Duration::from_secs(10)
    );
    assert_eq!(
        probe_window(Duration::from_secs(60)),
        Duration::from_secs(10)
    );
}

/// A stored bearer and an `[auth]` block cannot both be honored, and rmcp resolves the tie the
/// wrong way round: it consults the authorization flow only when the transport carries no
/// `auth_header`, so passing both sends the bearer and wastes the token the flow obtained.
///
/// `mcp add` and `mcp login` refuse to create the pairing, but hand-editing `config.toml`
/// reaches it without passing either. This is the last door, and the only one that decides what
/// actually goes on the wire.
#[test]
fn an_auth_block_suppresses_a_stored_bearer() {
    let oauth = McpAuthConfig::OAuth {
        client_id: None,
        scopes: None,
        redirect_port: None,
    };

    assert_eq!(
        bearer_for_transport("api", Some("bearer-not-a-real-token".to_string()), None),
        Some("bearer-not-a-real-token".to_string()),
        "with no [auth] block the bearer is the whole authentication and must be sent"
    );
    assert_eq!(
        bearer_for_transport(
            "api",
            Some("bearer-not-a-real-token".to_string()),
            Some(&oauth)
        ),
        None,
        "beside an [auth] block it must be dropped, or it shadows the flow's own token"
    );
    assert_eq!(
        bearer_for_transport("api", None, Some(&oauth)),
        None,
        "and a server with no bearer sends no Authorization header of its own"
    );
    assert_eq!(bearer_for_transport("api", None, None), None);
}

/// A dead server is retried every five minutes for the life of the process. Announcing each
/// attempt buried an idle screen prompt in identical warnings long after the user had read the
/// first one, so only a new or changed cause is worth saying out loud.
#[test]
fn repeat_failure_is_recognized_and_a_changed_cause_is_not() {
    let same = ServerState::Failed {
        error: "'ida-mcp' not found".to_string(),
        at: std::time::Instant::now(),
        needs: None,
    };
    assert!(is_repeat_failure(&same, "'ida-mcp' not found"));
    assert!(
        !is_repeat_failure(&same, "connection refused"),
        "a different cause is new information and must be announced"
    );
    // The first failure of all, from Pending, is never a repeat.
    assert!(!is_repeat_failure(
        &ServerState::Pending,
        "'ida-mcp' not found"
    ));
    assert!(!is_repeat_failure(&ServerState::Disabled, "anything"));
}

/// The key a server's `url` carries in its query string does not survive into the state the
/// model, the log and every session's history read the cause from.
#[tokio::test]
async fn record_connect_failure_strips_the_url_s_query() {
    let entry = bare_entry("api");
    record_connect_failure(
        &entry,
        &ServerState::Pending,
        "api",
        "error sending request for url (https://api.example.test/mcp?apiKey=SECRET)".to_string(),
        None,
    )
    .await;
    match &*entry.state.read().await {
        ServerState::Failed { error, .. } => {
            assert!(!error.contains("SECRET"), "{error}");
            assert!(error.contains("https://api.example.test/mcp"), "{error}");
        }
        other => panic!("expected Failed, got {}", other.label()),
    }
}

/// Two remote names that sanitize to one namespaced name register once, and the second is
/// named with the first, so the operator can rename or disable one of them.
#[test]
fn a_second_tool_under_a_taken_name_names_the_first() {
    let mut taken = std::collections::HashMap::new();
    assert_eq!(
        first_under_the_name(&mut taken, "mcp__srv__files_read", "files.read"),
        None
    );
    assert_eq!(
        first_under_the_name(&mut taken, "mcp__srv__files_read", "files_read"),
        Some("files.read".to_string())
    );
    assert_eq!(
        first_under_the_name(&mut taken, "mcp__srv__files_write", "files_write"),
        None
    );
}

#[tokio::test]
async fn record_connect_failure_stores_the_bare_cause() {
    let entry = bare_entry("ida");
    record_connect_failure(
        &entry,
        &ServerState::Pending,
        "ida",
        "'ida-mcp' not found".to_string(),
        None,
    )
    .await;
    match &*entry.state.read().await {
        ServerState::Failed { error, .. } => assert_eq!(error, "'ida-mcp' not found"),
        other => panic!("expected Failed, got {}", other.label()),
    }
    // A second identical failure keeps the state and stays quiet.
    let found = entry.state().await;
    record_connect_failure(
        &entry,
        &found,
        "ida",
        "'ida-mcp' not found".to_string(),
        None,
    )
    .await;
    assert!(matches!(
        &*entry.state.read().await,
        ServerState::Failed { .. }
    ));
}

fn bare_entry(name: &str) -> Arc<ServerEntry> {
    Arc::new(ServerEntry {
        server_name: name.to_string(),
        configs: crate::EntryConfigs::lock_for_test(McpServerConfig::for_test(name)),
        credential_generation: 0,
        token_store: None,
        client_context: McpClientContext::new(),
        state: RwLock::new(ServerState::Pending),
        reconnect_lock: Mutex::new(()),
        renewal_tried_at: std::sync::Mutex::new(None),
        removed: tokio_util::sync::CancellationToken::new(),
        tool_call_timeout: meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
        directories: meka_base::paths::Directories::new(None, None),
        refused: None,
        instructions: std::sync::RwLock::new(None),
        request_timeout: std::sync::OnceLock::new(),
        background_retry: std::sync::OnceLock::new(),
        dropped_tools: std::sync::atomic::AtomicUsize::new(0),
        listings: crate::ToolListings::default(),
        connection: std::sync::atomic::AtomicU64::new(0),
        subscriptions: crate::subscriptions::Subscriptions::default(),
        legacy_era: std::sync::atomic::AtomicBool::new(false),
        connects: crate::Connects::new(),
        statuses: Default::default(),
    })
}

/// The container case: the configured command simply isn't installed. A bare "No such file or
/// directory" doesn't say *which* file, and that is the whole diagnosis.
///
/// Unix-only: on Windows a shim command (`npx`, `*.cmd`) is launched through `cmd /c`, which
/// spawns successfully and fails later in the handshake, so the spawn-time name is not
/// available to report.
#[cfg(unix)]
#[tokio::test]
async fn missing_stdio_binary_names_the_command() {
    let mut config = McpServerConfig::for_test("ida");
    config.transport = McpTransport::Stdio;
    config.command = Some("meka-no-such-binary-xyz".to_string());
    config.url = None;

    let entry = Arc::new(ServerEntry {
        server_name: "ida".to_string(),
        configs: crate::EntryConfigs::lock_for_test(config),
        credential_generation: 0,
        token_store: None,
        client_context: McpClientContext::new(),
        state: RwLock::new(ServerState::Pending),
        reconnect_lock: Mutex::new(()),
        renewal_tried_at: std::sync::Mutex::new(None),
        removed: tokio_util::sync::CancellationToken::new(),
        tool_call_timeout: meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
        directories: meka_base::paths::Directories::new(None, None),
        refused: None,
        instructions: std::sync::RwLock::new(None),
        request_timeout: std::sync::OnceLock::new(),
        background_retry: std::sync::OnceLock::new(),
        dropped_tools: std::sync::atomic::AtomicUsize::new(0),
        listings: crate::ToolListings::default(),
        connection: std::sync::atomic::AtomicU64::new(0),
        subscriptions: crate::subscriptions::Subscriptions::default(),
        legacy_era: std::sync::atomic::AtomicBool::new(false),
        connects: crate::Connects::new(),
        statuses: Default::default(),
    });
    let manager = McpClientManager::prepare(
        &[],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("empty manager");
    connect_one(
        Arc::clone(&entry),
        manager,
        std::time::Duration::from_secs(5),
    )
    .await;

    match &*entry.state.read().await {
        ServerState::Failed { error, .. } => {
            assert!(error.contains("meka-no-such-binary-xyz"), "{error}");
            assert!(error.contains("not found"), "{error}");
        }
        other => panic!("expected Failed, got {}", other.label()),
    }
}

/// A server whose `headers` or `env` name an unset variable is marked failed by `prepare` and
/// was then connected anyway, sending the literal `${VAR}`: the connector took every
/// non-disabled entry, and its retry loop kept reconnecting for the life of the process.
#[tokio::test]
async fn a_refused_entry_is_never_connected() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let local = listener.local_addr().expect("addr");
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tokio::spawn({
        let accepted = Arc::clone(&accepted);
        async move {
            while let Ok((socket, _)) = listener.accept().await {
                accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(socket);
            }
        }
    });
    let mut config = McpServerConfig::for_test("tenant");
    config.url = Some(format!("http://{local}/mcp"));
    let reason = "environment variable(s) [\"TOKEN\"] are unset and named in `headers` or `env`";
    let entry = Arc::new(ServerEntry {
        server_name: "tenant".to_string(),
        configs: crate::EntryConfigs::lock_for_test(config),
        credential_generation: 0,
        token_store: None,
        client_context: McpClientContext::new(),
        state: RwLock::new(ServerState::Failed {
            error: reason.to_string(),
            at: std::time::Instant::now(),
            needs: None,
        }),
        reconnect_lock: Mutex::new(()),
        renewal_tried_at: std::sync::Mutex::new(None),
        removed: tokio_util::sync::CancellationToken::new(),
        tool_call_timeout: meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
        directories: meka_base::paths::Directories::new(None, None),
        refused: Some(reason.to_string()),
        instructions: std::sync::RwLock::new(None),
        request_timeout: std::sync::OnceLock::new(),
        background_retry: std::sync::OnceLock::new(),
        dropped_tools: std::sync::atomic::AtomicUsize::new(0),
        listings: crate::ToolListings::default(),
        connection: std::sync::atomic::AtomicU64::new(0),
        subscriptions: crate::subscriptions::Subscriptions::default(),
        legacy_era: std::sync::atomic::AtomicBool::new(false),
        connects: crate::Connects::new(),
        statuses: Default::default(),
    });
    let manager = McpClientManager::prepare(
        &[],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("empty manager");

    connect_one(
        Arc::clone(&entry),
        manager,
        std::time::Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        accepted.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "nothing may reach the endpoint"
    );
    assert!(
        matches!(&*entry.state.read().await, ServerState::Failed { error, .. } if error == reason),
        "the refusal stands as recorded"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn connect_one_timeout_marks_entry_failed() {
    use std::sync::OnceLock;
    // A hung stdio process (`sleep 999`) forces `connect_server`'s initialize handshake to
    // never complete. With a 50 ms timeout, `connect_one` must bail and mark the entry Failed.
    let mut config = McpServerConfig::for_test("hung");
    config.transport = McpTransport::Stdio;
    config.command = Some("/bin/sleep".to_string());
    config.args = Some(vec!["999".to_string()]);
    config.url = None;

    let entry = Arc::new(ServerEntry {
        server_name: "hung".to_string(),
        configs: crate::EntryConfigs::lock_for_test(config),
        credential_generation: 0,
        token_store: None,
        client_context: McpClientContext::new(),
        state: RwLock::new(ServerState::Pending),
        reconnect_lock: Mutex::new(()),
        renewal_tried_at: std::sync::Mutex::new(None),
        removed: tokio_util::sync::CancellationToken::new(),
        tool_call_timeout: meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
        directories: meka_base::paths::Directories::new(None, None),
        refused: None,
        instructions: std::sync::RwLock::new(None),
        request_timeout: OnceLock::new(),
        background_retry: std::sync::OnceLock::new(),
        dropped_tools: std::sync::atomic::AtomicUsize::new(0),
        listings: crate::ToolListings::default(),
        connection: std::sync::atomic::AtomicU64::new(0),
        subscriptions: crate::subscriptions::Subscriptions::default(),
        legacy_era: std::sync::atomic::AtomicBool::new(false),
        connects: crate::Connects::new(),
        statuses: Default::default(),
    });

    // The test never reaches tool discovery (the connect itself times out), so the manager
    // isn't observed; build a minimal one just to satisfy the signature.
    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[],
        None,
        None,
        context,
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("empty manager");
    connect_one(
        Arc::clone(&entry),
        manager,
        std::time::Duration::from_millis(50),
    )
    .await;

    let state = entry.state().await;
    match state {
        ServerState::Failed { error, .. } => {
            assert!(
                error.contains("timed out"),
                "expected 'timed out' in Failed error, got: {error}"
            );
        }
        other => panic!("expected Failed, got: {}", other.label()),
    }
}

/// Build a `Failed` entry whose stdio command is `command`, plus a minimal manager. The
/// manager is returned strongly so a test can decide when to drop it.
#[cfg(unix)]
async fn failed_entry(name: &str, command: &str) -> (Arc<ServerEntry>, Arc<McpClientManager>) {
    let mut config = McpServerConfig::for_test(name);
    config.transport = McpTransport::Stdio;
    config.command = Some(command.to_string());
    config.url = None;
    // The manager's own entry, since the retry heals only an entry the manager holds.
    let manager = McpClientManager::prepare(
        &[config],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("a manager over the one server");
    let entry = manager.entry(name).expect("the configured entry");
    *entry.state.write().await = ServerState::Failed {
        error: "initial connect failed".to_string(),
        at: std::time::Instant::now(),
        needs: None,
    };
    (entry, manager)
}

/// The whole point of the retry: a server that stays down must keep being retried rather than
/// being abandoned after some attempt count. `/bin/false` exits immediately, so several
/// attempts elapse inside the window and the task must still be looping at the end of it.
#[cfg(unix)]
#[tokio::test]
async fn retry_keeps_going_while_the_server_stays_down() {
    let (entry, manager) = failed_entry("still-down", "/bin/false").await;
    let handle = tokio::spawn(retry_until_connected(
        Arc::clone(&entry),
        Arc::downgrade(&manager),
        std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(10),
    ));

    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    assert!(
        !handle.is_finished(),
        "retry loop gave up on a server that is still down"
    );
    assert!(matches!(entry.state().await, ServerState::Failed { .. }));
    handle.abort();
}

/// The retry must not outlive its manager. `cli::mcp::run_reconnect` builds a throwaway
/// manager per invocation and is reachable from the screen's `/mcp reconnect`, so a strong
/// reference here would leave a task respawning a failing server for the life of the process.
#[cfg(unix)]
#[tokio::test]
async fn retry_stops_when_the_manager_is_dropped() {
    let (entry, manager) = failed_entry("orphaned", "/bin/false").await;
    let handle = tokio::spawn(retry_until_connected(
        Arc::clone(&entry),
        Arc::downgrade(&manager),
        std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(10),
    ));

    drop(manager);

    let joined = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
    assert!(
        joined.is_ok(),
        "retry loop outlived the manager it was healing into"
    );
    // And it gave up rather than connecting behind the dropped manager's back.
    assert!(matches!(entry.state().await, ServerState::Failed { .. }));
}

/// And it must stop once the entry is no longer `Failed`, so a recovered server doesn't leave a
/// task polling for the life of the process. `Disabled` stands in for the recovered state
/// because constructing `Connected` needs a live service.
#[cfg(unix)]
#[tokio::test]
async fn retry_stops_once_the_entry_leaves_failed() {
    let (entry, manager) = failed_entry("recovers", "/bin/false").await;
    let handle = tokio::spawn(retry_until_connected(
        Arc::clone(&entry),
        Arc::downgrade(&manager),
        std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(10),
    ));

    *entry.state.write().await = ServerState::Disabled;

    let joined = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
    assert!(
        joined.is_ok(),
        "retry loop kept polling an entry that is no longer Failed"
    );
}

/// A server removed while its cold-start retry sleeps is not reconnected by it: the loop
/// finds the manager no longer holds its entry and stands down, where it would otherwise keep
/// spawning the removed server's command for the life of the process.
#[cfg(unix)]
#[tokio::test]
async fn retry_stops_once_the_server_is_removed() {
    let (entry, manager) = failed_entry("removed", "/bin/false").await;
    manager
        .remove_server("removed")
        .await
        .expect("the configured entry is removed");
    // The removal leaves the entry `Disabled`; put the failure back so the loop's own
    // state check is not what ends it.
    *entry.state.write().await = ServerState::Failed {
        error: "still failing".to_string(),
        at: std::time::Instant::now(),
        needs: None,
    };
    let handle = tokio::spawn(retry_until_connected(
        Arc::clone(&entry),
        Arc::downgrade(&manager),
        std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(10),
    ));

    let joined = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
    assert!(
        joined.is_ok(),
        "retry loop kept reconnecting an entry the manager no longer holds"
    );
}
