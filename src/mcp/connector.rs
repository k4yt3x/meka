//! Background connector that drives `Pending` MCP server entries through initial handshake + tool
//! discovery + registration. Split into a stdio stream and an HTTP stream, each bounded by its own
//! concurrency cap.
//!
//! Entries that fail their initial connect are retried here in the background until they come up;
//! see [`retry_until_connected`].

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use super::{
    MAX_MCP_DESCRIPTION_CHARS, McpClientManager, McpRunningService, McpRuntimeConfig, ServerEntry,
    ServerState,
    handler::{McpTool, MekaClientHandler},
    resolve_tool_permission, tool_is_allowed,
    transport::{build_http_transport_config, build_stdio_command},
    truncate, warn_on_stale_tool_config,
};
use crate::{
    config::McpTransport,
    error::{MekaError, Result},
    permission::Permission,
};

/// First delay after a failed initial connect. Doubles per attempt up to [`MAX_RETRY_BACKOFF`].
pub(super) const INITIAL_RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// Ceiling on the retry delay. A server that is down for a long time is polled every five minutes
/// rather than abandoned, because the alternative is a Meka that stays broken until someone
/// restarts it.
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(300);

/// How long a stdio server has to answer the protocol probe before it is taken for legacy: rmcp's
/// own allowance for the same wait on an HTTP connect, which it does not export. Bounded by half
/// the connect timeout as well, so the legacy handshake that follows has the other half.
const PROTOCOL_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a stdio server's probe waits: [`PROTOCOL_PROBE_TIMEOUT`], or half of the connect
/// timeout when that is less, so the legacy handshake that may follow has the other half.
fn probe_window(request_timeout: Duration) -> Duration {
    PROTOCOL_PROBE_TIMEOUT.min(request_timeout / 2)
}

/// Drive the actual connect work for every `Pending` entry, split into a stdio stream and an HTTP
/// stream, each bounded by its own concurrency cap. Runs in a spawned task so
/// [`super::McpClientManager::start_connector`] can return immediately and the screen paints
/// without waiting.
///
/// When both streams drain, flips the `settled` watch so the turn gate can short-circuit, then
/// hands any entry that failed to [`retry_until_connected`]. Settling first is deliberate: the
/// grace wait in `Agent::await_mcp_ready` must not be held open by a server that is going to take
/// minutes to appear.
pub(super) async fn run_connector(
    pending: Vec<Arc<ServerEntry>>,
    manager: Arc<McpClientManager>,
    runtime: McpRuntimeConfig,
    settled: tokio::sync::watch::Sender<bool>,
) {
    use futures::StreamExt;

    if pending.is_empty() {
        settled.send_replace(true);
        return;
    }

    // Kept so the post-settle sweep below can find whichever entries ended up `Failed`; the
    // partition consumes `pending`. `Arc` clones, so this is a vector of pointers.
    let all_entries = pending.clone();

    let (stdio_entries, http_entries): (Vec<_>, Vec<_>) = pending
        .into_iter()
        .partition(|entry| matches!(entry.config().transport, McpTransport::Stdio));

    let stdio_limit = runtime.stdio_concurrency.max(1);
    let http_limit = runtime.http_concurrency.max(1);
    let timeout = runtime.connect_timeout;
    let stdio_manager = Arc::clone(&manager);
    let http_manager = Arc::clone(&manager);

    let stdio_stream = futures::stream::iter(stdio_entries)
        .map(move |entry| {
            let manager = Arc::clone(&stdio_manager);
            async move {
                connect_one(entry, manager, timeout).await;
            }
        })
        .buffer_unordered(stdio_limit)
        .for_each(|_| async {});

    let http_stream = futures::stream::iter(http_entries)
        .map(move |entry| {
            let manager = Arc::clone(&http_manager);
            async move {
                connect_one(entry, manager, timeout).await;
            }
        })
        .buffer_unordered(http_limit)
        .for_each(|_| async {});

    tokio::join!(stdio_stream, http_stream);
    settled.send_replace(true);

    // `Failed` is only ever set by `connect_one`, and only from this function, so once both
    // streams have drained the failed set is complete and final. Without the retry below nothing
    // ever transitions out of `Failed`: `require_connected` rejects, `needs_reconnect` ignores any
    // state but `Connected`, and `meka mcp reconnect` builds a throwaway manager rather than
    // healing this one. A server that was thirty seconds slow to boot would stay dead for the life
    // of the process, and take every turn down with it if it is `required`.
    for entry in all_entries {
        if matches!(entry.state().await, ServerState::Failed { .. }) {
            tokio::spawn(retry_until_connected(
                entry,
                Arc::downgrade(&manager),
                timeout,
                INITIAL_RETRY_BACKOFF,
            ));
        }
    }
}

