//! The server's discovery on the runtime: `/v1/info`, the skill palette, the MCP client's servers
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
use uuid::Uuid;

use super::{installation::refusal, state::ServeState};
use crate::{
    host::http::{
        errors::ProblemDetail,
        handlers::{
            discovery::{self, blocks_turns, readiness},
            info::{InfoResponse, McpReconnectResponse, McpServerStateView, McpServersResponse},
        },
        openapi, scope,
    },
    view::{McpToolView, McpToolsResponse, SkillView},
};

/// The routes served without a token: the health probes, and the OpenAPI document when `docs`
/// asks for it, which describes the deployment rather than reports on it.
pub(crate) fn public(docs: bool) -> Router<ServeState> {
    let probes = Router::new()
        .route("/v1/health/live", get(discovery::live))
        .route("/v1/health/ready", get(ready));
    match docs {
        true => probes.merge(openapi::router()),
        false => probes,
    }
}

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

/// The readiness probe: the store answers a read, a profile is configured, and no MCP server
/// that gates turns has failed.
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
            !listed.servers.iter().any(|server| {
                connections.iter().any(|connection| {
                    connection.name == server.name
                        && connection
                            .state
                            .as_ref()
                            .is_some_and(|connection| blocks_turns(server.required, connection))
                })
            })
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
