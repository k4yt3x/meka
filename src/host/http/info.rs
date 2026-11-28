//! The server's discovery: `/v1/info`, the skill palette, the MCP client's servers
//! and their tools, and the routes a request reaches without a token: the health probes and the
//! OpenAPI document.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use meka_base::error::MekaError;
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    host::http::{
        auth::Principal, errors::ProblemDetail, installation::refusal, openapi, scope,
        state::ServeState,
    },
    view::{McpToolView, McpToolsResponse, SkillView},
};

/// The routes served without a token: the health probes, and the OpenAPI document when `docs`
/// asks for it, which describes the deployment rather than reports on it.
pub(crate) fn public(docs: bool) -> Router<ServeState> {
    let probes = Router::new()
        .route("/v1/health/live", get(live))
        .route("/v1/health/ready", get(ready));
    match docs {
        true => probes.merge(openapi::router()),
        false => probes,
    }
}

/// `GET /v1/info`: server identity and the permission surface. Authenticated; admits any token
/// holding at least one read scope (see [`crate::host::http::scope::ANY_READ_SCOPES`]). Tokens with
/// only write scopes get 403. The broad-read fallback is intentional: a token configured for
/// `sessions:r` to surface session listings can also see the server's own identity without
/// operators having to grant it anything else.
///
/// For which profiles exist and which one a session gets by default, see `GET /v1/profiles`.
#[utoipa::path(
    get,
    path = "/v1/info",
    tag = "discovery",
    responses(
        (status = 200, description = "Server identity and capability flags", body = InfoResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(
        ("bearerAuth" = ["sessions:r"]),
        ("bearerAuth" = ["mcp:r"]),
        ("bearerAuth" = ["skills:r"]),
        ("bearerAuth" = ["memory:r"]),
        ("bearerAuth" = ["schedule:r"]),
        ("bearerAuth" = ["config:r"])
    )
)]
pub(crate) async fn info(
    State(state): State<ServeState>,
    scoped: scope::Scoped<scope::AnyRead>,
) -> Json<InfoResponse> {
    let levels = state.runtime.installation().levels();
    Json(InfoResponse::new(
        &scoped.principal,
        levels.default,
        &levels.enabled,
    ))
}

/// `GET /v1/skills`: installed skill palette. Mirrors what the screen's `/skill` command and
/// the ACP `available_commands_update` notification surface.
#[utoipa::path(
    get,
    path = "/v1/skills",
    tag = "discovery",
    responses(
        (status = 200, description = "Installed skill palette", body = [SkillView]),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(
        ("bearerAuth" = ["sessions:r"]),
        ("bearerAuth" = ["mcp:r"]),
        ("bearerAuth" = ["skills:r"]),
        ("bearerAuth" = ["memory:r"]),
        ("bearerAuth" = ["schedule:r"]),
        ("bearerAuth" = ["config:r"])
    )
)]
pub(crate) async fn skills(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::AnyRead>,
) -> Json<Vec<SkillView>> {
    let skills = state.runtime.skills();
    // The door reaches the store whatever `[skills].enabled` says; the palette offers what the
    // sessions' agents are offered, which is nothing while it is off.
    if !skills.is_enabled() {
        return Json(Vec::new());
    }
    Json(
        skills
            .list()
            .await
            .skills
            .iter()
            .map(SkillView::from)
            .collect(),
    )
}