/// Retry one cold-start failure until it connects, with exponential backoff from `initial_backoff`
/// to [`MAX_RETRY_BACKOFF`]. Returns once the entry leaves `Failed`.
///
/// `initial_backoff` is a parameter rather than a direct read of [`INITIAL_RETRY_BACKOFF`] so tests
/// can drive the loop in milliseconds; the sole production call site passes the constant.
///
/// This goes through [`connect_one`] rather than [`ServerEntry::reconnect`], which does nothing for
/// an entry that is not `Connected`: it exists to reopen a transport that has closed under a state
/// still claiming otherwise, and a cold-start failure has no transport to reopen.
///
/// `connect_one` registers tools through `McpClientManager::register_server_tools`, which fans out
/// to every attached per-session registry, so sessions created while the server was down pick up
/// its tools when it recovers.
///
/// The manager is held weakly so this loop can't outlive it. `crate::cli::mcp::run_reconnect`
/// builds a throwaway manager per invocation, and it is reachable from the screen's `/mcp
/// reconnect` in a process that keeps running; a strong reference there would leave a task
/// respawning a failing server every five minutes for a manager nobody is using.
pub(super) async fn retry_until_connected(
    entry: Arc<ServerEntry>,
    manager: std::sync::Weak<McpClientManager>,
    connect_timeout: Duration,
    initial_backoff: Duration,
) {
    let mut backoff = initial_backoff;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = entry.connects.stopping().cancelled() => return,
            _ = entry.removed.cancelled() => return,
        }

        // Nothing holds the manager any more, so there is no registry left to heal into.
        let Some(manager) = manager.upgrade() else {
            return;
        };
        // The server was removed while this loop slept: an entry nothing holds is not healed.
        if !manager.holds(&entry) {
            return;
        }

        // Cheap pre-check before taking the lock; something else may have healed the entry.
        if !matches!(entry.state().await, ServerState::Failed { .. }) {
            return;
        }

        tracing::debug!(
            "retrying initial connect to MCP server '{server_name}' after {backoff:?}",
            server_name = entry.server_name(),
        );

        // Serialize against `ServerEntry::reconnect`, which takes the same lock, so a tool call
        // and this loop can't drive two connects into the same entry at once. Re-check under the
        // lock: the winner of a race leaves the entry `Connected` and the loser must not clobber
        // it with a second connection.
        {
            let _guard = entry.reconnect_lock.lock().await;
            if !matches!(entry.state().await, ServerState::Failed { .. }) {
                return;
            }
            connect_one(Arc::clone(&entry), manager, connect_timeout).await;
        }

        if !matches!(entry.state().await, ServerState::Failed { .. }) {
            tracing::info!(
                "MCP server '{server_name}' recovered after a failed initial connect",
                server_name = entry.server_name(),
            );
            return;
        }

        backoff = std::cmp::min(backoff.saturating_mul(2), MAX_RETRY_BACKOFF);
    }
}

/// Whether `cause` is the same failure the entry is already sitting on, and so not worth
/// repeating. A *changed* cause is new information (a server that went from "not found" to
/// "connection refused" is a different problem) and is announced.
fn is_repeat_failure(state: &ServerState, cause: &str) -> bool {
    matches!(state, ServerState::Failed { error, .. } if error == cause)
}

/// What a failed connect is recorded as: the bare cause, and the credential the server lacks when
/// that is why. `MekaError::McpConnection` and `McpAuth` render as `MCP <class> error: <server>:
/// <message>`, and every consumer of the cause (`meka mcp list`, the turn-gate summary, the
/// agent-facing tool error, a login's reason) already names the server, so keeping the prefix
/// would say it twice. The remedy for a missing credential is each surface's own to word, so the
/// cause leaves it unsaid.
pub(super) fn failure_cause(error: &MekaError) -> (String, Option<super::CredentialNeed>) {
    match error {
        MekaError::McpConnection { message, .. } | MekaError::McpAuth { message, .. } => {
            (message.clone(), None)
        }
        other => match super::CredentialNeed::of(other) {
            Some(need) => (need.cause(), Some(need)),
            None => (other.to_string(), None),
        },
    }
}

