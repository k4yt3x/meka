//! Model Context Protocol (MCP) client integration. Manages the lifecycle of configured MCP servers
//! (stdio child processes or streamable HTTP), publishes their tools to whoever subscribes (the
//! registries, through `meka_tools::mcp_adapter`), and handles OAuth/JWT authentication for HTTP
//! transports.

// A test panics on failure by design, so the workspace's `[workspace.lints.clippy]` panic lints
// are relaxed for test builds alone.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::indexing_slicing,
        clippy::match_wildcard_for_single_variants,
        clippy::significant_drop_tightening,
        clippy::redundant_clone,
        clippy::unused_async
    )
)]

pub mod auth;
pub(crate) mod connector;
pub(crate) mod expand;
pub mod handler;
pub(crate) mod policy;
pub(crate) mod progress;
pub(crate) mod resource_updates;
pub mod sanitize;
pub mod subscriptions;
pub(crate) mod transport;

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock, Weak},
};

pub use handler::{CallContext, McpTool};
use meka_base::{
    config::{McpServerConfig, McpTransport},
    error::{MekaError, Result},
    permission::Permission,
};
use meka_store::TokenStore;
pub use policy::AdvertisedTool;
use policy::*;
pub(crate) use policy::{
    PermissionSource, resolve_tool_permission, tool_exposure, tool_is_allowed,
    warn_on_stale_tool_config,
};
use rmcp::{
    Peer, RoleClient,
    model::{
        GetPromptRequestParams, GetPromptResponse, GetPromptResult, Prompt, ProtocolVersion,
        ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    },
    service::ServiceError,
};
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;

/// Cap MCP-provided text (tool descriptions, resource/prompt descriptions) to this many characters
/// so a chatty server can't blow up the system prompt. Mirrors Claude Code's
/// `MAX_MCP_DESCRIPTION_LENGTH`.
pub const MAX_MCP_DESCRIPTION_CHARS: usize = 2048;

/// Cap on base64 payload size for an MCP image tool-result block. A server returning a giant image
/// would otherwise be cloned verbatim, forwarded to the provider, billed against the user's API
/// quota, and risk OOM. Mirrors the 10 MiB body cap on `web_fetch`.
pub(crate) const MAX_MCP_IMAGE_BYTES: usize = 10 * meka_base::text::MIB;

/// Tools one MCP server may advertise before the list is cut.
///
/// A listing pages until the server stops offering a cursor, so a server that keeps offering one
/// would keep Meka reading for the request's whole bound; [`list_paged`] stops once past this, and
/// every tool kept costs a `ToolDefinition` resident for the session plus a line in the catalog
/// the model reads on every turn. The cap is far above any real server (the largest published ones
/// advertise dozens) and exists so the ceiling belongs to Meka rather than to whatever is on the
/// other end of the socket.
pub const MAX_MCP_TOOLS_PER_SERVER: usize = 512;

/// Resources, or prompts, one MCP server's listing may hold before it is cut, read as
/// [`MAX_MCP_TOOLS_PER_SERVER`] is: a listing goes whole to the model in a tool result. Far above
/// the tools' cap, since a server of files lists one resource per file, and far above any real
/// server's.
pub(crate) const MAX_MCP_LISTED_PER_SERVER: usize = 10_000;

/// Read a listing page by page, `page` fetching the one after its cursor, until the server stops
/// offering a cursor or more than `cap` entries are in: what a server that keeps offering cursors
/// costs is `cap` and one page, not whatever it sends until the request's bound. The entries read
/// come back whole, for [`cap_listing`] to cut and count what it drops.
async fn list_paged<T, Fut>(
    cap: usize,
    page: impl Fn(rmcp::model::PaginatedRequestParams) -> Fut,
) -> std::result::Result<Vec<T>, ServiceError>
where
    Fut: std::future::Future<Output = std::result::Result<(Vec<T>, Option<String>), ServiceError>>,
{
    let mut listed = Vec::new();
    let mut cursor = None;
    loop {
        let (entries, next) =
            page(rmcp::model::PaginatedRequestParams::default().with_cursor(cursor)).await?;
        listed.extend(entries);
        match next {
            Some(next) if listed.len() <= cap => cursor = Some(next),
            _ => return Ok(listed),
        }
    }
}

/// Keep at most `cap` of the `what` a server listed, warning when it bites.
///
/// A free function rather than an inline block so the bound is assertable: reaching it through a
/// listing needs a live server, so raising a cap to `usize::MAX` would leave every suite green.
/// The tool list is held per session and re-sent in every request's tools array, so an unbounded
/// one is resident cost on every turn, not just at connect.
fn cap_listing<T>(listed: Vec<T>, cap: usize, what: &str, server_name: &str) -> Vec<T> {
    if listed.len() > cap {
        tracing::warn!(
            "MCP server '{server_name}' listed {listed} {what} or more; keeping the first {cap}",
            listed = listed.len()
        );
        return listed.into_iter().take(cap).collect();
    }
    listed
}

/// Bound on an MCP request made outside the connector, when no configured timeout is available.
///
/// Matches `[mcp].connect_timeout`'s own default, so a manager that never started a
/// connector behaves like one that did rather than waiting forever.
pub(crate) const DEFAULT_MCP_REQUEST_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);

/// How long a connection whose renewal was tried waits before a rejection on it is renewed again.
const RENEWAL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

pub(crate) type McpRunningService =
    rmcp::service::RunningService<RoleClient, handler::MekaClientHandler>;

/// Total wall-clock budget for closing every MCP server on the way out. Serial teardown at up to
/// `CLOSE_TIMEOUT` per server would otherwise make exit latency scale with how many of them hang.
pub const SHUTDOWN_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a shutdown waits for the connects in flight to unwind once it has ended them. Each ends
/// at its next await, and the child it was spawning dies with its transport, so this is the
/// scheduling of a few threads, plus at most one close of a stdio server that ignores its stdin
/// closing ([`CLOSE_TIMEOUT`], then `TERMINATE_GRACE`): of a connection that landed as the stop
/// fired and is refused, or of the one its adoption replaces.
const CONNECT_UNWIND_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// How long `RunningService::close` is given before Meka ends a stdio child itself: by a shutdown
/// once the shared references are released, by a removal or a replacement, and by
/// [`ServerEntry::adopt_connection`] for a connection it refuses. rmcp's close begins with the
/// first step of the MCP specification's order for a stdio server's shutdown, the child's stdin
/// closing; past this the child is sent `SIGTERM` and given `TERMINATE_GRACE` to exit, then killed,
/// or killed at once on Windows, which has no `SIGTERM`. rmcp's own sequence takes the same steps
/// seconds apart, on a task of rmcp's that a process on its way out may never run again.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a stdio child whose close did not complete is given to end on `SIGTERM` before it is
/// killed. Half a second: the steps of a shutdown before it (the connects' unwind, the grace its
/// calls get, a close timeout for their holders to let go, the close's own) take up to 9 s of
/// [`SHUTDOWN_BUDGET`]'s 10, and a refused or replaced connection's close, this included, has to
/// fit inside [`CONNECT_UNWIND_GRACE`].
#[cfg(unix)]
const TERMINATE_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// The connects in flight across one manager's servers, and the token that ends them.
///
/// A connect runs its future on a blocking thread, which nothing can drop from outside: at exit
/// the thread is detached and the process ends with the child it was spawning still owned by a
/// transport nobody dropped, so the child outlives Meka. Every connect path selects on the token
/// and counts itself here, so a shutdown can end them all and know when the last has unwound.
pub(crate) struct Connects {
    stopping: CancellationToken,
    in_flight: tokio::sync::watch::Sender<usize>,
    /// The connections an entry let go of while a request still held them, so a shutdown closes
    /// them with the rest: no entry's state names them any longer. `None` once a shutdown has
    /// taken them.
    retired: std::sync::Mutex<Option<Vec<Retired>>>,
}

/// A connection an entry let go of, by its server's name, held weakly.
type Retired = (String, std::sync::Weak<McpRunningService>);

/// One connect in flight; dropping it is the connect ending, however it ended.
pub(crate) struct Connecting(Arc<Connects>);

impl Connects {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            stopping: CancellationToken::new(),
            in_flight: tokio::sync::watch::Sender::new(0),
            retired: std::sync::Mutex::new(Some(Vec::new())),
        })
    }

    /// Let go of `server_name`'s connection `service`. One nothing else holds is closed here:
    /// through [`close_service`] over stdio, so its child is gone when this returns, and dropped
    /// over HTTP, which closes it on its own. One still held is remembered until the last request
    /// on it lets go; once a shutdown has taken the ones remembered, it is ended at once instead,
    /// since nothing would come back for it.
    pub(crate) async fn retire(&self, server_name: &str, service: Arc<McpRunningService>) {
        let service = match Arc::try_unwrap(service) {
            // Dropped, a stdio connection would be closed by a task of rmcp's alone, seconds later,
            // which a process on its way out may never run again. An HTTP one holds no child, so a
            // renewal does not wait on its goodbye.
            Ok(owned) if owned.service().child_process_id().is_some() => {
                close_service(server_name, owned).await;
                return;
            }
            Ok(_) => return,
            Err(held) => held,
        };
        match meka_base::sync::lock(&self.retired).as_mut() {
            Some(retired) => {
                retired.retain(|(_, held)| held.strong_count() > 0);
                retired.push((server_name.to_string(), Arc::downgrade(&service)));
            }
            None => service.cancellation_token().cancel(),
        }
    }

    /// The retired connections a request still holds, for the shutdown to close; a connection
    /// retired after this is ended by [`Self::retire`].
    fn still_held(&self) -> Vec<(String, Arc<McpRunningService>)> {
        meka_base::sync::lock(&self.retired)
            .take()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(server_name, held)| held.upgrade().map(|service| (server_name, service)))
            .collect()
    }

    /// The token a connect in flight ends on.
    pub(crate) fn stopping(&self) -> &CancellationToken {
        &self.stopping
    }

    /// Count a connect that is starting, until the returned guard drops.
    pub(crate) fn connecting(self: &Arc<Self>) -> Connecting {
        self.in_flight.send_modify(|count| *count += 1);
        Connecting(Arc::clone(self))
    }

    /// End every connect in flight and wait up to `grace` for the last to unwind. `true` when
    /// none remains.
    pub(crate) async fn stop(&self, grace: std::time::Duration) -> bool {
        self.stopping.cancel();
        let mut in_flight = self.in_flight.subscribe();
        tokio::time::timeout(grace, in_flight.wait_for(|count| *count == 0))
            .await
            .is_ok_and(|waited| waited.is_ok())
    }
}

impl Drop for Connecting {
    fn drop(&mut self) {
        self.0
            .in_flight
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

/// Close `service` within [`CLOSE_TIMEOUT`]. A stdio child whose close did not complete is ended by
/// [`end_child`] before this returns, `SIGTERM` and then the kill: rmcp's task goes on alone toward
/// the same steps, seconds later, which a process on its way out may never let it reach. Only then:
/// a close that completed has had rmcp wait on the child, and one whose task failed has taken the
/// transport with it, so the id may name another process by now.
async fn close_service(server_name: &str, mut service: McpRunningService) {
    let child_process_id = service.service().child_process_id();
    match service.close_with_timeout(CLOSE_TIMEOUT).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            let Some(process_id) = child_process_id else {
                tracing::warn!("MCP server '{server_name}' did not close within {CLOSE_TIMEOUT:?}");
                return;
            };
            match end_child(process_id).await {
                Ok(ChildEnd::Exited) => tracing::warn!(
                    "MCP server '{server_name}' did not close within {CLOSE_TIMEOUT:?} and was \
                     terminated"
                ),
                Ok(ChildEnd::Killed) => tracing::warn!(
                    "MCP server '{server_name}' did not close within {CLOSE_TIMEOUT:?} and was \
                     killed"
                ),
                Err(error) => tracing::warn!(
                    "failed to end MCP server '{server_name}' after it did not close within \
                     {CLOSE_TIMEOUT:?}: {error}"
                ),
            }
        }
        Err(error) => {
            tracing::warn!("failed to shut down MCP server '{server_name}': {error}");
        }
    }
}

/// How [`end_child`] saw a stdio child end.
enum ChildEnd {
    /// It exited on `SIGTERM` within the grace, or was gone already.
    Exited,
    /// It was still there when the grace ran out, or on Windows at once, and was killed.
    Killed,
}

/// End the stdio child `process_id` of a connection whose close did not complete, in the order the
/// MCP specification gives a stdio server's shutdown once its stdin has closed: `SIGTERM`, up to
/// `TERMINATE_GRACE` for it to exit, asked at a short interval, then `SIGKILL`. Windows has no
/// `SIGTERM`, so there the child is killed at once. A child rmcp's task has waited on meanwhile is
/// gone already: its id answers `NotFound`, and nothing is signaled.
#[cfg_attr(
    windows,
    allow(
        clippy::unused_async,
        reason = "the grace that awaits is Unix's; Windows kills at once"
    )
)]
async fn end_child(process_id: u32) -> std::io::Result<ChildEnd> {
    use std::io::ErrorKind::NotFound;

    #[cfg(unix)]
    {
        use meka_base::process::{is_process_present, terminate_process};

        if let Err(error) = terminate_process(process_id) {
            return if error.kind() == NotFound {
                Ok(ChildEnd::Exited)
            } else {
                Err(error)
            };
        }
        let deadline = tokio::time::Instant::now() + TERMINATE_GRACE;
        loop {
            if !is_process_present(process_id)? {
                return Ok(ChildEnd::Exited);
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(left.min(std::time::Duration::from_millis(50))).await;
        }
    }
    match meka_base::process::kill_process_now(process_id) {
        Ok(()) => Ok(ChildEnd::Killed),
        Err(error) if error.kind() == NotFound => Ok(ChildEnd::Exited),
        Err(error) => Err(error),
    }
}

/// An entry as it runs: every `${VAR}` expanded once, up front, so the rest of the pipeline sees
/// only resolved values, and what the entry leaves unsaid settled under the `[mcp]` defaults, so
/// no reader downstream has to remember that `None` means "inherit" or that the CLI asked for a
/// tool to load eagerly. The entry as it was handed in stays beside it, for the doors that show,
/// edit or compare it.
fn settle_entry(
    original_config: &McpServerConfig,
    overlay: &meka_base::config::McpOverlay,
) -> (McpServerConfig, crate::expand::Unresolved) {
    let mut config = original_config.clone();
    let unresolved = crate::expand::expand_server_config(&mut config);
    overlay.settle(&mut config);
    (config, unresolved)
}

/// What a manager builds every entry with, the same for each, whether made at startup or added
/// while the process runs.
struct EntryBasis<'a> {
    token_store: Option<&'a TokenStore>,
    client_context: &'a Arc<McpClientContext>,
    tool_call_timeout: std::time::Duration,
    directories: &'a meka_base::paths::Directories,
    connects: &'a Arc<Connects>,
}