/// `GET /v1/mcp`: configured MCP servers and their current connection state, and the names a
/// credential is stored under that no entry claims.
#[utoipa::path(
    get,
    path = "/v1/mcp",
    tag = "discovery",
    responses(
        (status = 200, description = "Per-server connection state", body = McpServersResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(
        ("bearerAuth" = ["sessions:r"]),
        ("bearerAuth" = ["mcp:r"]),
        ("bearerAuth" = ["skills:r"]),
        ("bearerAuth" = ["memory:r"]),
        ("bearerAuth" = ["schedule:r"]),
        ("bearerAuth" = ["config:r"])
    )
)]
pub(crate) async fn mcp(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::AnyRead>,
) -> Result<Json<McpServersResponse>, ProblemDetail> {
    let servers = state
        .runtime
        .mcp()
        .servers()
        .await
        .into_iter()
        .map(|server| McpServerStateView {
            name: server.name,
            state: match server.state {
                Some(connection) => connection.label().to_string(),
                None => "unknown".to_string(),
            },
            protocol_version: server.protocol_version,
        })
        .collect();
    let orphaned_credentials = state
        .runtime
        .installation()
        .mcp_servers()
        .await
        .map_err(|error| {
            ProblemDetail::internal_sanitized("failed to read the credentials", error)
        })?
        .orphaned_credentials;
    Ok(Json(McpServersResponse {
        servers,
        orphaned_credentials,
    }))
}

/// An MCP door's refusal on the wire, naming the server it was about.
fn server_problem(state: &ServeState, name: &str, error: MekaError) -> ProblemDetail {
    refusal(state, "failed to reach the MCP server")(error).with("server", name.to_string())
}

/// `GET /v1/mcp/{name}/tools`: what one MCP server advertises, with resolved permissions.
///
/// Queries the server live rather than reporting the registered set, matching `meka mcp tools`:
/// the point is to see everything it offers, including tools config is currently filtering out.
#[utoipa::path(
    get,
    path = "/v1/mcp/{name}/tools",
    tag = "discovery",
    params(("name" = String, Path, description = "MCP server name")),
    responses(
        (status = 200, description = "Advertised tools", body = McpToolsResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such server", body = ProblemDetail),
        (status = 502, description = "Server unreachable or list_tools failed", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["mcp:r"]))
)]
pub(crate) async fn mcp_tools(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::McpRead>,
    Path(name): Path<String>,
) -> Result<Json<McpToolsResponse>, ProblemDetail> {
    let tools = state
        .runtime
        .mcp()
        .tools(&name)
        .await
        .map_err(|error| server_problem(&state, &name, error))?;
    Ok(Json(McpToolsResponse {
        server: name,
        tools: tools.iter().map(McpToolView::from).collect(),
    }))
}

/// `POST /v1/mcp/{name}/reconnect`: heal one server now.
///
/// An impatience button rather than the only route back: a server that failed its initial connect
/// is already being retried in the background with exponential backoff. This collapses the wait for
/// an operator who has just fixed whatever was wrong.
#[utoipa::path(
    post,
    path = "/v1/mcp/{name}/reconnect",
    tag = "discovery",
    params(("name" = String, Path, description = "MCP server name")),
    responses(
        (status = 200, description = "Read `state` for where the server now stands", body = McpReconnectResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such server", body = ProblemDetail),
        (status = 422, description = "Server is disabled in config", body = ProblemDetail),
        (status = 502, description = "Re-establishing a connected server's transport did not finish in time", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["mcp:w"]))
)]
pub(crate) async fn mcp_reconnect(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::McpWrite>,
    Path(name): Path<String>,
) -> Result<Json<McpReconnectResponse>, ProblemDetail> {
    let resolved = state
        .runtime
        .mcp()
        .reconnect(&name)
        .await
        .map_err(|error| server_problem(&state, &name, error))?;
    let resolved = resolved.label();
    tracing::info!("reconnected MCP server '{name}' via HTTP: {resolved}");
    Ok(Json(McpReconnectResponse {
        server: name,
        state: resolved.to_string(),
    }))
}