/// Record a failed connect on `entry`, announcing it only when it tells the user something new:
/// when `found`, the state the attempt started from, is not the same failure. The one door a
/// failure is recorded by: the connector's, and the give-up of `ServerEntry::reconnect`.
///
/// A server that is down stays down, and [`retry_until_connected`] keeps trying every five minutes
/// for the life of the process. Logged at `warn!` on every attempt, a missing binary or an
/// unreachable endpoint prints forever, on top of an idle screen prompt. The first failure, and any
/// *change* of cause, is worth saying; a repeat of the same one is not.
pub(super) async fn record_connect_failure(
    entry: &Arc<ServerEntry>,
    found: &ServerState,
    server_name: &str,
    cause: String,
    needs: Option<super::CredentialNeed>,
) {
    // The cause reaches the log at the default level, the model as the reason the server is
    // unavailable, and every session's history through the tool results that quote it.
    let cause = crate::text::redact_urls(&cause);
    if is_repeat_failure(found, &cause) {
        tracing::debug!("MCP server '{server_name}' still unavailable: {cause}");
    } else {
        tracing::warn!("failed to connect to MCP server '{server_name}': {cause}");
    }
    let previous = std::mem::replace(&mut *entry.state.write().await, ServerState::Failed {
        error: cause,
        at: std::time::Instant::now(),
        needs,
    });
    entry.retire(previous);
}

/// Connect a single `Pending` server: wrap the existing `connect_server` in a per-server timeout,
/// capture instructions, discover + register tools into the registry, and flip the entry's state to
/// `Connected` on success or `Failed` on error. Never panics; errors are logged and reflected in
/// [`ServerState::Failed`] so the turn gate can surface them.
///
/// **Precondition:** the caller holds `entry.reconnect_lock`, or is the initial sweep in
/// [`run_connector`], which owns every `Pending` entry outright. Two concurrent calls against one
/// entry spawn two transports and let the loser's `record_connect_failure` overwrite the winner's
/// `Connected` state. [`retry_until_connected`] and `McpClientManager::reconnect_server` both take
/// the lock for this reason.
pub(crate) async fn connect_one(
    entry: Arc<ServerEntry>,
    manager: Arc<McpClientManager>,
    connect_timeout: std::time::Duration,
) {
    let server_name = entry.server_name.clone();

    // The one door every connect goes through, so the refusal `prepare` recorded holds for the
    // initial sweep, the cold-start retry and a reconnect alike; the state already says why.
    if let Some(reason) = &entry.refused {
        tracing::debug!("MCP server '{server_name}' is not connected: {reason}");
        return;
    }
    // The state this attempt starts from, which a failure repeats when it fails the same way:
    // once the connection is adopted, the state says `Connected` instead.
    let found = entry.state().await;

    // `connect_server`'s future is `!Send` for an OAuth-authenticated server (rmcp's auth module
    // holds a `!Sync` closure slot across an await), so it is driven on a `spawn_blocking` thread
    // with the outer runtime's `Handle`, as `reconnect` does.
    let handle = tokio::runtime::Handle::current();
    let entry_for_connect = Arc::clone(&entry);
    let connecting = entry.connects.connecting();
    // The stop sits inside the blocking thread's own future, the one thing that can end it:
    // dropping the join handle out here abandons the thread, and with it the child the connect
    // was spawning.
    let connect_task = tokio::task::spawn_blocking(move || {
        let _connecting = connecting;
        handle.block_on(async {
            tokio::select! {
                biased;
                _ = entry_for_connect.connects.stopping().cancelled() => None,
                _ = entry_for_connect.removed.cancelled() => None,
                result = tokio::time::timeout(connect_timeout, connect_server(&entry_for_connect)) => {
                    Some(result)
                }
            }
        })
    });

    // Counted until the service is adopted or refused: the thread's own count ends when its
    // future returns, and a shutdown must not pass between the two.
    let landing = entry.connects.connecting();
    let connected = match connect_task.await {
        Ok(Some(Ok(Ok(service)))) => service,
        Ok(Some(Ok(Err(error)))) => {
            let (cause, needs) = failure_cause(&error);
            record_connect_failure(&entry, &found, &server_name, cause, needs).await;
            return;
        }
        Ok(Some(Err(_elapsed))) => {
            let cause = format!("connect timed out after {connect_timeout:?}");
            record_connect_failure(&entry, &found, &server_name, cause, None).await;
            return;
        }
        // Ended by a shutdown or a removal: the entry is closed or out, and a failure recorded now
        // would announce a server that was never given its chance.
        Ok(None) => return,
        Err(join_error) => {
            let cause = format!("connect task join error: {join_error}");
            record_connect_failure(&entry, &found, &server_name, cause, None).await;
            return;
        }
    };

    // A server removed while this connect ran has nothing to adopt the connection: dropping it
    // here closes it, where adopting it would keep a transport, a child process for a stdio
    // server, open on an entry nothing holds.
    if !manager.holds(&entry) {
        tracing::debug!("MCP server '{server_name}' was removed while connecting; closing");
        return;
    }
    let version = connected
        .peer()
        .peer_info()
        .map(|info| info.protocol_version.to_string())
        .unwrap_or_default();
    // Adopted before tool registration so `list_all_tools` below goes through the live peer via
    // `require_connected`; refused once a shutdown has begun, when there is nothing left to
    // register into.
    if let Err(error) = entry.adopt_connection(connected).await {
        tracing::debug!("MCP server '{server_name}' connected too late to be adopted: {error}");
        return;
    }
    drop(landing);
    tracing::info!("connected to MCP server '{server_name}' on MCP {version}");

    // A listing that fails undoes `Connected`, recorded as a failed connect: a server whose tools
    // are unknown is one a turn cannot count on, and as `Failed` a `required` one gates the turn,
    // every surface says why, and the retry every failed connect gets asks again.
    //
    // Bounded by the same `connect_timeout` as the connect itself, so raising the key gives a slow
    // listing its time as well: `tools/list` is a request to the server just made, and unbounded,
    // a server that accepts the connection and then never answers holds this task open for the
    // life of the process.
    match discover_and_register_tools(&entry, &manager, connect_timeout).await {
        Ok(count) => {
            tracing::info!("MCP server '{server_name}' registered {count} tool(s)");
        }
        // A listing that fails once its server is removed, or once a shutdown has ended the
        // connection under it, is not the server failing, and the entry is not one to record on.
        Err(error) if !manager.holds(&entry) || entry.connects.stopping().is_cancelled() => {
            tracing::debug!(
                "MCP server '{server_name}' was removed or shut down while its tools were being \
                 listed: {error}"
            );
        }
        Err(error) => {
            let (cause, needs) = failure_cause(&error);
            record_connect_failure(&entry, &found, &server_name, cause, needs).await;
        }
    }
}