/// One server's entry, validated: the name is one a tool prefix can carry and Meka does not
/// reserve, `${VAR}` is expanded once, and a secret the environment did not supply fails the
/// entry closed. The one builder, so a server added while the process runs is held to what
/// startup holds one to.
fn build_entry(
    original_config: &McpServerConfig,
    overlay: &meka_base::config::McpOverlay,
    credential_generation: u64,
    basis: &EntryBasis<'_>,
) -> Result<Arc<ServerEntry>> {
    let (config, unresolved) = settle_entry(original_config, overlay);
    if !unresolved.names.is_empty() {
        tracing::warn!(
            "MCP server '{name}': unresolved env vars {names:?} left literal in config",
            name = config.name,
            names = unresolved.names
        );
    }

    sanitize::validate_server_entries(std::slice::from_ref(original_config))
        .map_err(MekaError::Config)?;

    let is_disabled = config.disabled.unwrap_or(false);
    if is_disabled {
        tracing::info!(
            "MCP server '{name}' is disabled in config",
            name = config.name
        );
    }
    // A credential the environment did not supply is not sent as the literal `${NAME}`: the
    // request cannot succeed, and the string names a secret the operator meant to keep out of
    // the file. `config.toml`'s own `${VAR}` fails closed the same way.
    let refused = (!is_disabled && unresolved.in_secret_bearing_fields).then(|| {
        let what = unresolved.describe();
        tracing::warn!(
            "MCP server '{name}' will not connect: {what}, in its `args`, `env`, `url` or \
             `headers`",
            name = config.name
        );
        format!("{what}, in `args`, `env`, `url` or `headers`")
    });
    let initial_state = if is_disabled {
        ServerState::Disabled
    } else if let Some(error) = &refused {
        ServerState::Failed {
            error: error.clone(),
            at: std::time::Instant::now(),
            needs: None,
        }
    } else {
        ServerState::Pending
    };

    Ok(Arc::new(ServerEntry {
        server_name: config.name.clone(),
        configs: std::sync::RwLock::new(EntryConfigs {
            settled: Arc::new(config),
            configured: Arc::new(original_config.clone()),
        }),
        credential_generation,
        token_store: basis.token_store.cloned(),
        client_context: Arc::clone(basis.client_context),
        state: RwLock::new(initial_state),
        reconnect_lock: Mutex::new(()),
        renewal_tried_at: std::sync::Mutex::new(None),
        removed: Removal::default(),
        tool_call_timeout: basis.tool_call_timeout,
        directories: basis.directories.clone(),
        refused,
        instructions: std::sync::RwLock::new(None),
        request_timeout: OnceLock::new(),
        background_retry: OnceLock::new(),
        dropped_tools: std::sync::atomic::AtomicUsize::new(0),
        listings: ToolListings::default(),
        connection: std::sync::atomic::AtomicU64::new(0),
        subscriptions: subscriptions::Subscriptions::default(),
        legacy_era: std::sync::atomic::AtomicBool::new(false),
        connects: Arc::clone(basis.connects),
    }))
}

pub struct McpClientManager {
    /// Every configured server's entry, by name. Behind a lock because a server is added and
    /// removed over HTTP while the process runs; a reader clones the `Arc` out and holds no
    /// guard across an await.
    servers: std::sync::RwLock<HashMap<String, Arc<ServerEntry>>>,
    /// The names whose server was removed and not added since. A restart takes its entry out a
    /// moment before it puts the new one in, so a name that serves nothing is a restart under way
    /// unless it is here: what a tool of an entry a restart took out is told
    /// ([`handler::McpTool::replacement`]).
    removed: std::sync::Mutex<std::collections::HashSet<String>>,
    /// The context every server's handler reports into; the ledgers a tool reads live on it.
    pub client_context: Arc<McpClientContext>,
    /// Global fallback permission from `[mcp].default_permission`. Consulted by
    /// `resolve_tool_permission` at tool-registration time when neither the server nor the user
    /// has configured a more specific permission and the server didn't advertise a
    /// `readOnlyHint`. `None` means "no user default": resolution falls through to the
    /// hardcoded strict `Unrestricted`.
    mcp_default_permission: Option<Permission>,
    /// What the run lays over every entry this manager makes, the `[mcp]` defaults and the
    /// `--eager-load-tool` values, read for the meta-tools too, which belong to no server. Set by
    /// [`Self::prepare_with_overlay`]; a manager a test makes without one reads the built-in
    /// defaults.
    overlay: OnceLock<meka_base::config::McpOverlay>,
    /// Flipped to `true` by the background connector once every enabled entry has reached a
    /// terminal state (Connected or Failed). The turn gate watches this via
    /// [`Self::await_settled`] / [`Self::all_ready`].
    settled: tokio::sync::watch::Sender<bool>,
    /// Entries waiting to be connected by [`Self::start_connector`]. `None` once the connector has
    /// been started so a second call is a no-op; avoids re-spawning the connector if a test or the
    /// screen re-enters the same manager.
    pending_entries: std::sync::Mutex<Option<Vec<Arc<ServerEntry>>>>,
    /// The tools each server last listed, kept until the server is removed: a server that has
    /// failed since keeps its listing here, as the registries keep its tools. The connector writes
    /// here as each server reaches `Connected`, and `on_tool_list_changed` writes here on dynamic
    /// updates. Kept in server name order, the order in which [`Self::subscribe`] replays it to a
    /// new subscriber and [`Self::connected_server_tools`] hands it to a worker's registry.
    tools_snapshot: tokio::sync::RwLock<std::collections::BTreeMap<String, ServerTools>>,
    /// Who is told when a server's tool list changes, held weakly: a session's registry subscribes
    /// when the session opens and leaves when it closes, or once nothing else holds it, so a
    /// session dropped without closing takes its registry, and everything the registry holds, with
    /// it.
    observers: tokio::sync::RwLock<Vec<std::sync::Weak<dyn ServerToolsObserver>>>,
    /// `[mcp].connect_timeout`, kept so the request paths that run *after* the connector
    /// (a `tools/list_changed` refresh, `meka mcp tools`) can bound themselves by the same value
    /// the connect did. Set by [`Self::start_connector`]; a manager that never started one
    /// (tests) falls back to [`DEFAULT_MCP_REQUEST_TIMEOUT`].
    connect_timeout: OnceLock<std::time::Duration>,
    /// The connects in flight on every entry, which [`Self::shutdown`] ends first.
    connects: Arc<Connects>,
    /// What every entry is built with, kept for one added while the process runs.
    token_store: Option<TokenStore>,
    tool_call_timeout: std::time::Duration,
    directories: meka_base::paths::Directories,
}

/// What one server's latest `tools/list` produced: the tools, and which of them ship deferred.
///
/// Both halves in one value because they are one fact about one listing, and a registry given only
/// the first half is wrong in a way nothing reports: the tools arrive and every one of them looks
/// eager. Marks fanned out at discovery time reach only the registries attached then, which on
/// `meka serve` and `meka acp` is none of them (`start_connector` runs in `Assembly::build`,
/// before any session exists), so every `mcp__*` schema would ship on every request.
///
/// The classification happens here, where [`tool_exposure`] still has the raw name and the server
/// config; a registry sees only the namespaced name and could not ask. A hidden tool is dropped
/// here too, ahead of every registration path, so no door can register it.
#[derive(Clone)]
pub struct ServerTools {
    pub tools: Vec<Arc<McpTool>>,
    /// Namespaced (`mcp__server__tool`) names, matching what a registry's deferred set holds.
    pub deferred: Vec<String>,
}

impl ServerTools {
    pub(crate) fn from_tools(tools: Vec<McpTool>) -> Self {
        let mut kept = Vec::with_capacity(tools.len());
        let mut deferred = Vec::new();
        for tool in tools {
            match tool_exposure(&tool.server_config(), tool.raw_name()) {
                meka_base::config::Deferral::Hidden => continue,
                meka_base::config::Deferral::Deferred => {
                    deferred.push(tool.namespaced_name.clone())
                }
                meka_base::config::Deferral::Eager => {}
            }
            kept.push(Arc::new(tool));
        }
        Self {
            tools: kept,
            deferred,
        }
    }
}

/// Someone holding a copy of the servers' tools who needs to be told when they change.
///
/// Registries implement this in `meka_tools`; the client never names a registry.
pub trait ServerToolsObserver: Send + Sync {
    /// A stable identity, so [`McpClientManager::unsubscribe`] can find the entry
    /// [`McpClientManager::subscribe`] made whichever handle to the observer it is given.
    fn identity(&self) -> usize;
    fn server_tools_changed(&self, server_name: &str, tools: &ServerTools);
}

/// Lifecycle state of a single MCP server. Transitions:
/// - Built as `Disabled` (config says so) or `Pending` (will be connected by the background
///   connector).
/// - `Pending` → `Connected` once the probe or `initialize` has settled the era, through
///   [`ServerEntry::adopt_connection`].
/// - `Pending` → `Failed` on connect error or connect-timeout.
/// - `Connected` → `Connected` (with a new `service` Arc) on reconnect.
/// - Any state → `Closed` when the manager takes the entry out, and `Connected` → `Closed` when it
///   shuts down.
#[derive(Clone)]
pub enum ServerState {
    /// The configuration says so: the entry is never connected.
    Disabled,
    /// Taken out of service by the manager, for the reason it carries; nothing connects it again.
    Closed(CloseReason),
    Pending,
    Connected {
        service: Arc<McpRunningService>,
    },
    Failed {
        error: String,
        #[allow(
            dead_code,
            reason = "when the failure happened; recorded so the state carries it, read by nothing yet"
        )]
        at: std::time::Instant,
        /// The credential the server lacks, when that is why: each surface words the remedy
        /// with its own command, which `error` leaves unsaid.
        needs: Option<CredentialNeed>,
    },
}

/// What a server that failed for want of a credential it could present needs from the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialNeed {
    /// No OAuth credentials for its URL, and nobody was there to log it in.
    Login,
    /// The stored `secret` was given for another endpoint.
    SecretForItsUrl {
        secret: meka_base::error::McpSecretKind,
        stored_for: Option<String>,
    },
}

impl CredentialNeed {
    /// The need `error` reports, when it reports one.
    pub(crate) fn of(error: &MekaError) -> Option<Self> {
        match error {
            MekaError::McpLoginRequired { .. } => Some(Self::Login),
            MekaError::McpSecretForAnotherUrl {
                secret, stored_for, ..
            } => Some(Self::SecretForItsUrl {
                secret: *secret,
                stored_for: stored_for.clone(),
            }),
            _ => None,
        }
    }

    /// The refusal that says it about `server_name`, for a surface to word with its remedy.
    pub fn refusal(&self, server_name: &str) -> MekaError {
        match self {
            Self::Login => MekaError::McpLoginRequired {
                server_name: server_name.to_string(),
            },
            Self::SecretForItsUrl { secret, stored_for } => MekaError::McpSecretForAnotherUrl {
                server_name: server_name.to_string(),
                secret: *secret,
                stored_for: stored_for.clone(),
            },
        }
    }

    /// The bare cause, with no remedy, for the state a failed server records.
    fn cause(&self) -> String {
        match self {
            Self::Login => "no OAuth credentials for its URL".to_string(),
            Self::SecretForItsUrl {
                secret,
                stored_for: Some(origin),
            } => format!(
                "the stored {label} was given for {origin}, not its URL",
                label = secret.label()
            ),
            Self::SecretForItsUrl {
                secret,
                stored_for: None,
            } => format!(
                "the stored {label} was given for no configured server",
                label = secret.label()
            ),
        }
    }
}

/// Why the manager took a server's entry out of service. Recorded on the entry where it stops, so a
/// request that still holds the entry is told what happened rather than a state the configuration
/// does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// The server was removed from the configuration.
    Removed,
    /// A change to what its connection is made from restarted the server, and a new entry serves
    /// its name.
    Replaced,
    /// The process is shutting down.
    ShuttingDown,
}

impl CloseReason {
    /// What a request that finds the entry closed is told, after the server's name.
    pub(crate) const fn sentence(self) -> &'static str {
        match self {
            Self::Removed => "was removed from the configuration",
            Self::Replaced => "was restarted; make the call again",
            Self::ShuttingDown => "is shutting down",
        }
    }
}

impl ServerState {
    /// Why this server can't serve a tool call right now, or `None` when it can.
    ///
    /// Deliberately terse: it states the condition, with the remedy only where there is exactly
    /// one (a restarted server's call made again), and leaves the agent to decide the rest. "Still
    /// connecting" and "failed" are kept distinct because they call for opposite behavior, and
    /// collapsing them produces an agent that either gives up too early or retries forever.
    pub fn unavailable_reason(&self) -> Option<String> {
        match self {
            ServerState::Connected { .. } => None,
            ServerState::Pending => Some("is still connecting".to_string()),
            ServerState::Failed { error, .. } => Some(format!("is unavailable: {error}")),
            ServerState::Disabled => Some("is disabled in config".to_string()),
            ServerState::Closed(reason) => Some(reason.sentence().to_string()),
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            ServerState::Disabled => "disabled",
            ServerState::Closed(_) => "closed",
            ServerState::Pending => "pending",
            ServerState::Connected { .. } => "connected",
            ServerState::Failed { .. } => "failed",
        }
    }
}

/// One enabled server that isn't `Connected`, as reported by
/// [`McpClientManager::enabled_not_connected`].
#[derive(Clone)]
pub struct NotConnected {
    pub name: String,
    /// Whether this server gates the turn. See [`meka_base::config::McpServerConfig::required`].
    pub required: bool,
    pub state: ServerState,
}

/// A request's hold on the connection it runs on; see [`ServerEntry::live_connection`].
#[derive(Clone)]
pub(crate) struct LiveConnection {
    /// The connection's peer, which the request is sent through.
    pub(crate) peer: Peer<RoleClient>,
    /// Which of the entry's connections this is, for [`ServerEntry::renew_rejected`].
    pub(crate) generation: u64,
    /// Which connection this is to its handler, which a call registers under in the progress
    /// registry so what the server sends on this connection finds the calls made on it alone.
    pub(crate) connection: progress::ConnectionId,
    _service: Arc<McpRunningService>,
}

/// How hard a reconnect tries before it gives up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Persistence {
    /// The transport's schedule: five attempts over HTTP with a backoff between, one for stdio.
    Backoff,
    /// One attempt, for a connection the server rejected as unauthorized: a fresh `headers_helper`
    /// token either works at once or the next attempt runs the same helper again.
    Once,
}

/// What a reconnect that gives up leaves behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GiveUp {
    /// The transport had closed: the entry is recorded as failed and handed to the background
    /// retry.
    RecordFailure,
    /// The connection is still open: it goes on serving, and only the caller hears the failure.
    KeepConnection,
}

/// The manager a retried entry heals into, whose default its tools are classified against.
pub(crate) struct BackgroundRetry {
    pub(crate) manager: std::sync::Weak<McpClientManager>,
}

/// Whether the server rejected a request as unauthorized, by the HTTP status alone: rmcp reports a
/// 401 down the chain of the transport error it wraps, as an `AuthRequiredError` when the server
/// sent a challenge, as an unexpected response naming the status when it sent none, and as the
/// client's own status error on the requests it checks that way, a 401 whose body is a JSON-RPC
/// error included. Never read from what an error says in words, which a tool's own failure or a
/// URL's port can say too.
pub(crate) fn rejected_as_unauthorized(error: &ServiceError) -> bool {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    let ServiceError::TransportSend(error) = error else {
        return false;
    };
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error.error.as_ref());
    while let Some(cause) = current {
        if connector::chain_holds_auth_required(cause)
            || match cause.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
                Some(StreamableHttpError::UnexpectedServerResponse(response)) => {
                    response.starts_with("HTTP 401 ")
                }
                Some(StreamableHttpError::Client(client)) => {
                    client.status() == Some(reqwest::StatusCode::UNAUTHORIZED)
                }
                _ => false,
            }
        {
            return true;
        }
        current = cause.source();
    }
    false
}

/// `error` with the URLs in its words redacted, as `connector::record_connect_failure` redacts
/// what it records: a reconnect's refusal reaches the model and the session's history too, and a
/// server's `url` may name its key in the query string.
fn redact_mcp_error(error: MekaError) -> MekaError {
    match error {
        MekaError::McpConnection {
            server_name,
            message,
        } => MekaError::McpConnection {
            server_name,
            message: meka_base::text::redact_urls(&message),
        },
        MekaError::McpAuth {
            server_name,
            message,
        } => MekaError::McpAuth {
            server_name,
            message: meka_base::text::redact_urls(&message),
        },
        other => other,
    }
}

/// One server's tool listings: the lock that holds them to one at a time, and the asks made and
/// answered, which let an ask a later listing covered skip its own.
#[derive(Default)]
pub(crate) struct ToolListings {
    running: Mutex<()>,
    /// Asks made, counted from one.
    asked: std::sync::atomic::AtomicU64,
    /// The last ask a finished listing answered: every ask made before it started.
    answered: std::sync::atomic::AtomicU64,
    /// How many tools that listing registered.
    registered: std::sync::atomic::AtomicUsize,
}