/// Readiness probe. Returns 200 iff the server is in a state where new turn requests can
/// reasonably be expected to succeed (session DB queryable, a profile configured, no *required* MCP
/// server stuck in `Failed`). Returns 503 with a body that names which subsystem is the blocker.
#[utoipa::path(
    get,
    path = "/v1/health/ready",
    tag = "health",
    responses(
        (status = 200, description = "All dependencies healthy", body = ReadyResponse),
        (status = 503, description = "One or more subsystems unavailable", body = ReadyResponse),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    )
)]
async fn ready(State(state): State<ServeState>) -> impl IntoResponse {
    // The nil id names no session, so a store that answers says so.
    let mut session_db = match state.runtime.catalog().show(Uuid::nil()).await {
        Ok(_) | Err(MekaError::SessionNotFound(_)) => true,
        Err(error) => {
            tracing::warn!("the readiness probe failed to read the store: {error}");
            false
        }
    };
    let installation = state.runtime.installation();
    let profile_configured = !installation.profiles().profiles.is_empty();
    let mcp_healthy = match installation.mcp_servers().await {
        Ok(listed) => {
            let connections = state.runtime.mcp().servers().await;
            !any_server_blocks_turns(&listed.servers, &connections)
        }
        // The listing reads the store's credentials: a store that fails either of the probe's
        // reads is down, and nothing is known against the servers.
        Err(error) => {
            tracing::warn!("the readiness probe failed to read the store's MCP servers: {error}");
            session_db = false;
            true
        }
    };
    let (status, body): (StatusCode, _) = readiness(session_db, profile_configured, mcp_healthy);
    (status, body)
}

/// Whether a server of `servers` has, among `connections`, a state that blocks turns: one that
/// gates turns and failed.
fn any_server_blocks_turns(
    servers: &[crate::view::McpServerView],
    connections: &[crate::runtime::doors::McpServer],
) -> bool {
    servers.iter().any(|server| {
        connections.iter().any(|connection| {
            connection.name == server.name
                && connection
                    .state
                    .as_ref()
                    .is_some_and(|connection| blocks_turns(server.required, connection))
        })
    })
}

#[derive(Serialize, ToSchema)]
pub(crate) struct LiveResponse {
    pub(crate) status: String,
}

/// Liveness probe. Always returns 200 if the process is up and the listener is accepting; the
/// response handler running at all is sufficient proof. Used by Kubernetes / systemd to distinguish
/// "process crashed" from "process degraded".
#[utoipa::path(
    get,
    path = "/v1/health/live",
    tag = "health",
    responses(
        (status = 200, description = "Process is up and accepting connections", body = LiveResponse),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    )
)]
pub(crate) async fn live() -> Json<LiveResponse> {
    Json(LiveResponse {
        status: "ok".to_string(),
    })
}

#[derive(Serialize, ToSchema)]
pub(crate) struct ReadyResponse {
    pub(crate) status: String,
    /// Per-subsystem readiness flags. `false` here means the subsystem is in a state that
    /// would fail a real request; a `503` is returned in that case.
    pub(crate) session_db: bool,
    pub(crate) profile_configured: bool,
    /// `true` unless some MCP server marked `required` is stuck in `Failed`. Optional servers
    /// don't count: they can't stop a turn, so they can't make the instance unready either.
    /// Per-server detail (names, connection states) is available via `GET /v1/mcp`
    /// (requires auth). It is deliberately omitted here because `/v1/health/ready` is
    /// unauthenticated and server names leak infrastructure topology.
    pub(crate) mcp_servers_healthy: bool,
}

/// Whether a server in `state` makes the instance unready: one `required` that failed.
pub(crate) fn blocks_turns(required: bool, state: &crate::runtime::doors::ServerState) -> bool {
    required && matches!(state, crate::runtime::doors::ServerState::Failed { .. })
}

/// The readiness probe's answer, from whether the session database answered, whether a profile
/// is configured, and whether every required MCP server is healthy.
pub(crate) fn readiness(
    session_db: bool,
    profile_configured: bool,
    mcp_healthy: bool,
) -> (StatusCode, Json<ReadyResponse>) {
    let healthy = session_db && profile_configured && mcp_healthy;
    let body = ReadyResponse {
        status: if healthy {
            "ok".to_string()
        } else {
            "degraded".to_string()
        },
        session_db,
        profile_configured,
        mcp_servers_healthy: mcp_healthy,
    };
    let status = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(body))
}