/// Fetch `list_tools` from a just-connected server and route the resulting adapters through
/// [`McpClientManager::register_server_tools`], which records which of them ship deferred and
/// carries both facts to every registry, the ones attached now and the ones that attach later.
async fn discover_and_register_tools(
    entry: &Arc<ServerEntry>,
    manager: &Arc<McpClientManager>,
    timeout: Duration,
) -> Result<usize> {
    manager.list_and_register(entry, timeout).await
}

/// The raw name that already took `namespaced` on this server, or `None` after recording `raw`
/// as the one that takes it now. Sanitizing folds every character outside the tool-name alphabet
/// to `_`, so `files.read` and `files_read` arrive at one name; kept both, the second is
/// uncallable and, eager-loaded, every request carries the name twice and is rejected.
fn first_under_the_name(
    taken: &mut std::collections::HashMap<String, String>,
    namespaced: &str,
    raw: &str,
) -> Option<String> {
    match taken.get(namespaced) {
        Some(earlier) => Some(earlier.clone()),
        None => {
            taken.insert(namespaced.to_string(), raw.to_string());
            None
        }
    }
}

/// One server's [`McpTool`]s from a fresh `tools/list`.
///
/// The one door for every listing: the connector's first, the refresh a `tools/list_changed`
/// notification triggers and the re-list after a reconnect. So none of them can admit, name or
/// classify a tool differently from the others.
pub(super) async fn build_mcp_tools(
    entry: &Arc<ServerEntry>,
    mcp_default_permission: Option<Permission>,
    timeout: std::time::Duration,
) -> Result<(Vec<McpTool>, Arc<crate::config::McpServerConfig>)> {
    let server_name = entry.server_name.clone();
    let policy = entry.config();
    let server_config = &*policy;
    // Bounded like every other `tools/list`. This one already sat inside the connect timeout, but
    // the tool *count* is unbounded there too, and the cap belongs to Meka rather than to the
    // server's pagination.
    let tools = entry.list_tools_bounded(timeout).await?;

    let advertised: std::collections::HashSet<&str> =
        tools.iter().map(|t| t.name.as_ref()).collect();
    warn_on_stale_tool_config(&server_name, server_config, &advertised);

    let mut adapters = Vec::new();
    let mut taken: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for tool in tools {
        let raw_tool_name = tool.name.as_ref().to_string();
        if !tool_is_allowed(server_config, &raw_tool_name) {
            continue;
        }

        let sanitized_tool_name = crate::mcp::sanitize::normalize_server_name(&raw_tool_name);
        let namespaced_name = format!("mcp__{server_name}__{sanitized_tool_name}");
        if let Some(earlier) = first_under_the_name(&mut taken, &namespaced_name, &raw_tool_name) {
            tracing::warn!(
                "MCP server '{server_name}' tool '{raw_tool_name}' sanitizes to '{namespaced_name}', \
                 the name '{earlier}' already took; it is not registered"
            );
            continue;
        }

        let raw_description = tool
            .description
            .as_ref()
            .map(|d| d.as_ref().to_string())
            .unwrap_or_default();
        let description = truncate(
            &crate::text::sanitize_text(&raw_description),
            MAX_MCP_DESCRIPTION_CHARS,
        );

        let parameters = match serde_json::to_value(&*tool.input_schema) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(
                    "MCP server '{server_name}' tool '{raw_tool_name}' has unserializable input schema ({error}); \
                     skipping registration"
                );
                continue;
            }
        };

        let permission = resolve_tool_permission(
            &raw_tool_name,
            tool.annotations.as_ref(),
            server_config,
            mcp_default_permission,
        );

        // Annotations carry permission hints (`readOnlyHint`, `destructiveHint`); silently dropping
        // them on a serialization failure could quietly relax permission resolution. Log so the
        // failure shows up at default verbosity.
        let annotations =
            tool.annotations
                .as_ref()
                .and_then(|ann| match serde_json::to_value(ann) {
                    Ok(value) => Some(value),
                    Err(error) => {
                        tracing::warn!(
                            "failed to serialize annotations for tool '{namespaced_name}': {error}"
                        );
                        None
                    }
                });
        let meta = tool
            .meta
            .as_ref()
            .and_then(|m| match serde_json::to_value(m) {
                Ok(value) => Some(value),
                Err(error) => {
                    tracing::warn!(
                        "failed to serialize meta for tool '{namespaced_name}': {error}"
                    );
                    None
                }
            });
        let title = tool.title.as_ref().map(|t| crate::text::sanitize_text(t));

        adapters.push(McpTool {
            namespaced_name,
            remote_tool_name: raw_tool_name,
            description,
            parameters,
            permission,
            entry: Arc::clone(entry),
            annotations,
            meta,
            title,
        });
    }

    Ok((adapters, policy))
}