/// Holds the lifecycle state of a single MCP server plus reconnection machinery. Wrapped in an
/// [`Arc`] and shared between the manager, the per-server tool adapters, and the resource/prompt
/// builtin tools so every caller sees the current service (or the current failure) via
/// [`Self::require_connected`].
pub struct ServerEntry {
    pub(crate) server_name: String,
    /// The entry as it runs and as it was handed in; see [`Self::config`] and
    /// [`Self::configured`]. Behind a lock because a change to the policy keys alone replaces both
    /// in place ([`McpClientManager::reconfigure_server`]); the keys the connection is made from
    /// never change for the life of an entry, so a reader may hold a snapshot across a connect.
    pub(crate) configs: std::sync::RwLock<EntryConfigs>,
    /// The server's credential generation when this entry was built, from
    /// [`TokenStore::mcp_credential_generations`]: a host serving the installation restarts an
    /// entry whose server's credentials have been written since, the one change the file cannot
    /// show.
    pub credential_generation: u64,
    pub(crate) token_store: Option<TokenStore>,
    pub(crate) client_context: Arc<McpClientContext>,
    pub state: RwLock<ServerState>,
    pub(crate) reconnect_lock: Mutex<()>,
    /// When a renewal after a rejection as unauthorized was last tried; see
    /// [`Self::renew_rejected`].
    pub(crate) renewal_tried_at: std::sync::Mutex<Option<std::time::Instant>>,
    /// Fired when the manager takes the entry out, so a connect or a retry in flight on it ends at
    /// once rather than at its bound, child and all; a shutdown ends every entry's through
    /// `connects` instead.
    pub(crate) removed: Removal,
    /// Cap on one call to this server's tools: `ResolvedConfig::mcp_tool_timeout`, carried here
    /// because the adapter that makes the call holds the entry and nothing of the process.
    pub(crate) tool_call_timeout: std::time::Duration,
    /// The installation a relative `headers_helper` is found in, carried here for the reason
    /// [`Self::tool_call_timeout`] is.
    pub(crate) directories: meka_base::paths::Directories,
    /// Why this server's configuration may not be sent at all, when it may not: its `headers` or
    /// `env` name a variable the environment did not supply, so the request would carry the
    /// literal `${NAME}`. Read by every door that connects, because marking the entry `Failed`
    /// alone is not enough: the connector takes every non-disabled entry, and the retry loop would
    /// keep sending the literal for the life of the process.
    pub(crate) refused: Option<String>,
    /// The instructions the handshake carried (`InitializeResult.instructions`, or
    /// `DiscoverResult.instructions` on a modern connection), restamped on every `Connected`
    /// transition.
    ///
    /// Not a `OnceLock`: the MCP spec's "instructions are immutable for the lifetime of the
    /// connection" is about the connection, and a reconnect *is* a new connection with a new
    /// `InitializeResult`, while this entry outlives both. Set once, a redeployed server's first
    /// handshake rides `meka_agent::prompt::WorldSnapshot` into the model's context every turn for
    /// the rest of the process.
    ///
    /// A `std::sync::RwLock` and not a `tokio` one because
    /// [`McpClientManager::server_instructions`] is synchronous and is called while building
    /// the per-turn context; the guard is never held across an await.
    pub(crate) instructions: std::sync::RwLock<Option<String>>,
    /// `[mcp].connect_timeout`, copied here so the request helpers that run outside the
    /// manager can honor it. Without it [`bounded`] falls back to its own constant and a
    /// configured timeout applies to `tools/list` but silently not to `resources/read` or
    /// `prompts/get`.
    pub(crate) request_timeout: OnceLock<std::time::Duration>,
    /// What [`connector::retry_until_connected`] needs to own this entry once a reconnect gives
    /// up, set when the connector starts; an entry of a manager that never started one (a
    /// throwaway for `meka mcp reconnect`) has no background to hand it to.
    pub(crate) background_retry: OnceLock<BackgroundRetry>,
    /// How many tools the last `tools/list` read and dropped to stay under
    /// [`MAX_MCP_TOOLS_PER_SERVER`]: the rest of the page that crossed it, since no page after it
    /// is read, so a server may offer more than this. Recorded so the cap is *disclosed* rather
    /// than only logged: a tool that vanished between
    /// what the server offers and what Meka registered is indistinguishable, from the outside,
    /// from a tool the server never had.
    pub dropped_tools: std::sync::atomic::AtomicUsize,
    /// This server's tool listings, one at a time; see [`McpClientManager::list_and_register`].
    pub(crate) listings: ToolListings,
    /// Which connection is live, counted up on each one adopted, so requests that met the end of
    /// the same connection share one reconnect; see [`Self::on_a_connection`].
    pub(crate) connection: std::sync::atomic::AtomicU64,
    /// What the model subscribed to on this server, carried onto every connection the entry
    /// adopts; see `subscriptions.rs`.
    pub(crate) subscriptions: subscriptions::Subscriptions,
    /// Whether this stdio server has completed a legacy handshake after not answering the probe,
    /// so a later connect skips the probe and its wait. Kept for the life of the process, which
    /// the spec allows a client across restarts of one server configuration. Set only by a
    /// handshake that succeeded: one that fails, or that the connect's bound cuts short, leaves
    /// no verdict, so a server replaced or merely slow in the meantime is probed again.
    pub(crate) legacy_era: std::sync::atomic::AtomicBool,
    /// The manager's [`Connects`], which every connect of this entry counts itself in and ends on.
    pub(crate) connects: Arc<Connects>,
}

/// The manager's taking of one entry out: why, and the token that ends what runs on it.
#[derive(Default)]
pub(crate) struct Removal {
    /// Set before `token` fires, so whatever sees it fired can say why: the entry's state is
    /// written after, under a lock a connect landing meanwhile holds.
    reason: OnceLock<CloseReason>,
    token: CancellationToken,
}

impl Removal {
    /// Record `reason` and end what runs on the entry.
    fn take_out(&self, reason: CloseReason) {
        if let Err(again) = self.reason.set(reason) {
            tracing::debug!("an MCP entry taken out already was taken out again ({again:?})");
        }
        self.token.cancel();
    }

    /// Whether the entry has been taken out.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Resolves once the entry has been taken out.
    pub(crate) fn cancelled(&self) -> tokio_util::sync::WaitForCancellationFuture<'_> {
        self.token.cancelled()
    }

    /// Why the entry was taken out, once it has been.
    fn reason(&self) -> Option<CloseReason> {
        self.reason.get().copied()
    }
}

/// One entry's two configurations, replaced together.
pub(crate) struct EntryConfigs {
    /// The entry as it runs, from [`settle_entry`].
    pub(crate) settled: Arc<McpServerConfig>,
    /// The entry as it was handed in.
    configured: Arc<McpServerConfig>,
}

#[cfg(any(test, feature = "testing"))]
impl EntryConfigs {
    /// `config` as both of an entry's configurations, for a test building a [`ServerEntry`] by
    /// hand.
    pub(crate) fn lock_for_test(config: McpServerConfig) -> std::sync::RwLock<Self> {
        std::sync::RwLock::new(Self {
            settled: Arc::new(config.clone()),
            configured: Arc::new(config),
        })
    }
}

impl ServerEntry {
    /// The entry as it runs: every `${VAR}` expanded and what it leaves unsaid settled under the
    /// `[mcp]` defaults.
    pub(crate) fn config(&self) -> Arc<McpServerConfig> {
        Arc::clone(&meka_base::sync::read(&self.configs).settled)
    }

    /// The entry as it was handed in, from `config.toml` or a door's body, every `${VAR}` a
    /// reference still and a `required` or `deferral` it leaves out left out: what the doors that
    /// show, edit or compare the entry read, since what a reference expands to in [`Self::config`]
    /// may be the secret it keeps out of the file, and a default settled there is not the file's
    /// word.
    pub fn configured(&self) -> Arc<McpServerConfig> {
        Arc::clone(&meka_base::sync::read(&self.configs).configured)
    }

    /// Whether this entry is one a connector connects: enabled, and not refused for a secret the
    /// environment did not supply, which is failed for good.
    fn wants_connecting(&self) -> bool {
        !self.config().disabled.unwrap_or(false) && self.refused.is_none()
    }

    /// The configured per-request bound, or [`DEFAULT_MCP_REQUEST_TIMEOUT`] before the connector
    /// has started (tests, and the window before `start_connector`).
    pub(crate) fn request_timeout(&self) -> std::time::Duration {
        self.request_timeout
            .get()
            .copied()
            .unwrap_or(DEFAULT_MCP_REQUEST_TIMEOUT)
    }

    /// Returns the server's `InitializeResult.instructions` (sanitized + truncated to
    /// [`MAX_MCP_DESCRIPTION_CHARS`]) if the current connection advertised one.
    pub(crate) fn instructions(&self) -> Option<String> {
        meka_base::sync::read(&self.instructions).clone()
    }

    /// Record what a handshake's `InitializeResult` said, replacing whatever the previous one said.
    ///
    /// Takes the raw string rather than the service, so the sanitizing and the truncating live in
    /// one place and can be exercised without a peer.
    pub(crate) fn record_instructions(&self, raw: Option<String>) {
        let captured = raw.map(|raw| {
            truncate(
                &meka_base::text::sanitize_text(&raw),
                MAX_MCP_DESCRIPTION_CHARS,
            )
        });
        // Unconditional, including the `None` a reconnect to a server that has stopped advertising
        // instructions produces. Anything else would leave the previous connection's text standing
        // as if the new one had repeated it.
        *meka_base::sync::write(&self.instructions) = captured;
    }

    /// Snapshot of the current lifecycle state. `Connected` carries an `Arc<McpRunningService>`
    /// which is cheap to clone.
    pub async fn state(&self) -> ServerState {
        self.state.read().await.clone()
    }