/// What this server is, for a client deciding how to talk to it.
///
/// Deliberately carries no backend, profile or model. A server-wide field for either invites a
/// client to post it back to `POST /v1/sessions`, whose `profile` names a profile (`work`) and
/// never a backend (`anthropic-messages`): one field, two meanings, one API, and a 422 for the
/// client that mixed them. `GET /v1/profiles` answers both questions and names them apart, `name`
/// for the profile and `backend` for the backend, and marks the default with `active`.
#[derive(Serialize, ToSchema)]
pub(crate) struct InfoResponse {
    pub(crate) version: String,
    pub(crate) default_permission: String,
    pub(crate) enabled_permissions: Vec<String>,
    /// The scopes the calling token holds, sorted. A client otherwise learns what it may do by
    /// collecting 403s.
    pub(crate) scopes: Vec<String>,
    /// The directory a session works in when `POST /v1/sessions` names none: the server process's
    /// own. Stated to a token that holds a `sessions` scope, as a session's own directory is;
    /// omitted for any other token, and when the server cannot determine it or its name is not
    /// UTF-8.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) default_working_directory: Option<String>,
}

/// The default directory as the answer states it: left out, and said in the log, when the server
/// cannot determine it and when its name is not UTF-8, which JSON cannot carry. Left a path, it
/// would fail the whole answer for a server started in such a directory.
fn stated_directory(directory: std::io::Result<std::path::PathBuf>) -> Option<String> {
    match directory.map(|directory| directory.into_os_string().into_string()) {
        Ok(Ok(directory)) => Some(directory),
        Ok(Err(directory)) => {
            let directory = directory.to_string_lossy();
            tracing::warn!(
                "the server's working directory is not UTF-8 and is left out of `/v1/info`: \
                 {directory}"
            );
            None
        }
        Err(error) => {
            tracing::warn!("failed to determine the server's working directory: {error}");
            None
        }
    }
}

/// Whether `principal` is shown where sessions work: either `sessions` scope shows a session's own
/// directory, on its record or on the answer to creating it.
fn sees_session_directories(principal: &Principal) -> bool {
    principal.has_scope("sessions:r") || principal.has_scope("sessions:w")
}

/// `when` as the wire carries a time.
pub(crate) fn rfc3339(when: chrono::DateTime<chrono::Utc>) -> String {
    when.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

impl InfoResponse {
    /// What `principal` is told of a server whose sessions start at `default` and may take the
    /// levels `enabled`.
    pub(crate) fn new(
        principal: &Principal,
        default: meka_base::permission::Permission,
        enabled: &meka_base::permission::EnabledPermissions,
    ) -> Self {
        let mut scopes: Vec<String> = principal.scopes.to_vec();
        scopes.sort_unstable();
        let default_working_directory = sees_session_directories(principal)
            .then(super::sessions::default_working_directory)
            .and_then(stated_directory);
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            default_permission: default.to_string(),
            enabled_permissions: enabled.iter().map(|p| p.to_string()).collect(),
            scopes,
            default_working_directory,
        }
    }
}

/// One configured MCP server and where its connection stands. Not the server's configuration,
/// which `meka mcp list` prints and which a read token has no business seeing.
#[derive(Serialize, ToSchema)]
pub(crate) struct McpServerStateView {
    pub(crate) name: String,
    /// `pending`, `connected`, `failed` or `disabled`.
    pub(crate) state: String,
    /// The MCP protocol version a `connected` server's connection speaks, such as `2026-07-28`;
    /// absent in every other state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) protocol_version: Option<String>,
}

/// What `GET /v1/mcp` answers.
#[derive(Serialize, ToSchema)]
pub(crate) struct McpServersResponse {
    pub(crate) servers: Vec<McpServerStateView>,
    /// Names a credential is stored under that no entry claims, which `DELETE /v1/mcp/{name}`
    /// clears. Absent when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) orphaned_credentials: Vec<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct McpReconnectResponse {
    pub(crate) server: String,
    /// Where the server stands now: `connected`, `failed`, or `pending`.
    ///
    /// A 200 says Meka acted on the request, not that the server came back, so read this to find
    /// out which. `pending` means no attempt was made because one was already under way. A
    /// `disabled` server is a 422 and never appears here.
    pub(crate) state: String,
}

#[cfg(test)]
mod tests;