/// Drain a stdio MCP child's stderr line by line into Meka's tracing stream. Many MCP servers log
/// diagnostics to stderr; with rmcp's default inherited stderr those lines land directly on Meka's
/// terminal and corrupt the screen. Emitting at `debug!` keeps them off the terminal at default
/// verbosity while still surfacing under `-v` / `RUST_LOG`, tagged with the server name. The task
/// is detached: it ends on its own when the child exits and stderr reaches EOF.
fn forward_child_stderr(server_name: String, stderr: tokio::process::ChildStderr) {
    use tokio::io::AsyncReadExt;

    // Split into lines by hand rather than with `BufReader::lines`, which grows one `String` until
    // it finds a newline: a child that emits none hands Meka an unbounded allocation fed by a pipe
    // it controls. Splitting here caps what one line may cost without capping how much the child
    // may log over its life, which a `take` on the whole stream would do, and a full pipe blocks
    // the child rather than Meka.
    const MAX_STDERR_LINE_BYTES: usize = 4096;

    fn emit(server_name: &str, line: &[u8], overlong: bool) {
        // The text is the child's, so it can carry escapes that would repaint the terminal of
        // anyone running with `-v`.
        let text = crate::text::sanitize_text(&String::from_utf8_lossy(line));
        if overlong {
            tracing::debug!("MCP server '{server_name}' stderr: {text}... (line truncated)");
        } else {
            tracing::debug!("MCP server '{server_name}' stderr: {text}");
        }
    }

    tokio::spawn(async move {
        let mut stderr = stderr;
        let mut buffer = [0u8; 8192];
        let mut line: Vec<u8> = Vec::new();
        let mut overlong = false;
        loop {
            let read = match stderr.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) => {
                    tracing::debug!("failed to read MCP server '{server_name}' stderr: {error}");
                    break;
                }
            };
            for &byte in buffer.iter().take(read) {
                if byte == b'\n' {
                    emit(&server_name, &line, overlong);
                    line.clear();
                    overlong = false;
                } else if line.len() < MAX_STDERR_LINE_BYTES {
                    line.push(byte);
                } else {
                    overlong = true;
                }
            }
        }
        if !line.is_empty() {
            emit(&server_name, &line, overlong);
        }
    });
}

/// Which stored bearer, if any, belongs on the transport: the `[auth]` block wins, and a bearer
/// beside one is dropped rather than sent alongside it.
///
/// rmcp consults the authorization flow only when the transport carries no `auth_header`, so
/// passing both would send the static bearer on every request and leave the token the flow obtained
/// unused: a server that fails while holding a valid credential. `mcp add` and `mcp login` both
/// refuse to *create* that pairing, but `config.toml` is a supported surface: adding an `[auth]`
/// block by hand to a server that already has a stored bearer reaches it without passing either
/// door. This is the point where the ambiguity would do harm, so it is resolved here, in favor of
/// the block the user can see in their config over the row they cannot.
///
/// A free function rather than three lines inside [`connect_server`], because that function needs a
/// live server and a store to reach and nothing could test the decision in place. The rule is worth
/// more than the wiring around it.
fn bearer_for_transport(
    server_name: &str,
    bearer: Option<String>,
    auth: Option<&crate::config::McpAuthConfig>,
) -> Option<String> {
    match (bearer, auth) {
        (Some(_), Some(_)) => {
            tracing::warn!(
                "MCP server '{server_name}' has both a stored bearer and an `[auth]` block; using the \
                 block. Run `meka mcp logout {server_name}` to drop the bearer"
            );
            None
        }
        (bearer, _) => bearer,
    }
}