    pub(crate) fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Whether a handshake has landed on this entry, whatever became of the connection since: a
    /// server whose first tool listing failed has connected, and is `Failed`.
    pub fn has_connected(&self) -> bool {
        self.connection.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    /// `tools/list`, bounded in both time and count.
    ///
    /// A listing follows the server's pagination cursor, so a server that answers slowly holds the
    /// caller open with no deadline, and one that keeps handing back cursors grows the tool set
    /// without limit unless the reading stops ([`list_paged`]). Every caller (the connect path, a
    /// `tools/list_changed` refresh and `meka mcp tools`) wants both bounds.
    pub(crate) async fn list_tools_bounded(
        &self,
        timeout: std::time::Duration,
    ) -> Result<Vec<rmcp::model::Tool>> {
        // Held while it runs, as every request's is, so a shutdown's grace waits for it too.
        let connection = self.live_connection().await?;
        let peer = &connection.peer;
        let listing = list_paged(MAX_MCP_TOOLS_PER_SERVER, |params| async move {
            let page = peer.list_tools(Some(params)).await?;
            Ok((page.tools, page.next_cursor))
        });
        let listed = tokio::time::timeout(timeout, listing)
            .await
            .map_err(|_elapsed| MekaError::McpConnection {
                server_name: self.server_name.clone(),
                message: format!("tools/list timed out after {timeout:?}"),
            })?;
        let listed = match listed {
            // "Method not found" is how a server without tools, one of resources or prompts alone,
            // answers: it has none to list, which is not a listing that failed.
            Err(ServiceError::McpError(error))
                if error.code == rmcp::model::ErrorCode::METHOD_NOT_FOUND =>
            {
                Vec::new()
            }
            listed => listed.map_err(|error| MekaError::McpConnection {
                server_name: self.server_name.clone(),
                message: format!("failed to list tools: {error}"),
            })?,
        };
        drop(connection);

        let advertised = listed.len();
        let kept = cap_listing(listed, MAX_MCP_TOOLS_PER_SERVER, "tools", &self.server_name);
        self.dropped_tools.store(
            advertised.saturating_sub(kept.len()),
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(kept)
    }
}

impl ServerEntry {
    /// Return the live peer if the server is currently `Connected`; otherwise return an error
    /// describing the current lifecycle state. Every tool dispatch / list-call path funnels through
    /// this so the "MCP X not ready" error surfaces at one site.
    pub(crate) async fn require_connected(&self) -> Result<Peer<RoleClient>> {
        let state = self.state.read().await;
        if let ServerState::Connected { service } = &*state {
            return Ok(service.peer().clone());
        }
        let reason = state.unavailable_reason();
        drop(state);
        Err(self.unavailable(reason))
    }

    /// The refusal for a request that finds the server other than connected, in the words of the
    /// state it found, read under the guard it found it with. Same wording the unregistered-tool
    /// path uses, so one condition reads one way however the agent reached it.
    fn unavailable(&self, reason: Option<String>) -> MekaError {
        MekaError::McpConnection {
            server_name: self.server_name.clone(),
            message: reason.unwrap_or_else(|| "is unavailable".to_string()),
        }
    }

    /// The live connection, taken for one request: its peer, which connection it is, read with it
    /// so the request knows what it ran on when the answer says the connection is no good, and the
    /// service itself, held while the request runs so a replacement leaves this connection open
    /// under the requests already on it rather than ending them with a closed transport.
    pub(crate) async fn live_connection(&self) -> Result<LiveConnection> {
        let state = self.state.read().await;
        if let ServerState::Connected { service } = &*state {
            return Ok(LiveConnection {
                peer: service.peer().clone(),
                generation: self.connection.load(std::sync::atomic::Ordering::SeqCst),
                connection: service.service().connection(),
                _service: Arc::clone(service),
            });
        }
        let reason = state.unavailable_reason();
        drop(state);
        Err(self.unavailable(reason))
    }

    /// Run `attempt` on the live connection, and once more on a fresh one when the first ended in
    /// what a fresh one mends: a transport that closed, or, on a server whose headers come from
    /// `headers_helper`, a rejection as unauthorized, since the helper runs again on connect and
    /// its token may be what expired. Requests that met the end of the same connection share one
    /// reconnect. The attempt holds its connection, so a replacement another request makes does
    /// not cut it short.
    ///
    /// The one door every request to the server takes but these: a tool listing, whose reconnect
    /// would re-list inside the listing it came from, so a listing that fails keeps the tools it
    /// had and the next request mends the connection; and what a connection carries over for
    /// itself when it is adopted (its notification stream, or a legacy server's subscriptions),
    /// which a mend would only carry over again.
    pub(crate) async fn on_a_connection<T, F, Fut>(
        self: &Arc<Self>,
        cancellation: &CancellationToken,
        attempt: F,
    ) -> Result<std::result::Result<T, ServiceError>>
    where
        F: Fn(LiveConnection) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<T, ServiceError>>,
    {
        let first = self.live_connection().await?;
        match attempt(first.clone()).await {
            Err(ServiceError::TransportClosed) => self.reconnect(cancellation).await?,
            Err(error)
                if self.config().headers_helper.is_some() && rejected_as_unauthorized(&error) =>
            {
                if !self.renew_rejected(first.generation, cancellation).await? {
                    return Ok(Err(error));
                }
            }
            settled => return Ok(settled),
        }
        drop(first);
        let second = self.live_connection().await?;
        Ok(attempt(second).await)
    }

    /// Replace connection `seen` with a fresh one, whether or not its transport has closed: what a
    /// person asking for a reconnect needs. Serialized on `reconnect_lock` like
    /// [`Self::reconnect`]; a caller that finds `seen` replaced already returns at once.
    pub(crate) async fn reconnect_replacing(
        self: &Arc<Self>,
        seen: u64,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        let _guard = tokio::select! {
            guard = self.reconnect_lock.lock() => guard,
            _ = cancellation.cancelled() => return Err(MekaError::Interrupted),
        };
        if self.connection.load(std::sync::atomic::Ordering::SeqCst) != seen {
            return Ok(());
        }
        self.replace_connection(cancellation, Persistence::Backoff)
            .await
    }

    /// Replace the live connection under `reconnect_lock`, which the caller holds. A connection
    /// still open is replaced only by one that opened: giving up leaves it serving, where a closed
    /// one is recorded as failed.
    async fn replace_connection(
        self: &Arc<Self>,
        cancellation: &CancellationToken,
        persistence: Persistence,
    ) -> Result<()> {
        if let Some(reason) = &self.refused {
            return Err(MekaError::McpConnection {
                server_name: self.server_name.clone(),
                message: reason.clone(),
            });
        }
        let given_up = if self.needs_reconnect().await {
            GiveUp::RecordFailure
        } else {
            GiveUp::KeepConnection
        };
        self.reconnect_attempts(cancellation, given_up, persistence)
            .await
    }

    /// Replace connection `seen`, which the server rejected as unauthorized, with one that runs
    /// `headers_helper` again; whether a new connection is there to retry on. Once per
    /// [`RENEWAL_INTERVAL`], however the try ended: the requests that meet a rejection in the
    /// meantime get their own back at once, so a server that keeps rejecting the helper's token,
    /// at the handshake or after it, costs no request a reconnect, and a helper that failed for a
    /// moment is tried again once the interval has passed.
    pub(crate) async fn renew_rejected(
        self: &Arc<Self>,
        seen: u64,
        cancellation: &CancellationToken,
    ) -> Result<bool> {
        let _guard = tokio::select! {
            guard = self.reconnect_lock.lock() => guard,
            _ = cancellation.cancelled() => return Err(MekaError::Interrupted),
        };
        if self.connection.load(std::sync::atomic::Ordering::SeqCst) != seen {
            return Ok(true);
        }
        // Stamped ahead of the try, so one cut short by its request's bound counts as well, and
        // whatever connection it was for: one that opened and is rejected all the same is not
        // renewed again on the next. A stop by the person asking puts the last stamp back.
        let previous = {
            let mut tried = meka_base::sync::lock(&self.renewal_tried_at);
            if tried.is_some_and(|at| at.elapsed() < RENEWAL_INTERVAL) {
                return Ok(false);
            }
            tried.replace(std::time::Instant::now())
        };
        tracing::info!(
            "MCP server '{name}' rejected a request as unauthorized; reconnecting once to run \
             `headers_helper` again",
            name = self.server_name
        );
        match self
            .replace_connection(cancellation, Persistence::Once)
            .await
        {
            Ok(()) => Ok(true),
            Err(MekaError::Interrupted) => {
                *meka_base::sync::lock(&self.renewal_tried_at) = previous;
                Err(MekaError::Interrupted)
            }
            Err(error) => {
                tracing::warn!(
                    "failed to renew MCP server '{name}' after it rejected a request as \
                     unauthorized; not trying again for {RENEWAL_INTERVAL:?}: {error}",
                    name = self.server_name
                );
                Ok(false)
            }
        }
    }

    /// The refusal for a request that finds this entry closed for `reason`, in the words its
    /// state gives it, so one closing reads one way at every door that meets it.
    fn closed_refusal(&self, reason: CloseReason) -> MekaError {
        MekaError::McpConnection {
            server_name: self.server_name.clone(),
            message: reason.sentence().to_string(),
        }
    }

    /// The refusal a connect ended by a shutdown answers with.
    pub(crate) fn shutdown_refusal(&self) -> MekaError {
        self.closed_refusal(CloseReason::ShuttingDown)
    }

    /// The refusal for a connection that landed after this entry was taken out or the stop fired:
    /// nothing holds the entry to adopt it.
    pub(crate) fn ended_refusal(&self) -> MekaError {
        match self.removed.reason() {
            Some(reason) => self.closed_refusal(reason),
            None => self.shutdown_refusal(),
        }
    }

    /// The protocol version this entry's connection speaks, when it has one: the server's answer
    /// to the probe, or the one `initialize` settled on.
    pub async fn protocol_version(&self) -> Option<ProtocolVersion> {
        match &*self.state.read().await {
            ServerState::Connected { service } => service
                .peer()
                .peer_info()
                .map(|info| info.protocol_version.clone()),
            _ => None,
        }
    }

    /// Make `service` this entry's connection: the state, the instructions the handshake or the
    /// discover carried, and what the model subscribed to, carried over onto it.
    ///
    /// The one door onto `Connected`, for the first connect, the cold-start retry and a reconnect
    /// alike, so none of them can leave a subscription behind on the connection that closed, and
    /// none can bring a server up behind a shutdown or a removal: a connect that lands once either
    /// has fired is refused here, under the state lock the shutdown takes after firing it, and
    /// `service` is closed, child and all. The set is carried over beside the connection rather
    /// than ahead of it, so a server slow to acknowledge its stream delays no tool discovery and
    /// no call waiting on a reconnect. The connection `service` replaces is let go through
    /// [`Self::retire`], so a stdio one nothing holds is closed, child and all, before this
    /// returns.
    pub(crate) async fn adopt_connection(
        self: &Arc<Self>,
        service: McpRunningService,
    ) -> Result<()> {
        let mut state = self.state.write().await;
        if self.connects.stopping().is_cancelled() || self.removed.is_cancelled() {
            drop(state);
            // Closed rather than dropped: a drop leaves the transport to a task the runtime may
            // never poll again on its way out, and with it the child a stdio transport owns.
            close_service(&self.server_name, service).await;
            return Err(self.ended_refusal());
        }
        self.record_instructions(
            service
                .peer()
                .peer_info()
                .and_then(|info| info.instructions.clone()),
        );
        let previous = std::mem::replace(&mut *state, ServerState::Connected {
            service: Arc::new(service),
        });
        self.connection
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        drop(state);
        // Ahead of the previous connection's close, which a server that ignores its stdin closing
        // holds for its whole bound.
        tokio::spawn(subscriptions::resumption(Arc::clone(self)));
        self.retire(previous).await;
        Ok(())
    }

    /// Let go of the connection in `previous`, the state this entry has just left, if it held one;
    /// see [`Connects::retire`].
    pub(crate) async fn retire(&self, previous: ServerState) {
        if let ServerState::Connected { service } = previous {
            self.connects.retire(&self.server_name, service).await;
        }
    }

    /// Transport-close check used by [`Self::reconnect`]. Returns false if the server isn't
    /// `Connected` (there's nothing to reconnect).
    pub(crate) async fn needs_reconnect(&self) -> bool {
        match &*self.state.read().await {
            ServerState::Connected { service } => service.peer().is_transport_closed(),
            _ => false,
        }
    }

    /// Reopen this server's transport after it closed under a `Connected` state, serialized on
    /// `reconnect_lock` so concurrent tool calls do not stampede; a caller that finds the
    /// transport reopened already returns at once. Each attempt is bounded by the connect timeout
    /// and raced against `cancellation`, so a peer that accepts the connection and never answers
    /// `initialize` cannot hold a turn past a stop. Giving up leaves the entry `Failed` and hands
    /// it to the background retry, so `meka mcp list` says what is true and a later call is
    /// refused in the state's words rather than paying the whole backoff again.
    ///
    /// Schedule: five attempts, 1 s, 2 s, 4 s and 8 s apart. Only remote (HTTP) transports go
    /// through backoff; a dead stdio child has to be respawned and retry-after-sleep doesn't help.
    pub(crate) async fn reconnect(
        self: &Arc<Self>,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        let _guard = tokio::select! {
            guard = self.reconnect_lock.lock() => guard,
            _ = cancellation.cancelled() => return Err(MekaError::Interrupted),
        };

        if !self.needs_reconnect().await {
            return Ok(());
        }
        if let Some(reason) = &self.refused {
            return Err(MekaError::McpConnection {
                server_name: self.server_name.clone(),
                message: reason.clone(),
            });
        }

        tracing::warn!(
            "MCP server '{server_name}' transport closed; attempting reconnect",
            server_name = self.server_name
        );
        self.reconnect_attempts(cancellation, GiveUp::RecordFailure, Persistence::Backoff)
            .await
    }

    /// The attempts [`Self::reconnect`] makes and what giving up leaves behind, under the lock the
    /// caller holds.
    ///
    /// The connect future is `!Send` for an OAuth-authenticated server (rmcp's auth module holds a
    /// `!Sync` closure slot across an await), so each attempt is driven on a `spawn_blocking`
    /// thread with the outer runtime's `Handle` to keep `Tool::execute`'s `Send` bound satisfied.
    /// The caller's stop, the bound and a shutdown all end it from inside its own future, and the
    /// thread is waited for, so a connect that lands is adopted or refused and closed, never
    /// dropped with a handle nobody awaits.
    async fn reconnect_attempts(
        self: &Arc<Self>,
        cancellation: &tokio_util::sync::CancellationToken,
        given_up: GiveUp,
        persistence: Persistence,
    ) -> Result<()> {
        let max_attempts: u32 = match (self.config().transport, persistence) {
            (McpTransport::Stdio, _) | (_, Persistence::Once) => 1,
            (McpTransport::Http, Persistence::Backoff) => 5,
        };
        let bound = self.request_timeout();
        let mut last_error: Option<MekaError> = None;
        for attempt in 0..max_attempts {
            if attempt > 0 {
                // 1 s, 2 s, 4 s, 8 s between the five attempts.
                let delay_secs = std::cmp::min(30u64, 1u64 << (attempt - 1));
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(delay_secs)) => {}
                    _ = cancellation.cancelled() => return Err(MekaError::Interrupted),
                    _ = self.connects.stopping().cancelled() => return Err(self.shutdown_refusal()),
                    _ = self.removed.cancelled() => return Err(self.ended_refusal()),
                }
            }
            let handle = tokio::runtime::Handle::current();
            let entry = Arc::clone(self);
            let stop = cancellation.clone();
            let connecting = self.connects.connecting();
            // The bound and every stop sit inside the blocking thread's own future, which is the
            // one thing that can end it: dropping the join handle out here abandons the thread,
            // and with it the child the connect was spawning or the connection it lands.
            let connect = tokio::task::spawn_blocking(move || {
                let _connecting = connecting;
                handle.block_on(async {
                    tokio::select! {
                        biased;
                        _ = entry.connects.stopping().cancelled() => None,
                        _ = entry.removed.cancelled() => None,
                        _ = stop.cancelled() => Some(Err(MekaError::Interrupted)),
                        result = tokio::time::timeout(bound, connector::connect_server(&entry)) => {
                            Some(result.unwrap_or_else(|_elapsed| Err(MekaError::McpConnection {
                                server_name: entry.server_name.clone(),
                                message: format!("reconnect timed out after {bound:?}"),
                            })))
                        }
                    }
                })
            });
            // Counted until the service is adopted or refused: the thread's own count ends when
            // its future returns, and a shutdown must not pass between the two.
            let landing = self.connects.connecting();
            let result = connect.await;

            match result {
                // Ended by a shutdown or by the entry's taking out, said in the words of whichever
                // it was: the entry is closed or about to be, so nothing is recorded against it and
                // no retry spawned.
                Ok(None) => return Err(self.ended_refusal()),
                Ok(Some(Err(MekaError::Interrupted))) => return Err(MekaError::Interrupted),
                Ok(Some(Ok(new_service))) => {
                    self.adopt_connection(new_service).await?;
                    drop(landing);
                    tracing::info!(
                        "reconnected to MCP server '{server_name}' on attempt {attempt}",
                        server_name = self.server_name,
                        attempt = attempt + 1
                    );
                    self.relist_after_reconnect().await;
                    return Ok(());
                }
                Ok(Some(Err(error))) => {
                    let error = redact_mcp_error(error);
                    tracing::warn!(
                        "MCP server '{server_name}' reconnect attempt {attempt} failed: {error}",
                        server_name = self.server_name,
                        attempt = attempt + 1
                    );
                    last_error = Some(error);
                }
                Err(join_error) => {
                    tracing::warn!(
                        "MCP server '{server_name}' reconnect task join error on attempt {attempt}: {join_error}",
                        server_name = self.server_name,
                        attempt = attempt + 1
                    );
                    last_error = Some(MekaError::McpConnection {
                        server_name: self.server_name.clone(),
                        message: format!("reconnect task join error: {join_error}"),
                    });
                }
            }
        }

        // Given up: the entry says so, through the door every connect failure is recorded by,
        // and the background retry owns it from here. Left `Connected` over the dead transport,
        // `meka mcp list` says connected, every later call pays the whole backoff again, and
        // nothing retries in between.
        let error = last_error.unwrap_or_else(|| MekaError::McpConnection {
            server_name: self.server_name.clone(),
            message: "reconnect made no attempt".to_string(),
        });
        // Asked again now: the connection kept for its being open may have closed while the
        // attempts ran, and a kept one over a closed transport is the state this records away.
        if given_up == GiveUp::KeepConnection && !self.needs_reconnect().await {
            return Err(error);
        }
        let (cause, needs) = connector::failure_cause(&error);
        connector::record_connect_failure(
            self,
            &self.state().await,
            &self.server_name,
            cause,
            needs,
        )
        .await;
        if let Some(retry) = self.background_retry.get() {
            tokio::spawn(connector::retry_until_connected(
                Arc::clone(self),
                retry.manager.clone(),
                bound,
                connector::INITIAL_RETRY_BACKOFF,
            ));
        }
        Err(error)
    }

    /// Re-list this server's tools after a reconnect has swapped in a new transport.
    ///
    /// Ending a reconnect at the transport, on the reasoning that the tool adapters already exist
    /// and resolve the live peer at dispatch time, leaves the tool list stale. That is true of
    /// *dispatch* and not of the *list*: the peer on the other side is a new session with a new
    /// `InitializeResult`, and a fresh `initialize` produces no `tools/list_changed` because the
    /// client is expected to list. A server redeployed with a tool dropped would keep being
    /// advertised, and one added would never be learned.
    ///
    /// Inline rather than spawned: the four resource and prompt retry sites reconnect and then
    /// immediately retry their request, and a listing that lands after the retry would leave the
    /// window this exists to close. The cost is one `tools/list` on a connection that has just
    /// completed a full handshake.
    ///
    /// A failure here is a `warn!` rather than a failed reconnect. The transport is back, which is
    /// what the caller asked for, and the stale tool set is the condition that already held.
    async fn relist_after_reconnect(&self) {
        let Some(manager) = self
            .client_context
            .manager()
            .and_then(|manager| manager.upgrade())
        else {
            // No manager means nothing is holding a registry to update: the shape the unit tests
            // build, and the shape a shutting-down process ends in.
            return;
        };
        // This entry, and not whatever the manager holds under the name now: a server replaced
        // while its reconnect ran has a new entry, whose listing is that entry's connect's to make.
        let Some(entry) = manager.held(self) else {
            tracing::debug!(
                "MCP server '{server_name}' was removed while it reconnected; its tools are not \
                 re-listed",
                server_name = self.server_name
            );
            return;
        };
        match manager.refresh_server_tools(&entry).await {
            Ok(count) => tracing::info!(
                "MCP server '{server_name}' re-registered {count} tool(s) after reconnect",
                server_name = self.server_name
            ),
            Err(error) => tracing::warn!(
                "failed to re-list tools for MCP server '{server_name}' after reconnect; keeping the \
                 previous set: {error}",
                server_name = self.server_name
            ),
        }
    }
}

/// Runtime tuning for the background MCP connector. Pulled from `ResolvedConfig` by the binary; the
/// manager uses it directly.
pub struct McpRuntimeConfig {
    /// Per-server wrap around connect + the probe or `initialize` + `list_tools`.
    pub connect_timeout: std::time::Duration,
    /// Max concurrent stdio spawns, from `[mcp].stdio_concurrency`.
    pub stdio_concurrency: usize,
    /// Max concurrent HTTP connects, from `[mcp].http_concurrency`.
    pub http_concurrency: usize,
}

impl McpRuntimeConfig {
    pub fn from_config(config: &meka_base::config::ResolvedConfig) -> Self {
        Self {
            connect_timeout: config.mcp_connect_timeout,
            stdio_concurrency: config.mcp_stdio_concurrency,
            http_concurrency: config.mcp_http_concurrency,
        }
    }
}