/// Whether a handshake failed on the server's 401 challenge (RFC 6750): rmcp reports it as an
/// `AuthRequiredError` down the chain of the transport error the handshake wraps it in.
fn challenged(error: &rmcp::service::ClientInitializeError) -> bool {
    let rmcp::service::ClientInitializeError::TransportError { error, .. } = error else {
        return false;
    };
    chain_holds_auth_required(error.error.as_ref())
}

/// Whether `error` or anything down its chain is rmcp's `AuthRequiredError`: a 401 challenge, at
/// a handshake or at any request after it.
pub(super) fn chain_holds_auth_required(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(cause) = current {
        if cause
            .downcast_ref::<rmcp::transport::streamable_http_client::AuthRequiredError>()
            .is_some()
        {
            return true;
        }
        current = cause.source();
    }
    false
}

/// Connect to an MCP server, dispatching to the auth or no-auth path.
///
/// The returned future is `!Send` when the server config uses OAuth, because rmcp's auth module
/// holds a `!Sync` closure across an await. Callers that need a `Send` future (e.g. `Tool::execute`
/// during reconnect) drive this on a `spawn_blocking` thread via [`ServerEntry::reconnect`].
pub(super) async fn connect_server(entry: &ServerEntry) -> Result<McpRunningService> {
    use rmcp::{ClientServiceExt, ServiceExt, service::ClientInitializeError};

    use super::handler::{http_lifecycle, stdio_probe};

    let server_name = entry.server_name.as_str();
    let config = &*entry.config();
    let token_store = entry.token_store.as_ref();
    let client_context = &entry.client_context;
    let handler = MekaClientHandler::new(server_name.to_string(), Arc::clone(client_context));

    match config.transport {
        McpTransport::Stdio => {
            let command_str =
                config
                    .command
                    .as_deref()
                    .ok_or_else(|| MekaError::McpConnection {
                        server_name: server_name.to_string(),
                        message: "stdio transport requires `command`".to_string(),
                    })?;

            let args_vec: Vec<String> = config.args.clone().unwrap_or_default();
            let spawn = || {
                let mut command = build_stdio_command(command_str, &args_vec);
                // Scrub the environment before layering the server's own `env` on top.
                //
                // A stdio MCP server is a child process that talks to the network, and an
                // inherited environment hands it every variable Meka was started with:
                // `ANTHROPIC_API_KEY`, `AWS_*`, `GITHUB_TOKEN`, the lot. Configuring a server is a
                // decision to run its code, not a decision to hand it every credential on the
                // machine. What survives is the same curated base a shell confined at `read` gets
                // (`PATH`, `HOME`, locale), so servers still resolve their own binaries; a server
                // that genuinely needs a secret asks for it by name, and `${VAR}` in the `env`
                // table still reads it from Meka's environment.
                command.env_clear();
                command.envs(crate::sandbox::sandbox_child_env());
                if let Some(env) = &config.env {
                    command.envs(env);
                }
                // The child dies with its transport, synchronously. rmcp's own guard kills it from
                // a task it spawns, which a runtime in teardown never runs, and a transport dropped
                // there is otherwise the one way a server that ignores a closed stdin outlives
                // Meka.
                command.kill_on_drop(true);
                // rmcp makes the spawn, so the door's two halves are called here, around it.
                crate::process::prepare(&mut command);

                // An incoming line is bounded at rmcp's `DEFAULT_MAX_LINE_LENGTH` (16 MiB, an HTTP
                // event's bound too): `TokioChildProcess` builds its transport with that default
                // and no seam to change it, and drops a longer line with an error in the log, so
                // the call it answers runs to its timeout. Choosing another bound means spawning
                // the child and building the transport here, reimplementing the `ChildWithCleanup`
                // drop guard that kills the child.
                //
                // Stderr is piped rather than inherited because an MCP server that logs to
                // stderr would otherwise write straight onto Meka's terminal and corrupt the
                // screen display.
                let (transport, stderr) = rmcp::transport::TokioChildProcess::builder(command)
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .map_err(|error| MekaError::McpConnection {
                        server_name: server_name.to_string(),
                        // `NotFound` from spawn means the program isn't on PATH, which reads as
                        // a bare "No such file or directory" without saying which file. Name it.
                        message: if error.kind() == std::io::ErrorKind::NotFound {
                            format!("failed to spawn process: '{command_str}' not found")
                        } else {
                            format!("failed to spawn process: {error}")
                        },
                    })?;
                if let Some(process_id) = transport.id() {
                    crate::process::adopt(process_id);
                }
                if let Some(stderr) = stderr {
                    forward_child_stderr(server_name.to_string(), stderr);
                }
                Ok::<_, MekaError>(transport)
            };
            let handshake_failed = |error: ClientInitializeError| MekaError::McpConnection {
                server_name: server_name.to_string(),
                message: format!("handshake failed: {error}"),
            };

            // The probe gets a child of its own, and the legacy handshake another. A server from
            // before the probe existed may swallow a method it does not know rather than refuse
            // it, and one that has swallowed a request answers nothing afterwards, `initialize`
            // included (rmcp 2.x servers do), so the fallback cannot ride the probe's transport.
            // The verdict is kept on the entry once the legacy handshake has succeeded, so such a
            // server costs the window once per process rather than on every reconnect; a
            // handshake that fails or that the connect's bound cuts leaves none, so a server
            // replaced or merely slow in the meantime is probed again.
            if !entry.legacy_era.load(Ordering::Relaxed) {
                let window = probe_window(entry.request_timeout());
                let probe = handler
                    .clone()
                    .serve_with_lifecycle(spawn()?, stdio_probe());
                match tokio::time::timeout(window, probe).await {
                    Ok(Ok(service)) => return Ok(service),
                    Ok(Err(error)) => tracing::debug!(
                        "MCP server '{server_name}' did not answer the probe as a modern server \
                         ({error}); it gets a legacy handshake on a child of its own"
                    ),
                    Err(_elapsed) => tracing::debug!(
                        "MCP server '{server_name}' left the probe unanswered for {window:?}; it \
                         gets a legacy handshake on a child of its own"
                    ),
                }
            }
            let service = handler.serve(spawn()?).await.map_err(handshake_failed)?;
            entry.legacy_era.store(true, Ordering::Relaxed);
            Ok(service)
        }
        McpTransport::Http => {
            let url = config
                .url
                .as_deref()
                .ok_or_else(|| MekaError::McpConnection {
                    server_name: server_name.to_string(),
                    message: "http transport requires `url`".to_string(),
                })?;

            // The server's static bearer, if it has one. Absent for a server that authenticates
            // through a flow instead, and absent when this host has no store at all (the mock
            // harness); either way no Authorization header is sent.
            // Asked whether it may be presented only where it would be: beside an `[auth]`
            // block it is dropped below, wherever it was stored for.
            let bearer = match token_store {
                Some(store) if config.auth.is_some() => store
                    .load_mcp_credentials(server_name, crate::store::McpCredentialKind::Bearer)
                    .await?
                    .map(|stored| stored.secret),
                Some(store) => {
                    super::auth::presented_secret(
                        store,
                        server_name,
                        crate::error::McpSecretKind::Bearer,
                        url,
                    )
                    .await?
                }
                None => None,
            };

            let bearer = bearer_for_transport(server_name, bearer, config.auth.as_ref());
            let transport_config = build_http_transport_config(
                server_name,
                config,
                bearer.as_deref(),
                entry.directories.config_dir(),
            )
            .await?;

            if let Some(auth_config) = &config.auth {
                super::auth::connect_http_with_oauth(
                    server_name,
                    url,
                    auth_config,
                    transport_config,
                    token_store,
                    client_context.login_prompt(),
                    handler,
                )
                .await
            } else {
                let transport =
                    rmcp::transport::StreamableHttpClientTransport::from_config(transport_config);

                let presented_a_bearer = bearer.is_some();
                handler
                    .serve_with_lifecycle(transport, http_lifecycle())
                    .await
                    .map_err(|error| {
                        // A server that asks for a login before an `[auth]` block says so is one
                        // a login, which assumes `oauth`, connects; one that rejects a stored
                        // bearer wants another bearer, which is a connection failure as written.
                        if !presented_a_bearer && challenged(&error) {
                            MekaError::McpLoginRequired {
                                server_name: server_name.to_string(),
                            }
                        } else {
                            MekaError::McpConnection {
                                server_name: server_name.to_string(),
                                message: format!("HTTP connection failed: {error}"),
                            }
                        }
                    })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::{Mutex, RwLock};

    use super::*;
    use crate::{
        config::{McpAuthConfig, McpServerConfig},
        mcp::McpClientContext,
    };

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
            "error sending request for url (https://api.example.test/mcp?apiKey=SECRET)"
                .to_string(),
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
            configs: crate::mcp::EntryConfigs::lock_for_test(McpServerConfig::for_test(name)),
            credential_generation: 0,
            token_store: None,
            client_context: McpClientContext::new(),
            state: RwLock::new(ServerState::Pending),
            reconnect_lock: Mutex::new(()),
            renewal_tried_at: std::sync::Mutex::new(None),
            removed: tokio_util::sync::CancellationToken::new(),
            tool_call_timeout: crate::config::DEFAULT_MCP_TOOL_TIMEOUT,
            directories: crate::paths::Directories::new(None, None),
            refused: None,
            instructions: std::sync::RwLock::new(None),
            request_timeout: std::sync::OnceLock::new(),
            background_retry: std::sync::OnceLock::new(),
            dropped_tools: std::sync::atomic::AtomicUsize::new(0),
            listings: crate::mcp::ToolListings::default(),
            connection: std::sync::atomic::AtomicU64::new(0),
            subscriptions: crate::mcp::subscriptions::Subscriptions::default(),
            legacy_era: std::sync::atomic::AtomicBool::new(false),
            connects: crate::mcp::Connects::new(),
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
            configs: crate::mcp::EntryConfigs::lock_for_test(config),
            credential_generation: 0,
            token_store: None,
            client_context: McpClientContext::new(),
            state: RwLock::new(ServerState::Pending),
            reconnect_lock: Mutex::new(()),
            renewal_tried_at: std::sync::Mutex::new(None),
            removed: tokio_util::sync::CancellationToken::new(),
            tool_call_timeout: crate::config::DEFAULT_MCP_TOOL_TIMEOUT,
            directories: crate::paths::Directories::new(None, None),
            refused: None,
            instructions: std::sync::RwLock::new(None),
            request_timeout: std::sync::OnceLock::new(),
            background_retry: std::sync::OnceLock::new(),
            dropped_tools: std::sync::atomic::AtomicUsize::new(0),
            listings: crate::mcp::ToolListings::default(),
            connection: std::sync::atomic::AtomicU64::new(0),
            subscriptions: crate::mcp::subscriptions::Subscriptions::default(),
            legacy_era: std::sync::atomic::AtomicBool::new(false),
            connects: crate::mcp::Connects::new(),
        });
        let manager = McpClientManager::prepare(
            &[],
            None,
            None,
            McpClientContext::new(),
            crate::config::DEFAULT_MCP_TOOL_TIMEOUT,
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
        let reason =
            "environment variable(s) [\"TOKEN\"] are unset and named in `headers` or `env`";
        let entry = Arc::new(ServerEntry {
            server_name: "tenant".to_string(),
            configs: crate::mcp::EntryConfigs::lock_for_test(config),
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
            tool_call_timeout: crate::config::DEFAULT_MCP_TOOL_TIMEOUT,
            directories: crate::paths::Directories::new(None, None),
            refused: Some(reason.to_string()),
            instructions: std::sync::RwLock::new(None),
            request_timeout: std::sync::OnceLock::new(),
            background_retry: std::sync::OnceLock::new(),
            dropped_tools: std::sync::atomic::AtomicUsize::new(0),
            listings: crate::mcp::ToolListings::default(),
            connection: std::sync::atomic::AtomicU64::new(0),
            subscriptions: crate::mcp::subscriptions::Subscriptions::default(),
            legacy_era: std::sync::atomic::AtomicBool::new(false),
            connects: crate::mcp::Connects::new(),
        });
        let manager = McpClientManager::prepare(
            &[],
            None,
            None,
            McpClientContext::new(),
            crate::config::DEFAULT_MCP_TOOL_TIMEOUT,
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
            configs: crate::mcp::EntryConfigs::lock_for_test(config),
            credential_generation: 0,
            token_store: None,
            client_context: McpClientContext::new(),
            state: RwLock::new(ServerState::Pending),
            reconnect_lock: Mutex::new(()),
            renewal_tried_at: std::sync::Mutex::new(None),
            removed: tokio_util::sync::CancellationToken::new(),
            tool_call_timeout: crate::config::DEFAULT_MCP_TOOL_TIMEOUT,
            directories: crate::paths::Directories::new(None, None),
            refused: None,
            instructions: std::sync::RwLock::new(None),
            request_timeout: OnceLock::new(),
            background_retry: std::sync::OnceLock::new(),
            dropped_tools: std::sync::atomic::AtomicUsize::new(0),
            listings: crate::mcp::ToolListings::default(),
            connection: std::sync::atomic::AtomicU64::new(0),
            subscriptions: crate::mcp::subscriptions::Subscriptions::default(),
            legacy_era: std::sync::atomic::AtomicBool::new(false),
            connects: crate::mcp::Connects::new(),
        });

        // The test never reaches tool discovery (the connect itself times out), so the manager
        // isn't observed; build a minimal one just to satisfy the signature.
        let context = McpClientContext::new();
        let manager = McpClientManager::prepare(
            &[],
            None,
            None,
            context,
            crate::config::DEFAULT_MCP_TOOL_TIMEOUT,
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
            crate::config::DEFAULT_MCP_TOOL_TIMEOUT,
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

    /// The retry must not outlive its manager. `crate::cli::mcp::run_reconnect` builds a throwaway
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
}