impl McpClientManager {
    /// Validate configs and build a manager with every entry `Disabled` or `Pending`.
    ///
    /// Spawns no process or network work; [`Self::start_connector`] does, once the registries have
    /// subscribed, so the connector can register tools into them as each server comes up without
    /// any registry having to exist before config validation.
    #[cfg(any(test, feature = "testing"))]
    pub async fn prepare(
        configs: &[McpServerConfig],
        mcp_default_permission: Option<Permission>,
        token_store: Option<TokenStore>,
        client_context: Arc<McpClientContext>,
        tool_call_timeout: std::time::Duration,
    ) -> Result<Arc<Self>> {
        Self::prepare_with_overlay(
            configs,
            meka_base::config::McpOverlay::default(),
            mcp_default_permission,
            token_store,
            client_context,
            tool_call_timeout,
            &meka_base::paths::Directories::new(None, None),
        )
        .await
    }

    /// Validate configs and build a manager with every entry `Disabled` or `Pending`, under the
    /// overlay a host resolved, settled onto every entry made now or added later. Spawns
    /// no process or network work; [`Self::start_connector`] does, once the registries have
    /// subscribed, so the connector can register tools into them as each server comes up without
    /// any registry having to exist before config validation.
    pub async fn prepare_with_overlay(
        configs: &[McpServerConfig],
        overlay: meka_base::config::McpOverlay,
        mcp_default_permission: Option<Permission>,
        token_store: Option<TokenStore>,
        client_context: Arc<McpClientContext>,
        tool_call_timeout: std::time::Duration,
        directories: &meka_base::paths::Directories,
    ) -> Result<Arc<Self>> {
        let mut servers = HashMap::new();
        let mut pending: Vec<Arc<ServerEntry>> = Vec::new();
        let connects = Connects::new();

        sanitize::validate_server_entries(configs).map_err(MekaError::Config)?;
        let generations = match &token_store {
            Some(store) => store.mcp_credential_generations().await?,
            None => HashMap::new(),
        };
        let basis = EntryBasis {
            token_store: token_store.as_ref(),
            client_context: &client_context,
            tool_call_timeout,
            directories,
            connects: &connects,
        };
        for original_config in configs {
            let entry = build_entry(
                original_config,
                &overlay,
                generations.get(&original_config.name).copied().unwrap_or(0),
                &basis,
            )?;
            // A refused entry is not pending: it is failed for good, and the connector's
            // post-settle retry only looks at what it was handed.
            if entry.wants_connecting() {
                pending.push(Arc::clone(&entry));
            }
            servers.insert(original_config.name.clone(), entry);
        }

        // Initialize the watch with `true` when nothing will ever be pending (all servers disabled,
        // or no servers configured) so callers of `all_ready` / `await_settled` short-circuit
        // immediately. `send` on a Sender with no receivers errors and drops the value, so the
        // initial-value path is the only safe pre-subscription way to publish settled.
        let initial_settled = pending.is_empty();
        let (settled_tx, _) = tokio::sync::watch::channel(initial_settled);
        let manager = Arc::new(Self {
            servers: std::sync::RwLock::new(servers),
            removed: std::sync::Mutex::default(),
            client_context,
            mcp_default_permission,
            overlay: OnceLock::from(overlay),
            settled: settled_tx,
            pending_entries: std::sync::Mutex::new(Some(pending)),
            tools_snapshot: tokio::sync::RwLock::new(std::collections::BTreeMap::new()),
            observers: tokio::sync::RwLock::new(Vec::new()),
            connect_timeout: OnceLock::new(),
            connects,
            token_store,
            tool_call_timeout,
            directories: directories.clone(),
        });
        Ok(manager)
    }

    /// Update the live snapshot for one server's tools and tell every observer. Called by the
    /// connector when a server reaches `Connected` and by `on_tool_list_changed` when a server
    /// signals a dynamic update.
    ///
    /// The snapshot is what a new subscriber is replayed; the fan-out keeps existing ones in sync
    /// without requiring them to re-subscribe. Both are given the whole [`ServerTools`], so a
    /// registry that subscribes later cannot end up with a different eager-vs-deferred split from
    /// one that was already here.
    async fn update_server_tools(&self, entry: &Arc<ServerEntry>, tools: ServerTools) {
        let server_name = entry.server_name.as_str();
        // A listing from an entry this manager no longer holds registers nothing: the server was
        // removed or replaced while the listing ran, and the tools belong to no configured server.
        if !self.holds(entry) {
            tracing::debug!("MCP server '{server_name}' was removed before its tools arrived");
            return;
        }
        // Snapshot first, then fan out. [`Self::subscribe`] does the mirror image, and the pairing
        // is what closes the window where an observer subscribing concurrently is missed by the
        // fan-out *and* subscribes before the snapshot names the update.
        self.tools_snapshot
            .write()
            .await
            .insert(server_name.to_string(), tools.clone());
        self.tell_observers(server_name, &tools).await;
    }

    /// Hand `tools` to every observer still alive, dropping the ones gone.
    async fn tell_observers(&self, server_name: &str, tools: &ServerTools) {
        self.observers
            .write()
            .await
            .retain(|observer| match observer.upgrade() {
                Some(observer) => {
                    observer.server_tools_changed(server_name, tools);
                    true
                }
                None => false,
            });
    }

    /// [`Self::update_server_tools`] for a caller holding the tools themselves.
    ///
    /// The one door for all three discovery paths (the connector's first `tools/list`, the refresh
    /// a `tools/list_changed` notification triggers, and the re-list [`Self::refresh_server_tools`]
    /// runs after a reconnect), so none of them can classify a tool differently from the others.
    ///
    /// `listed_under` is the policy the listing was built under. One the entry no longer holds, a
    /// permission or a tool list changed while the server listed, is listed under again first, so
    /// tools built under the policy it replaced never reach a session; a listing that fails then
    /// registers nothing.
    pub(crate) async fn register_server_tools(
        &self,
        entry: &Arc<ServerEntry>,
        tools: Vec<McpTool>,
        listed_under: Arc<McpServerConfig>,
    ) {
        let (mut tools, mut listed_under) = (tools, listed_under);
        while !Arc::ptr_eq(&listed_under, &entry.config()) {
            match connector::build_mcp_tools(
                entry,
                self.mcp_default_permission,
                self.request_timeout(),
            )
            .await
            {
                Ok((fresh, policy)) => (tools, listed_under) = (fresh, policy),
                Err(error) => {
                    tracing::warn!(
                        "failed to list MCP server '{name}' under its new policy: {error}",
                        name = entry.server_name
                    );
                    return;
                }
            }
        }
        self.update_server_tools(entry, ServerTools::from_tools(tools))
            .await;
    }

    /// How many observers the manager holds, a registry that is gone included until it is taken
    /// out.
    #[cfg(any(test, feature = "testing"))]
    pub async fn observers_for_test(&self) -> usize {
        self.observers.read().await.len()
    }

    /// Tell `observer` about every server's tools now, and about every change from here on.
    ///
    /// Pushes the observer *before* replaying the snapshot, so any concurrent
    /// [`Self::update_server_tools`] either fans out to it (push happened first) or has its result
    /// replayed (push happened second). The opposite ordering (read snapshot, then push) has a
    /// window where an update can land between the snapshot read and the push, with the observer
    /// missing it forever. An observer applies a listing idempotently, so the double delivery when
    /// both paths fire is harmless.
    ///
    /// Sessions subscribe their registry at `session/new` and pair it with [`Self::unsubscribe`] at
    /// `session/close`. Held weakly: `observer` is told for as long as the caller keeps it alive.
    pub async fn subscribe(&self, observer: &Arc<dyn ServerToolsObserver>) {
        self.observers.write().await.push(Arc::downgrade(observer));
        let snapshot = self.tools_snapshot.read().await;
        for (server_name, tools) in snapshot.iter() {
            observer.server_tools_changed(server_name, tools);
        }
    }

    /// Stop telling the observer with this [`ServerToolsObserver::identity`]. No-op if it is not
    /// subscribed.
    pub async fn unsubscribe(&self, identity: usize) {
        let mut observers = self.observers.write().await;
        observers.retain(|observer| {
            observer
                .upgrade()
                .is_some_and(|observer| observer.identity() != identity)
        });
    }

    /// What every entry is settled under, or the built-in defaults on a manager made without a
    /// resolved config.
    pub fn overlay(&self) -> &meka_base::config::McpOverlay {
        self.overlay.get_or_init(Default::default)
    }

    /// What becomes of the meta-tools: `[mcp].deferral`, or its default when nothing recorded it.
    pub fn deferral(&self) -> meka_base::config::Deferral {
        self.overlay().deferral
    }

    /// The bound to put on an MCP request made outside the connector.
    fn request_timeout(&self) -> std::time::Duration {
        self.connect_timeout
            .get()
            .copied()
            .unwrap_or(DEFAULT_MCP_REQUEST_TIMEOUT)
    }

    /// Spawn the background connector. Consumes the `Pending` entry list stashed by
    /// [`Self::prepare_with_overlay`] so subsequent calls are no-ops. Safe to call on managers
    /// with no pending entries.
    ///
    /// The connector writes tool discoveries through [`Self::update_server_tools`], which fans out
    /// to every observer subscribed via [`Self::subscribe`]. The caller does not pass a specific
    /// registry: attach yours first, then start the connector.
    pub fn start_connector(self: &Arc<Self>, runtime: McpRuntimeConfig) {
        // Recorded before the early return, so a second `start_connector` call still leaves the
        // timeout set for the request paths that read it.
        if self.connect_timeout.set(runtime.connect_timeout).is_err() {
            tracing::debug!("MCP connector already configured; keeping the first timeout");
        }
        // Every entry gets the same bound, so the request helpers that only hold an
        // `Arc<ServerEntry>` honor the configured timeout rather than falling back to the
        // module default.
        for (_, entry) in self.entries() {
            self.wire_entry(&entry, runtime.connect_timeout);
        }
        let Some(pending) = meka_base::sync::lock(&self.pending_entries).take() else {
            return;
        };
        let manager = Arc::clone(self);
        let settled = self.settled.clone();
        tokio::spawn(async move {
            connector::run_connector(pending, manager, runtime, settled).await;
        });
    }

    /// True when every enabled server has reached a terminal state (`Connected` or `Failed`).
    /// Returns `true` if there are no enabled servers configured. Non-blocking.
    pub fn all_ready(&self) -> bool {
        *self.settled.borrow()
    }

    /// Parks until the background connector finishes processing every enabled server. Returns
    /// immediately if already settled. Safe to call concurrently from multiple turn dispatches.
    pub async fn await_settled(&self) {
        let mut rx = self.settled.subscribe();
        if *rx.borrow() {
            return;
        }
        if rx.wait_for(|done| *done).await.is_err() {
            tracing::debug!("the MCP connector ended before it settled");
        }
    }

    /// Snapshot of enabled servers that are not currently `Connected` (still `Pending` or
    /// `Failed`), each paired with whether it is `required`. `meka_agent`'s turn gate stops
    /// only for the required ones; the rest are logged at `debug` and the session runs without
    /// them. Deliberately not `warn`: this is consulted on every turn, and a server that is down
    /// stays down, so warning here would print a line before every reply for the life of the
    /// session.
    pub async fn enabled_not_connected(&self) -> Vec<NotConnected> {
        let mut out = Vec::new();
        for (name, entry) in self.entries() {
            let state = entry.state().await;
            match state {
                ServerState::Connected { .. } | ServerState::Disabled | ServerState::Closed(_) => {}
                other => out.push(NotConnected {
                    name: name.clone(),
                    // Settled when the entry was made, so `None` is unreachable; read as optional,
                    // the default, rather than panicked on.
                    required: entry.config().required.unwrap_or(false),
                    state: other,
                }),
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Why a `mcp__<server>__<tool>` name isn't callable, when the reason is the server rather
    /// than the tool. `None` means this is not an MCP name, or names a server Meka has never heard
    /// of: both genuinely "unknown tool".
    ///
    /// Exists because a server that never connected registers no tools, so its names fall through
    /// to the agent's unknown-tool arm and the model is told the tool does not exist. It does
    /// exist; it is unreachable. An agent told "unknown" reasonably stops asking, which is the
    /// wrong lesson when the server is still connecting or is one `meka mcp reconnect` away. The
    /// prompt-level instructions, a skill, or a resumed conversation can all name a tool whose
    /// server is currently down.
    pub async fn unavailable_tool_reason(&self, tool_name: &str) -> Option<String> {
        let rest = tool_name.strip_prefix("mcp__")?;
        // Server names cannot contain `__` (`sanitize::normalize_server_name`), so the first
        // occurrence splits server from tool.
        let (server_name, _tool) = rest.split_once("__")?;
        let entry = self.entry(server_name)?;
        Some(format!(
            "MCP server '{}' {}",
            server_name,
            entry.state().await.unavailable_reason()?
        ))
    }

    pub fn server_entry(&self, server_name: &str) -> Option<Arc<ServerEntry>> {
        self.entry(server_name)
    }

    /// `name`'s entry, cloned out from under the lock.
    pub(crate) fn entry(&self, name: &str) -> Option<Arc<ServerEntry>> {
        meka_base::sync::read(&self.servers).get(name).cloned()
    }

    /// Whether `entry` is the one this manager holds under its name. A removed server's entry
    /// stays alive in the connect or the retry that was running on it, and what that finishes
    /// must not stand in for a server the operator took out.
    pub(crate) fn holds(&self, entry: &Arc<ServerEntry>) -> bool {
        self.held(entry).is_some()
    }

    /// The handle this manager holds on `entry`, when it is the one held under the name: for an
    /// entry that has only itself and needs the handle every door takes.
    pub(crate) fn held(&self, entry: &ServerEntry) -> Option<Arc<ServerEntry>> {
        self.entry(&entry.server_name)
            .filter(|held| std::ptr::eq(Arc::as_ptr(held), entry))
    }

    /// Every entry, by name in name order, cloned out from under the lock so a caller can await
    /// on each.
    fn entries(&self) -> Vec<(String, Arc<ServerEntry>)> {
        let mut entries: Vec<(String, Arc<ServerEntry>)> = meka_base::sync::read(&self.servers)
            .iter()
            .map(|(name, entry)| (name.clone(), Arc::clone(entry)))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }

    /// Every configured server as `config.toml` states it, references unexpanded, for the doors
    /// that take the configured list: a login, a logout, a detail shown to a client.
    pub fn server_configs(&self) -> Vec<McpServerConfig> {
        self.entries()
            .into_iter()
            .map(|(_, entry)| McpServerConfig::clone(&entry.configured()))
            .collect()
    }

    /// Give an entry what every connect after the connector started needs: the request bound and
    /// the background retry's handle on this manager. A second wiring of one entry is a no-op.
    fn wire_entry(
        self: &Arc<Self>,
        entry: &Arc<ServerEntry>,
        connect_timeout: std::time::Duration,
    ) {
        if entry.request_timeout.set(connect_timeout).is_err() {
            tracing::debug!(
                "MCP server {server_name} already has its request timeout",
                server_name = entry.server_name
            );
        }
        if entry
            .background_retry
            .set(BackgroundRetry {
                manager: Arc::downgrade(self),
            })
            .is_err()
        {
            tracing::debug!(
                "MCP server {server_name} already has its background retry",
                server_name = entry.server_name
            );
        }
    }

    /// Add a server to a running manager, as serving the installation does for an entry the file
    /// names and the manager does not run, and connect it in the background: the entry is
    /// answered at once, `pending` (or `disabled`, or `failed` for a secret the environment did
    /// not supply), and the connect runs as the startup connector's would, retried on a
    /// cold-start failure. `credential_generation` is the server's, read before this is asked. A
    /// name in use, or one Meka reserves, is refused.
    pub fn add_server(
        self: &Arc<Self>,
        config: &McpServerConfig,
        credential_generation: u64,
    ) -> Result<Arc<ServerEntry>> {
        let entry = self.prepare_entry(config, credential_generation)?;
        self.start_entry(entry)
    }

    /// `config` as an entry of this manager, through [`build_entry`], the one builder: validated,
    /// and reachable by nothing until [`Self::start_entry`] puts it in service.
    fn prepare_entry(
        &self,
        config: &McpServerConfig,
        credential_generation: u64,
    ) -> Result<Arc<ServerEntry>> {
        let basis = EntryBasis {
            token_store: self.token_store.as_ref(),
            client_context: &self.client_context,
            tool_call_timeout: self.tool_call_timeout,
            directories: &self.directories,
            connects: &self.connects,
        };
        build_entry(config, self.overlay(), credential_generation, &basis)
    }

    /// Put `entry`, from [`Self::prepare_entry`], in service under its name and connect it.
    fn start_entry(self: &Arc<Self>, entry: Arc<ServerEntry>) -> Result<Arc<ServerEntry>> {
        let mut servers = meka_base::sync::write(&self.servers);
        if servers.contains_key(&entry.server_name) {
            return Err(MekaError::McpConnection {
                server_name: entry.server_name.clone(),
                message: "duplicate server name".to_string(),
            });
        }
        servers.insert(entry.server_name.clone(), Arc::clone(&entry));
        meka_base::sync::lock(&self.removed).remove(&entry.server_name);
        drop(servers);
        let connect_timeout = self.request_timeout();
        self.wire_entry(&entry, connect_timeout);
        if entry.wants_connecting() {
            let manager = Arc::clone(self);
            let entry = Arc::clone(&entry);
            tokio::spawn(async move {
                // Under the lock `connect_one` asks its callers to hold, since a reconnect asked
                // over HTTP could reach the entry while it connects.
                {
                    let _guard = entry.reconnect_lock.lock().await;
                    connector::connect_one(
                        Arc::clone(&entry),
                        Arc::clone(&manager),
                        connect_timeout,
                    )
                    .await;
                }
                // As the connector's post-settle sweep does for a cold-start failure; not for an
                // entry removed meanwhile, which the retry would only keep reconnecting.
                if manager.holds(&entry)
                    && matches!(entry.state().await, ServerState::Failed { .. })
                {
                    connector::retry_until_connected(
                        entry,
                        Arc::downgrade(&manager),
                        connect_timeout,
                        connector::INITIAL_RETRY_BACKOFF,
                    )
                    .await;
                }
            });
        }
        Ok(entry)
    }

    /// Take a server out of a running manager, as `DELETE /v1/mcp/{name}` does once the entry is
    /// out of `config.toml`: its connection is closed, once the requests still on it end, every
    /// session's registry drops its tools, and the subscriptions sessions held on it end with the
    /// entry. An unknown name is refused naming the configured ones.
    pub async fn remove_server(&self, name: &str) -> Result<()> {
        self.take_out(name, CloseReason::Removed).await?;
        Ok(())
    }

    /// Take server `name` out for `reason`, answered with the entry taken out: it is left
    /// `Closed`, so a call still holding it is told why rather than handed a service that is
    /// closing.
    async fn take_out(&self, name: &str, reason: CloseReason) -> Result<Arc<ServerEntry>> {
        let entry = {
            let mut servers = meka_base::sync::write(&self.servers);
            let Some(entry) = servers.remove(name) else {
                drop(servers);
                return Err(MekaError::McpConnection {
                    server_name: name.to_string(),
                    message: self.unknown_server(name),
                });
            };
            // Under the same guard, so whoever finds the name serving nothing finds it here.
            if reason == CloseReason::Removed {
                meka_base::sync::lock(&self.removed).insert(name.to_string());
            }
            entry
        };
        // A connect or a retry in flight on the entry ends here, with the child a stdio connect was
        // spawning, rather than at its bound on an entry nothing holds.
        entry.removed.take_out(reason);
        let service = {
            let mut state = entry.state.write().await;
            let service = match std::mem::replace(&mut *state, ServerState::Closed(reason)) {
                ServerState::Connected { service } => Some(service),
                _ => None,
            };
            drop(state);
            service
        };
        if let Some(service) = service {
            match Arc::try_unwrap(service) {
                Ok(owned) => close_service(name, owned).await,
                // Closed by its drop guard as the last of them lets go, which a process that goes
                // on serving runs, or by a shutdown that comes first.
                Err(held) => {
                    tracing::debug!(
                        "MCP server '{name}' still had in-flight calls on removal; closed once \
                         they end"
                    );
                    entry.retire(ServerState::Connected { service: held }).await;
                }
            }
        }
        self.tools_snapshot.write().await.remove(name);
        // A restarted server is still in the configuration, and the sessions that subscribed on it
        // still hold what its updates name.
        if reason != CloseReason::Replaced {
            self.client_context.resource_updates.forget(name);
        }
        let gone = ServerTools {
            tools: Vec::new(),
            deferred: Vec::new(),
        };
        self.tell_observers(name, &gone).await;
        match reason {
            CloseReason::Replaced => {
                tracing::info!("took MCP server '{name}' out of the running manager to restart it");
            }
            CloseReason::Removed | CloseReason::ShuttingDown => {
                tracing::info!("removed MCP server '{name}' from the running manager");
            }
        }
        Ok(entry)
    }

    /// Put `config` in place of the server of the same name, as a removal and an add: the door
    /// for a change to what the connection is made from, a changed `url` or a flipped `disabled`,
    /// and for a credential written under the running entry. The subscriptions sessions held on
    /// the entry taken out are held on the new one, whose first connection is asked for them: the
    /// sessions asked for them, and a restart is no unsubscribe. The new entry is built ahead of
    /// the taking out, so a configuration the builder refuses leaves the running one serving.
    pub async fn replace_server(
        self: &Arc<Self>,
        config: &McpServerConfig,
        credential_generation: u64,
    ) -> Result<Arc<ServerEntry>> {
        let entry = self.prepare_entry(config, credential_generation)?;
        let previous = self.take_out(&config.name, CloseReason::Replaced).await?;
        entry.subscriptions.carry_from(&previous.subscriptions);
        self.start_entry(entry)
    }

    /// Put `config`'s policy keys in place on the running server of the same name, keeping its
    /// connection: the door for a change the connection is not made from, a permission or a tool
    /// list, which `meka_runtime::installation::mcp::same_connection` tells apart. A connected
    /// server lists its tools again under the new policy, and every session's registry takes the
    /// new set. A listing that fails restarts the server instead, so a narrowed policy is never
    /// left standing on tools built under the wider one. Answers whether the connection was kept.
    pub async fn reconfigure_server(self: &Arc<Self>, config: &McpServerConfig) -> Result<bool> {
        let Some(entry) = self.entry(&config.name) else {
            return Err(MekaError::McpConnection {
                server_name: config.name.clone(),
                message: self.unknown_server(&config.name),
            });
        };
        let (settled, _) = settle_entry(config, self.overlay());
        *meka_base::sync::write(&entry.configs) = EntryConfigs {
            settled: Arc::new(settled),
            configured: Arc::new(config.clone()),
        };
        if !matches!(entry.state().await, ServerState::Connected { .. }) {
            // Its next connect lists under the entry as it now stands.
            return Ok(true);
        }
        match self.refresh_server_tools(&entry).await {
            Ok(_) => Ok(true),
            Err(error) => {
                tracing::warn!(
                    "failed to list MCP server '{name}' under its new policy: {error}; restarting it",
                    name = config.name
                );
                self.replace_server(config, entry.credential_generation)
                    .await?;
                Ok(false)
            }
        }
    }

    /// Whether the server owning a namespaced tool name has yet to finish its first connection.
    ///
    /// For callers that report a *standing* condition rather than act on one. A tool missing from
    /// the snapshot because its server is still handshaking is not the same as one whose server
    /// failed or was never configured, and saying so out loud before the handshake finishes tells
    /// the reader something untrue that fixes itself a moment later. Anything that has to *run* the
    /// tool should keep treating both as unavailable, which is what it is.
    ///
    /// Split on the first `__`, like [`Self::unavailable_tool_reason`]: a server name cannot
    /// contain one (`sanitize::normalize_server_name`), so the first occurrence separates server
    /// from tool. A name with no `__` after the prefix is not one Meka minted and answers `false`.
    pub async fn server_is_still_connecting(&self, namespaced_tool: &str) -> bool {
        let Some((server, _tool)) = namespaced_tool
            .strip_prefix("mcp__")
            .and_then(|rest| rest.split_once("__"))
        else {
            return false;
        };
        match self.entry(server) {
            Some(entry) => matches!(entry.state().await, ServerState::Pending),
            None => false,
        }
    }

    /// The refusal for a server name that matches nothing, naming the servers that exist.
    fn unknown_server(&self, server_name: &str) -> String {
        meka_base::text::unknown_name("MCP server", server_name, self.server_names())
    }

    /// Find a registered MCP tool by the name the model uses (`mcp__server__tool`).
    ///
    /// Reads [`Self::tools_snapshot`], which `update_server_tools` keeps current, so this is a map
    /// lookup rather than a round trip. That matters because the caller is a schedule's gate,
    /// asked once per poll interval per schedule: resolving through
    /// [`Self::list_advertised_tools`] would put a `tools/list` on the wire every tick.
    ///
    /// `None` covers both "no such tool" and "its server is not connected", which are the same
    /// answer to the only question a gate asks: can this be evaluated right now.
    pub async fn tool_by_name(&self, name: &str) -> Option<Arc<McpTool>> {
        let snapshot = self.tools_snapshot.read().await;
        snapshot
            .values()
            .flat_map(|server| server.tools.iter())
            .find(|tool| tool.namespaced_name == name)
            .map(Arc::clone)
    }

    /// Whether the entry held under `server_name` has listed its tools. A restart takes the
    /// listing of the entry it takes out before the new entry is held, and a listing lands only
    /// for the entry held ([`Self::update_server_tools`]), so one under the name is the held
    /// entry's.
    pub(crate) async fn has_listed(&self, server_name: &str) -> bool {
        self.tools_snapshot.read().await.contains_key(server_name)
    }

    /// Whether `server_name` names a server that was removed and not added since.
    pub(crate) fn was_removed(&self, server_name: &str) -> bool {
        meka_base::sync::lock(&self.removed).contains(server_name)
    }

    /// Every configured server's name, in name order.
    pub fn server_names(&self) -> Vec<String> {
        self.entries().into_iter().map(|(name, _)| name).collect()
    }

    /// Returns `(server_name, instructions)` pairs for every connected server whose current
    /// handshake advertised an `InitializeResult.instructions` string. Already sanitized and
    /// truncated to [`MAX_MCP_DESCRIPTION_CHARS`]. Used by the agent loop to splice MCP server
    /// instructions into the per-turn context.
    pub fn server_instructions(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (name, entry) in self.entries() {
            if let Some(text) = entry.instructions()
                && !text.trim().is_empty()
            {
                out.push((name, text));
            }
        }
        out
    }

    /// Re-run one server's `tools/list` and publish the result.
    ///
    /// The repair a *reconnect* needs. A fresh `initialize` produces no `tools/list_changed` (the
    /// client is expected to list), so a server redeployed with a different tool set is invisible
    /// until something asks again. Errors propagate rather than publishing an empty set: a failed
    /// list means Meka does not know what the server has, which is not the same as knowing it has
    /// nothing.
    pub(crate) async fn refresh_server_tools(&self, entry: &Arc<ServerEntry>) -> Result<usize> {
        self.list_and_register(entry, self.request_timeout()).await
    }

    /// List `entry`'s tools and register what the listing found: the one door every listing goes
    /// through, a connect's, a change notice's and a reconnect's.
    ///
    /// One at a time per server, so a listing that started first cannot register after one that
    /// started later and put the older set back. An ask that a listing started after it has
    /// already answered is not listed again: a burst of change notices costs one listing more
    /// than were running, not one each. Answers how many tools the listing that served the ask
    /// registered.
    pub(crate) async fn list_and_register(
        &self,
        entry: &Arc<ServerEntry>,
        timeout: std::time::Duration,
    ) -> Result<usize> {
        use std::sync::atomic::Ordering;
        let ask = entry.listings.asked.fetch_add(1, Ordering::SeqCst) + 1;
        let _running = entry.listings.running.lock().await;
        if entry.listings.answered.load(Ordering::SeqCst) >= ask {
            return Ok(entry.listings.registered.load(Ordering::SeqCst));
        }
        // Every ask made by now is answered by this listing, which starts after all of them.
        let answers = entry.listings.asked.load(Ordering::SeqCst);
        let (adapters, policy) =
            connector::build_mcp_tools(entry, self.mcp_default_permission, timeout).await?;
        let count = adapters.len();
        self.register_server_tools(entry, adapters, policy).await;
        entry.listings.registered.store(count, Ordering::SeqCst);
        entry.listings.answered.store(answers, Ordering::SeqCst);
        Ok(count)
    }

    /// Every `Connected` server's tools as the manager last listed them, in server name order:
    /// what every session's registry holds of it, with no round trip to the server.
    pub async fn connected_server_tools(&self) -> Vec<(String, ServerTools)> {
        let listed: Vec<(String, ServerTools)> = self
            .tools_snapshot
            .read()
            .await
            .iter()
            .map(|(name, tools)| (name.clone(), tools.clone()))
            .collect();
        let mut connected = Vec::with_capacity(listed.len());
        for (name, tools) in listed {
            let Some(entry) = self.entry(&name) else {
                continue;
            };
            if matches!(entry.state().await, ServerState::Connected { .. }) {
                connected.push((name, tools));
            }
        }
        connected
    }

    /// Heal one server on demand, picking the right repair for the state it is actually in.
    ///
    /// The dispatch is the whole point, because the two repairs are not interchangeable. A
    /// `Connected` entry has its connection replaced by [`ServerEntry::reconnect_replacing`],
    /// whether or not the transport has closed. An entry that is `Failed` has no transport to
    /// reopen and never reached tool discovery in the first place, so [`connector::connect_one`],
    /// which does the whole handshake, is the right call there. Both end in a `tools/list`,
    /// because a new connection is a new session and its tool set is only knowable by asking.
    ///
    /// A `Failed` server is already being retried in the background with exponential backoff, so
    /// this is an impatience button rather than the only route back: it collapses the wait for an
    /// operator who has just fixed whatever was wrong.
    pub async fn reconnect_server(
        self: &Arc<Self>,
        server_name: &str,
        connect_timeout: std::time::Duration,
    ) -> Result<ServerState> {
        let Some(entry) = self.entry(server_name) else {
            return Err(MekaError::McpConnection {
                server_name: server_name.to_string(),
                message: self.unknown_server(server_name),
            });
        };
        match entry.state().await {
            // Refused, not honored. `run_connector` owns every `Pending` entry and connects it
            // without taking `reconnect_lock` (it iterates the list captured at `prepare` time),
            // so a second `connect_one` here races it: two child processes for a stdio server,
            // and if the second attempt loses, `record_connect_failure` overwrites a working
            // `Connected` with `Failed`. Servers past `stdio_concurrency` sit `Pending` for
            // seconds, which is when a dashboard polling `GET /v1/mcp` sees "not connected" and
            // tries to help. The one caller (the runtime's MCP door, `meka_runtime::doors`) reads
            // the state first and answers it, which HTTP sends as 200 `pending`, because over the
            // wire a refusal reads as "the server failed" when nothing was attempted; this arm is
            // the backstop, and the door's own check is what produces the 200.
            ServerState::Pending => {
                return Err(MekaError::McpConnection {
                    server_name: server_name.to_string(),
                    message: "is still connecting; wait for it to settle".to_string(),
                });
            }
            ServerState::Disabled => {
                return Err(MekaError::McpConnection {
                    server_name: server_name.to_string(),
                    message: format!("is disabled in config; run `meka mcp enable {server_name}`"),
                });
            }
            ServerState::Closed(reason) => return Err(entry.closed_refusal(reason)),
            ServerState::Connected { service } => {
                // Let go of first: held across its own replacement, the connection would count as
                // one a request still holds, and be dropped afterwards rather than closed.
                drop(service);
                // Replaced whether or not its transport has closed: an operator reaching for this
                // button is asking for a new connection, the one thing that runs a
                // `headers_helper` again, and a connection that answers is not proof the server
                // still accepts its headers.
                //
                // Bounded here rather than inside: a reconnect retries an HTTP transport up to
                // five times with its own backoff and wraps none of it in a timeout, so an
                // endpoint that blackholes connections would hold this request far past the
                // budget the caller passed in. The bound stops the reconnect as an interrupt does,
                // from inside the connect's own thread, and the reconnect is waited for: dropped at
                // the bound, it would leave a connect landing with nothing to adopt or close it.
                // The re-list a landed connect ends with carries its own bound.
                let bound = tokio_util::sync::CancellationToken::new();
                let reconnect = entry.reconnect_replacing(
                    entry.connection.load(std::sync::atomic::Ordering::SeqCst),
                    &bound,
                );
                tokio::pin!(reconnect);
                let replaced = tokio::select! {
                    replaced = &mut reconnect => replaced,
                    () = tokio::time::sleep(connect_timeout) => {
                        bound.cancel();
                        reconnect.await
                    }
                };
                match replaced {
                    Err(MekaError::Interrupted) if bound.is_cancelled() => {
                        return Err(MekaError::McpConnection {
                            server_name: server_name.to_string(),
                            message: format!(
                                "reconnect did not complete within {connect_timeout:?}"
                            ),
                        });
                    }
                    replaced => replaced?,
                }
            }
            ServerState::Failed { .. } => {
                // Under `reconnect_lock`, which is the same guard `retry_until_connected` takes
                // around this call. Without it two of these requests, or one racing the background
                // retry, drive two `connect_one`s into the same entry: two child processes for a
                // stdio server, both writing `state`, the loser's service orphaned, and
                // `update_server_tools` fanned out twice.
                let _guard = entry.reconnect_lock.lock().await;
                // Re-checked under the lock: whoever held it may have just connected this entry,
                // in which case a second connect would replace a healthy transport for nothing.
                if matches!(entry.state().await, ServerState::Failed { .. }) {
                    connector::connect_one(Arc::clone(&entry), Arc::clone(self), connect_timeout)
                        .await;
                }
            }
        }
        Ok(entry.state().await)
    }

    /// Connect to the named server and list EVERY advertised tool, including ones currently
    /// filtered out by `allowed_tools` / `disabled_tools` so users editing those lists can see what
    /// names are available. Permission is resolved through the normal 5-step chain with the winning
    /// step recorded on each entry.
    ///
    /// Differs from [`connector::build_mcp_tools`], the listing registries are built from, by (a)
    /// not filtering by allow/block lists, (b) not registering adapters, and (c) capturing the
    /// resolution source for display.
    pub async fn list_advertised_tools(&self, server_name: &str) -> Result<Vec<AdvertisedTool>> {
        let Some(entry) = self.entry(server_name) else {
            return Err(MekaError::McpConnection {
                server_name: server_name.to_string(),
                message: self.unknown_server(server_name),
            });
        };

        let server_config = &*entry.config();
        let tools = entry.list_tools_bounded(self.request_timeout()).await?;

        let mut out = Vec::with_capacity(tools.len());
        for tool in tools {
            let raw_name = tool.name.as_ref().to_string();
            let raw_description = tool
                .description
                .as_ref()
                .map(|d| d.as_ref().to_string())
                .unwrap_or_default();
            let description = truncate(
                &meka_base::text::sanitize_text(&raw_description),
                MAX_MCP_DESCRIPTION_CHARS,
            );
            let (resolved_permission, permission_source) = resolve_tool_permission_with_source(
                &raw_name,
                tool.annotations.as_ref(),
                server_config,
                self.mcp_default_permission,
            );
            let allowed = tool_is_allowed(server_config, &raw_name);
            let exposure = tool_exposure(server_config, &raw_name);
            let read_only_hint_declined =
                read_only_hint_was_declined(tool.annotations.as_ref(), permission_source);
            out.push(AdvertisedTool {
                raw_name,
                description,
                resolved_permission,
                permission_source,
                allowed,
                exposure,
                read_only_hint_declined,
            });
        }

        out.sort_by(|a, b| a.raw_name.cmp(&b.raw_name));
        Ok(out)
    }

    /// Shutdown helper for callers that hold the manager through an `Arc`. Just calls
    /// [`Self::shutdown_within`], which needs only `&self`.
    pub async fn shutdown_arc(self: Arc<Self>) {
        self.shutdown_within(SHUTDOWN_BUDGET).await;
    }

    /// [`Self::shutdown`] under a total wall-clock bound.
    ///
    /// A teardown waits on stopping connects, then on one grace for the calls in flight, then on
    /// the closes. Every caller is on its way out and some of them are being timed by something
    /// else (systemd, a container runtime, a user holding a terminal), so the whole teardown gets
    /// one budget rather than each step or server getting its own.
    /// Overrunning it is not an error: the remaining servers fall to rmcp's drop guards, which is
    /// exactly where they were before any of this ran.
    pub async fn shutdown_within(&self, budget: std::time::Duration) {
        if tokio::time::timeout(budget, self.shutdown()).await.is_err() {
            tracing::warn!(
                "MCP shutdown exceeded {budget:?}; a stdio child may outlive this process"
            );
        }
    }

    /// Close every connected server, in place.
    ///
    /// Takes `&self` deliberately. Consuming `self` would make callers `try_unwrap` an `Arc<Self>`
    /// first, which never succeeds while a session lives: its registry holds the six
    /// `mcp_resource_*` / `mcp_prompt_*` tools, each of which holds an `Arc` back to the manager.
    /// With sole ownership unreachable, `close_with_timeout` never runs and stdio children are left
    /// to rmcp's drop guard, which spawns onto a runtime already tearing down.
    ///
    /// The service is taken out from under each entry's `state` lock rather than by owning the
    /// entry, so a `ServerEntry` clone held by an in-flight call doesn't block teardown either. The
    /// entry is left `Closed` so a tool call arriving during teardown is refused, told the process
    /// is shutting down, rather than handed a service that is closing.
    ///
    /// The connects in flight are ended first, and waited for: a connect runs on a blocking thread
    /// the process would otherwise abandon at exit with the child it was spawning still alive. A
    /// connect that ends on the token drops its transport, which kills the child, and leaves the
    /// entry as it was; a connector still working through its queue finds every connect ending at
    /// once and drains.
    pub(crate) async fn shutdown(&self) {
        /// How long the calls in flight are given to finish before they are ended.
        const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_millis(2000);

        if !self.connects.stop(CONNECT_UNWIND_GRACE).await {
            tracing::warn!(
                "an MCP connect did not end within {CONNECT_UNWIND_GRACE:?}; its child may outlive \
                 this process"
            );
        }

        let mut services = Vec::new();
        for (server_name, entry) in self.entries() {
            // Only Connected entries have a service to close; Pending / Failed / Disabled / Closed
            // entries are tear-down no-ops. Taken under the write lock so a concurrent reconnect
            // can't hand this loop a service it is about to replace.
            let mut state = entry.state.write().await;
            let taken =
                std::mem::replace(&mut *state, ServerState::Closed(CloseReason::ShuttingDown));
            let ServerState::Connected { service } = taken else {
                *state = taken;
                continue;
            };
            drop(state);
            services.push((server_name, service));
        }
        services.extend(self.connects.still_held());

        // One grace for every server, so calls in flight on several finish together. A request
        // holds its connection's service for as long as it runs; one still holding it after the
        // grace is cut short through the service's token, which ends the request and lets the
        // close below reach the transport, where leaving it to the drop guard would leave a stdio
        // child to a runtime that may never run that guard.
        let held = |services: &[(String, Arc<McpRunningService>)]| {
            services
                .iter()
                .any(|(_, service)| Arc::strong_count(service) > 1)
        };
        let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE;
        while held(&services) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        for (server_name, service) in &services {
            if Arc::strong_count(service) > 1 {
                tracing::debug!(
                    "MCP server '{server_name}' still had in-flight calls after {SHUTDOWN_GRACE:?}; \
                     ending them"
                );
                service.cancellation_token().cancel();
            }
        }
        let deadline = tokio::time::Instant::now() + CLOSE_TIMEOUT;
        while held(&services) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        futures::future::join_all(services.into_iter().map(|(server_name, service)| async move {
            match Arc::try_unwrap(service) {
                Ok(owned_service) => close_service(&server_name, owned_service).await,
                // The process is leaving and something still holds the connection, so nothing
                // will see its close through: a stdio child is ended by its id, as after a close
                // that did not complete. Only while the transport is open: one that closed has
                // had its child waited on, and the id may name another process by now.
                Err(held) => {
                    let open_child = held
                        .service()
                        .child_process_id()
                        .filter(|_| !held.peer().is_transport_closed());
                    let Some(process_id) = open_child else {
                        tracing::debug!(
                            "MCP server '{server_name}' was still held after its calls were \
                             ended; it has no child to end"
                        );
                        return;
                    };
                    match end_child(process_id).await {
                        Ok(ChildEnd::Exited) => tracing::debug!(
                            "MCP server '{server_name}' was still held after its calls were \
                             ended and was terminated"
                        ),
                        Ok(ChildEnd::Killed) => tracing::debug!(
                            "MCP server '{server_name}' was still held after its calls were \
                             ended and was killed"
                        ),
                        Err(error) => tracing::warn!(
                            "failed to end MCP server '{server_name}', still held after its \
                             calls were ended: {error}"
                        ),
                    }
                }
            }
        }))
        .await;
    }
}

/// Whether a server offered `readOnlyHint: true` and resolution refused it.
///
/// A hint that *won* is reported as [`PermissionSource::ReadOnlyHint`], so anything else means the
/// hint was present and something below it decided. Only the `true` direction can be declined:
/// `readOnlyHint: false` only ever raises the requirement, so it is always honored and always wins
/// when present.
fn read_only_hint_was_declined(
    tool_annotations: Option<&rmcp::model::ToolAnnotations>,
    source: PermissionSource,
) -> bool {
    tool_annotations
        .and_then(|annotations| annotations.read_only_hint)
        .unwrap_or(false)
        && !matches!(source, PermissionSource::ReadOnlyHint)
}

/// Shared context threaded into every [`handler::MekaClientHandler`] so notification callbacks and
/// server-to-client requests (`elicitation/create`, `tools/list_changed`) can reach the rest of the
/// agent. The manager slot is optional because the handler is constructed before the manager
/// exists; it is filled in post-construction via [`McpClientContext::set_manager`].
#[derive(Default)]
pub struct McpClientContext {
    /// Weak reference to the MCP manager so the notification callback can rediscover tools without
    /// creating an Arc cycle through the handler. Tool list updates flow through the manager's
    /// observers; no per-context registry slot is needed.
    manager: OnceLock<Weak<McpClientManager>>,
    /// The in-flight calls whose progress notifications are routed back to the session that made
    /// them.
    pub(crate) progress: progress::ProgressRegistry,
    /// What servers have reported changed, for `mcp_resource_updates_list`.
    pub resource_updates: resource_updates::ResourceUpdates,
    /// Who completes an interactive login, when anyone can. See [`meka_base::oauth::LoginPrompt`].
    login_prompt: OnceLock<Arc<dyn meka_base::oauth::LoginPrompt>>,
}

impl McpClientContext {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Install the one prompt that can complete an interactive login. Only `meka mcp login` has
    /// one; a second install is a programming error and is ignored with a warning.
    pub fn set_login_prompt(&self, prompt: Arc<dyn meka_base::oauth::LoginPrompt>) {
        if self.login_prompt.set(prompt).is_err() {
            tracing::warn!("MCP client context: login prompt already set");
        }
    }

    pub(crate) fn login_prompt(&self) -> Option<Arc<dyn meka_base::oauth::LoginPrompt>> {
        self.login_prompt.get().cloned()
    }

    pub fn set_manager(&self, manager: Weak<McpClientManager>) {
        if self.manager.set(manager).is_err() {
            tracing::warn!("MCP client context: manager already set");
        }
    }

    pub(crate) fn manager(&self) -> Option<Weak<McpClientManager>> {
        self.manager.get().cloned()
    }
}

/// Truncate a string to `max_chars` Unicode scalar values, appending an ellipsis marker if
/// truncation occurred. Operates on `char` boundaries so the result is always valid UTF-8.
pub fn truncate(text: &str, max_chars: usize) -> String {
    let mut byte_end = text.len();
    for (count, (index, _)) in text.char_indices().enumerate() {
        if count == max_chars {
            byte_end = index;
            break;
        }
    }
    if byte_end < text.len() {
        let mut truncated = String::with_capacity(byte_end + 3);
        truncated.push_str(&text[..byte_end]);
        truncated.push_str("...");
        truncated
    } else {
        text.to_string()
    }
}

/// Bound one MCP round-trip in time and against the turn's cancellation.
///
/// Every helper below is a request to a process Meka does not control, over a transport that can
/// accept and then go quiet. Without this a server that never answers parks the tool call, and with
/// it the turn, for the life of the process, and pressing stop does not reach it either, because
/// the token the tool was handed goes unused.
///
/// `biased` so a token already fired wins over a response arriving in the same instant: once the
/// user has stopped the turn, the answer is not wanted whichever got there first.
pub(crate) async fn bounded<T>(
    entry: &Arc<ServerEntry>,
    what: &str,
    cancellation: &CancellationToken,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(MekaError::Interrupted),
        outcome = tokio::time::timeout(entry.request_timeout(), work) => match outcome {
            Ok(result) => result,
            Err(_elapsed) => Err(MekaError::McpConnection {
                server_name: entry.server_name.clone(),
                message: format!("{} timed out after {:?}", what, entry.request_timeout()),
            }),
        },
    }
}

/// List all resources advertised by a server. Returned verbatim from the current peer; no caching
/// is done here.
pub async fn list_resources(
    entry: &Arc<ServerEntry>,
    cancellation: &CancellationToken,
) -> Result<Vec<Resource>> {
    bounded(entry, "resources/list", cancellation, async {
        entry
            .on_a_connection(cancellation, |connection| async move {
                let peer = &connection.peer;
                list_paged(MAX_MCP_LISTED_PER_SERVER, |params| async move {
                    let page = peer.list_resources(Some(params)).await?;
                    Ok((page.resources, page.next_cursor))
                })
                .await
            })
            .await?
            .map(|listed| {
                cap_listing(
                    listed,
                    MAX_MCP_LISTED_PER_SERVER,
                    "resources",
                    &entry.server_name,
                )
            })
            .map_err(|error| MekaError::McpConnection {
                server_name: entry.server_name.clone(),
                message: format!("failed to list resources: {error}"),
            })
    })
    .await
}

pub async fn read_resource(
    entry: &Arc<ServerEntry>,
    uri: String,
    cancellation: &CancellationToken,
) -> Result<ReadResourceResult> {
    /// One attempt on the connection as it stands, through the rounds a modern server may ask
    /// for. No caller: a read has no call in flight to route an elicitation to, on either era.
    async fn rounds(
        entry: &Arc<ServerEntry>,
        peer: Peer<RoleClient>,
        mut params: ReadResourceRequestParams,
    ) -> std::result::Result<ReadResourceResult, ServiceError> {
        // No caller, so no elicitation to bound; the call's own bound is passed for shape.
        let mut rounds = handler::Rounds::new(
            &entry.server_name,
            None,
            tokio::time::Instant::now() + entry.tool_call_timeout,
        );
        loop {
            (params.input_responses, params.request_state) = rounds.carry();
            match peer.read_resource_once(params.clone()).await? {
                ReadResourceResponse::Complete(result) => return Ok(result),
                ReadResourceResponse::InputRequired(result) => rounds.absorb(result).await?,
                _ => return Err(ServiceError::UnexpectedResponse),
            }
        }
    }

    bounded(entry, "resources/read", cancellation, async {
        let params = ReadResourceRequestParams::new(uri.clone());
        let failed = |error: ServiceError| MekaError::McpConnection {
            server_name: entry.server_name.clone(),
            message: format!("failed to read resource '{uri}': {error}"),
        };
        entry
            .on_a_connection(cancellation, |connection| {
                rounds(entry, connection.peer, params.clone())
            })
            .await?
            .map_err(failed)
    })
    .await
}

pub async fn list_prompts(
    entry: &Arc<ServerEntry>,
    cancellation: &CancellationToken,
) -> Result<Vec<Prompt>> {
    bounded(entry, "prompts/list", cancellation, async {
        entry
            .on_a_connection(cancellation, |connection| async move {
                let peer = &connection.peer;
                list_paged(MAX_MCP_LISTED_PER_SERVER, |params| async move {
                    let page = peer.list_prompts(Some(params)).await?;
                    Ok((page.prompts, page.next_cursor))
                })
                .await
            })
            .await?
            .map(|listed| {
                cap_listing(
                    listed,
                    MAX_MCP_LISTED_PER_SERVER,
                    "prompts",
                    &entry.server_name,
                )
            })
            .map_err(|error| MekaError::McpConnection {
                server_name: entry.server_name.clone(),
                message: format!("failed to list prompts: {error}"),
            })
    })
    .await
}

pub async fn get_prompt(
    entry: &Arc<ServerEntry>,
    name: String,
    arguments: Option<serde_json::Map<String, serde_json::Value>>,
    cancellation: &CancellationToken,
) -> Result<GetPromptResult> {
    /// One attempt on the connection as it stands, through the rounds a modern server may ask
    /// for; no caller, as for [`read_resource`].
    async fn rounds(
        entry: &Arc<ServerEntry>,
        peer: Peer<RoleClient>,
        mut params: GetPromptRequestParams,
    ) -> std::result::Result<GetPromptResult, ServiceError> {
        // No caller, so no elicitation to bound; the call's own bound is passed for shape.
        let mut rounds = handler::Rounds::new(
            &entry.server_name,
            None,
            tokio::time::Instant::now() + entry.tool_call_timeout,
        );
        loop {
            (params.input_responses, params.request_state) = rounds.carry();
            match peer.get_prompt_once(params.clone()).await? {
                GetPromptResponse::Complete(result) => return Ok(result),
                GetPromptResponse::InputRequired(result) => rounds.absorb(result).await?,
                _ => return Err(ServiceError::UnexpectedResponse),
            }
        }
    }

    bounded(entry, "prompts/get", cancellation, async {
        let mut params = GetPromptRequestParams::new(name.clone());
        params.arguments = arguments;
        let failed = |error: ServiceError| MekaError::McpConnection {
            server_name: entry.server_name.clone(),
            message: format!("failed to render prompt '{name}': {error}"),
        };
        entry
            .on_a_connection(cancellation, |connection| {
                rounds(entry, connection.peer, params.clone())
            })
            .await?
            .map_err(failed)
    })
    .await
}

/// Helpers the MCP client's tests share with the tool adapter's.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    /// A bare server entry in `Pending` state for pure-state tests: no network, no process spawn.
    pub fn pending_entry(name: &str, transport: McpTransport) -> Arc<ServerEntry> {
        let mut config = McpServerConfig::for_test(name);
        config.transport = transport;
        pending_entry_for(config)
    }

    pub(crate) fn pending_entry_for(config: McpServerConfig) -> Arc<ServerEntry> {
        Arc::new(ServerEntry {
            server_name: config.name.clone(),
            configs: EntryConfigs::lock_for_test(config),
            credential_generation: 0,
            token_store: None,
            client_context: McpClientContext::new(),
            state: RwLock::new(ServerState::Pending),
            reconnect_lock: Mutex::new(()),
            renewal_tried_at: std::sync::Mutex::new(None),
            removed: Removal::default(),
            tool_call_timeout: meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
            directories: meka_base::paths::Directories::new(None, None),
            refused: None,
            instructions: std::sync::RwLock::new(None),
            request_timeout: OnceLock::new(),
            background_retry: OnceLock::new(),
            dropped_tools: std::sync::atomic::AtomicUsize::new(0),
            listings: ToolListings::default(),
            connection: std::sync::atomic::AtomicU64::new(0),
            subscriptions: subscriptions::Subscriptions::default(),
            legacy_era: std::sync::atomic::AtomicBool::new(false),
            connects: Connects::new(),
        })
    }

    /// [`connector::connect_one`], the connector's door, for a test above that connects an entry
    /// the way every host does.
    pub async fn connect_one(
        entry: Arc<ServerEntry>,
        manager: Arc<McpClientManager>,
        connect_timeout: std::time::Duration,
    ) {
        connector::connect_one(entry, manager, connect_timeout).await;
    }

    /// [`connector::retry_until_connected`], for a test above that waits out a failed connect.
    pub async fn retry_until_connected(
        entry: Arc<ServerEntry>,
        manager: std::sync::Weak<McpClientManager>,
        connect_timeout: std::time::Duration,
        initial_backoff: std::time::Duration,
    ) {
        connector::retry_until_connected(entry, manager, connect_timeout, initial_backoff).await;
    }

    impl ServerEntry {
        /// [`Self::config`], for a test above.
        pub fn config_for_test(&self) -> Arc<McpServerConfig> {
            self.config()
        }

        /// [`Self::instructions`], for a test above.
        pub fn instructions_for_test(&self) -> Option<String> {
            self.instructions()
        }

        /// [`Self::record_instructions`], for a test above whose handshake it stands in for.
        pub fn record_instructions_for_test(&self, raw: Option<String>) {
            self.record_instructions(raw);
        }

        /// [`Self::needs_reconnect`], for a test above.
        pub async fn needs_reconnect_for_test(&self) -> bool {
            self.needs_reconnect().await
        }

        /// [`Self::reconnect`], for a test above.
        pub async fn reconnect_for_test(
            self: &Arc<Self>,
            cancellation: &CancellationToken,
        ) -> Result<()> {
            self.reconnect(cancellation).await
        }

        /// Run this entry under `config` from now on, in place of [`Self::config`], for a test
        /// above.
        pub fn set_config_for_test(&self, config: McpServerConfig) {
            meka_base::sync::write(&self.configs).settled = Arc::new(config);
        }

        /// The URIs this entry is subscribed to, for a test above.
        pub fn subscribed_uris_for_test(&self) -> Vec<String> {
            self.subscriptions.uris()
        }

        /// Hold `uri` for `session` without asking the server, for a test above whose entry
        /// never connects.
        pub fn hold_for_test(&self, session: uuid::Uuid, uri: &str) {
            self.subscriptions.hold(uri, session);
        }
    }

    impl McpClientManager {
        /// [`Self::update_server_tools`], for a test above that publishes a listing by hand.
        pub async fn update_server_tools_for_test(
            &self,
            entry: &Arc<ServerEntry>,
            tools: ServerTools,
        ) {
            self.update_server_tools(entry, tools).await;
        }

        /// The listings this manager holds, for a test above.
        pub fn tools_snapshot_for_test(
            &self,
        ) -> &tokio::sync::RwLock<std::collections::BTreeMap<String, ServerTools>> {
            &self.tools_snapshot
        }
    }

    impl McpTool {
        /// A tool of `entry`'s with no annotations, metadata or title, for a test above.
        pub fn for_test(
            namespaced_name: String,
            remote_tool_name: String,
            description: String,
            parameters: serde_json::Value,
            permission: Permission,
            entry: Arc<ServerEntry>,
        ) -> Self {
            Self {
                namespaced_name,
                remote_tool_name,
                description,
                parameters,
                permission,
                entry,
                annotations: None,
                meta: None,
                title: None,
            }
        }
    }

    /// One stdio entry driving the stub under `tests/fixtures`, prepared but not connected, with
    /// the state the stub is to serve and a log of what it is sent.
    #[cfg(unix)]
    pub struct StubServer {
        pub(crate) state: std::path::PathBuf,
        log: std::path::PathBuf,
        #[cfg(test)]
        pub(crate) context: Arc<McpClientContext>,
        pub manager: Arc<McpClientManager>,
        pub entry: Arc<ServerEntry>,
        _temp: tempfile::TempDir,
    }

    #[cfg(unix)]
    #[allow(
        clippy::expect_used,
        clippy::indexing_slicing,
        reason = "a test fixture panics on failure by design"
    )]
    impl StubServer {
        /// Prepare the stub to serve `state`, under the default call deadline.
        pub async fn prepare(state: serde_json::Value) -> Self {
            Self::prepare_timed(state, meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT).await
        }

        /// [`Self::prepare`] with the call deadline `tool_call_timeout`.
        pub(crate) async fn prepare_timed(
            state: serde_json::Value,
            tool_call_timeout: std::time::Duration,
        ) -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let path = temp.path().join("stub.json");
            let log = temp.path().join("requests.jsonl");
            let mut config = McpServerConfig::for_test("stub");
            config.transport = McpTransport::Stdio;
            config.url = None;
            config.command = Some("python3".to_string());
            config.args = Some(vec![
                format!(
                    "{}/tests/fixtures/mcp_stub_server.py",
                    env!("CARGO_MANIFEST_DIR")
                ),
                path.display().to_string(),
            ]);
            let context = McpClientContext::new();
            let manager = McpClientManager::prepare(
                &[config],
                None,
                None,
                Arc::clone(&context),
                tool_call_timeout,
            )
            .await
            .expect("prepare");
            context.set_manager(Arc::downgrade(&manager));
            let entry = manager.entry("stub").expect("the configured entry");
            let stub = Self {
                state: path,
                log,
                #[cfg(test)]
                context,
                manager,
                entry,
                _temp: temp,
            };
            stub.write_state(state);
            stub
        }

        /// Connect through the connector's door, as every host does.
        pub async fn connect(&self) {
            connector::connect_one(
                Arc::clone(&self.entry),
                Arc::clone(&self.manager),
                std::time::Duration::from_secs(20),
            )
            .await;
        }

        /// Give the stub new state. Written whole and renamed into place, so the stub's watcher
        /// never reads half a file.
        pub fn write_state(&self, mut state: serde_json::Value) {
            state["log"] = serde_json::Value::String(self.log.display().to_string());
            let staged = self.state.with_extension("tmp");
            std::fs::write(&staged, state.to_string()).expect("write the stub's state");
            std::fs::rename(&staged, &self.state).expect("move the stub's state into place");
        }

        /// The methods the stub has been sent so far, in order.
        pub fn logged_methods(&self) -> Vec<String> {
            let Ok(log) = std::fs::read_to_string(&self.log) else {
                return Vec::new();
            };
            log.lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter_map(|request| request["method"].as_str().map(str::to_string))
                .collect()
        }

        /// The parameters of each request of `method` the stub has been sent so far, in order.
        pub fn sent_params(&self, method: &str) -> Vec<serde_json::Value> {
            let Ok(log) = std::fs::read_to_string(&self.log) else {
                return Vec::new();
            };
            log.lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|request| request["method"] == method)
                .map(|request| request["params"].clone())
                .collect()
        }

        /// How many requests of `method` the stub has been sent so far.
        pub fn sent(&self, method: &str) -> usize {
            self.logged_methods()
                .iter()
                .filter(|sent| *sent == method)
                .count()
        }

        /// The protocol version the connection speaks, empty while there is none.
        pub async fn version(&self) -> String {
            self.entry
                .protocol_version()
                .await
                .map(|version| version.to_string())
                .unwrap_or_default()
        }

        /// The stub's tool `name`, as the manager holds it once the stub has listed it.
        #[cfg(test)]
        pub(crate) async fn tool(&self, name: &str) -> Arc<McpTool> {
            self.manager
                .tool_by_name(&format!("mcp__stub__{name}"))
                .await
                .expect("the stub's tool is registered")
        }

        /// Run the stub under a shell from its next connect on, as [`behind_a_shell`] says.
        pub fn behind_a_shell(&self, on_term: OnTerm) -> StopsTheShells {
            let mut config = (*self.entry.config()).clone();
            let (args, shells) =
                behind_a_shell(config.args.take().unwrap_or_default(), &self.state, on_term);
            config.command = Some("sh".to_string());
            config.args = Some(args);
            self.entry.set_config_for_test(config);
            shells
        }
    }

    /// The processes whose command line names `marker`, a stub's state file: the stub, and the
    /// shell around it when there is one.
    #[cfg(unix)]
    pub fn processes_naming(marker: &str) -> Vec<i32> {
        std::process::Command::new("pgrep")
            .args(["-f", marker])
            .output()
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter_map(|line| line.trim().parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// What the shell [`behind_a_shell`] runs does on `SIGTERM`.
    #[cfg(unix)]
    #[derive(Clone, Copy)]
    pub enum OnTerm {
        /// Ignores it, as a server can, so only a kill ends the shell.
        Ignores,
        /// Leaves a marker beside its pid file and exits, as a server that cleans up on it does.
        Exits,
    }

    /// The arguments to `sh` that run the stub, `stub_args` being the fixture's path and `state`,
    /// its state file, under a shell that outlives its stdin closing and a hangup, as a server
    /// can, and answers `SIGTERM` as `on_term` says: the stub exits when its stdin closes and the
    /// shell lives on. Each shell writes its pid to a file beside `state`, which the guard
    /// returned kills by.
    #[cfg(unix)]
    pub fn behind_a_shell(
        stub_args: Vec<String>,
        state: &std::path::Path,
        on_term: OnTerm,
    ) -> (Vec<String>, StopsTheShells) {
        let pids = state.with_file_name("pids");
        let term = match on_term {
            OnTerm::Ignores => "''",
            OnTerm::Exits => "'echo term > \"$3.term\"; exit 0'",
        };
        let mut args = vec![
            "-c".to_string(),
            format!(
                "echo $$ >> \"$3\"; trap '' HUP; trap {term} TERM; python3 \"$1\" \"$2\"; i=0; \
                 while [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done"
            ),
            "stub".to_string(),
        ];
        args.extend(stub_args);
        args.push(pids.display().to_string());
        let shells = StopsTheShells {
            pids,
            marker: state.display().to_string(),
        };
        (args, shells)
    }

    /// Kills what [`behind_a_shell`] started, whatever the test's assertions found: each shell by
    /// the pid it wrote, then the stubs, and only a process whose command line still names the
    /// test's state file, so a pid the system has handed on since is left alone.
    #[cfg(unix)]
    pub struct StopsTheShells {
        pids: std::path::PathBuf,
        marker: String,
    }

    #[cfg(unix)]
    impl StopsTheShells {
        /// The pids the shells wrote, in the order they started.
        pub fn shells(&self) -> Vec<i32> {
            std::fs::read_to_string(&self.pids)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.trim().parse().ok())
                .collect()
        }

        /// Whether any process the test started is still running: a shell or a stub.
        pub fn any_running(&self) -> bool {
            !processes_naming(&self.marker).is_empty()
        }

        /// Whether the process `pid` the test started is still running.
        pub fn is_running(&self, pid: i32) -> bool {
            processes_naming(&self.marker).contains(&pid)
        }

        /// Whether a shell that exits on `SIGTERM` was sent it: the marker it leaves.
        pub fn was_terminated(&self) -> bool {
            self.pids.with_extension("term").exists()
        }
    }

    #[cfg(unix)]
    impl Drop for StopsTheShells {
        fn drop(&mut self) {
            let running = processes_naming(&self.marker);
            let shells: Vec<i32> = self
                .shells()
                .into_iter()
                .filter(|pid| running.contains(pid))
                .collect();
            let stubs = running.iter().filter(|pid| !shells.contains(pid));
            for pid in shells.iter().chain(stubs) {
                let Ok(process_id) = u32::try_from(*pid) else {
                    continue;
                };
                if let Err(error) = meka_base::process::kill_process_now(process_id) {
                    tracing::debug!("failed to kill test process {process_id}: {error}");
                }
            }
        }
    }

    /// Wait for `condition` to hold, up to `wait`.
    #[cfg(unix)]
    pub async fn eventually(
        wait: std::time::Duration,
        mut condition: impl AsyncFnMut() -> bool,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + wait;
        while tokio::time::Instant::now() < deadline {
            if condition().await {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        condition().await
    }
}

#[cfg(test)]
mod tests;
