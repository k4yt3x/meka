//! Server-level discovery endpoints: `/v1/info`, `/v1/skills`, `/v1/mcp`.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Serialize;
use utoipa::ToSchema;

use crate::{
    host::http::{
        auth::Principal,
        errors::{ErrorKind, ProblemDetail},
        scope::{self},
        state::ServerState,
    },
    view::{McpToolView, McpToolsResponse, SkillView},
};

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
    State(state): State<ServerState>,
    scoped: scope::Scoped<scope::AnyRead>,
) -> Result<Json<InfoResponse>, ProblemDetail> {
    let config = &state.shared.config;
    let mut scopes: Vec<String> = scoped.principal.scopes.to_vec();
    scopes.sort_unstable();
    let default_working_directory = sees_session_directories(&scoped.principal)
        .then(super::sessions::default_working_directory)
        .and_then(stated_directory);
    Ok(Json(InfoResponse {
        version: env!("CARGO_PKG_VERSION").to_string(),
        default_permission: config.permission.to_string(),
        enabled_permissions: config
            .enabled_permissions
            .iter()
            .map(|p| p.to_string())
            .collect(),
        scopes,
        default_working_directory,
    }))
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
    State(state): State<ServerState>,
    _scoped: scope::Scoped<scope::AnyRead>,
) -> Result<Json<Vec<SkillView>>, ProblemDetail> {
    let snapshot = state.shared.skills.current().await;
    let skills = snapshot.skills.iter().map(SkillView::from).collect();
    Ok(Json(skills))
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
    State(state): State<ServerState>,
    _scoped: scope::Scoped<scope::AnyRead>,
) -> Result<Json<McpServersResponse>, ProblemDetail> {
    let Some(manager) = state.shared.mcp_manager.as_ref() else {
        return Ok(Json(McpServersResponse {
            servers: Vec::new(),
            orphaned_credentials: Vec::new(),
        }));
    };
    let names = manager.server_names();
    let mut servers = Vec::with_capacity(names.len());
    for name in names {
        let (server_state, protocol_version) = match manager.server_entry(&name) {
            Some(entry) => (
                entry.state().await.label().to_string(),
                entry
                    .protocol_version()
                    .await
                    .map(|version| version.to_string()),
            ),
            None => ("unknown".to_string(), None),
        };
        servers.push(McpServerStateView {
            name,
            state: server_state,
            protocol_version,
        });
    }
    // Against the file's entries as well as the manager's: an entry added in a shell and not yet
    // served is configured, and its credential is no orphan to clear. A file that fails to parse
    // reads as empty, which leaves the manager's word.
    let mut claimed = manager.server_configs();
    let (config_file, _) = crate::config::load_config_file(&state.shared.config.directories);
    claimed.extend(
        config_file
            .mcp
            .and_then(|mcp| mcp.servers)
            .unwrap_or_default(),
    );
    let orphaned_credentials =
        crate::installation::mcp::orphaned_credentials(&claimed, &state.shared.store.token_store())
            .await
            .map_err(|error| {
                ProblemDetail::internal_sanitized("failed to read the credentials", error)
            })?;
    Ok(Json(McpServersResponse {
        servers,
        orphaned_credentials,
    }))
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
    State(state): State<ServerState>,
    _scoped: scope::Scoped<scope::McpRead>,
    Path(name): Path<String>,
) -> Result<Json<McpToolsResponse>, ProblemDetail> {
    let manager = state
        .shared
        .mcp_manager
        .as_ref()
        .ok_or_else(|| no_such_server(&state, &name))?;
    if manager.server_entry(&name).is_none() {
        return Err(no_such_server(&state, &name));
    }
    let tools = manager
        .list_advertised_tools(&name)
        .await
        // A connection or `list_tools` failure is upstream, not the caller's: 502, the same
        // classification `MekaError::Provider` gets. The reason stays in the log: a connector's
        // reason has carried a spawn command line and a URL with its key, which are for the
        // operator's terminal, and `internals.md` promises an MCP refusal names the server only.
        .map_err(|error| {
            tracing::warn!("failed to list the tools of MCP server '{name}': {error}");
            ProblemDetail::new(
                ErrorKind::Provider,
                StatusCode::BAD_GATEWAY,
                format!(
                    "MCP server '{name}' could not list its tools; the reason is in the Meka log"
                ),
            )
            .with("server", name.clone())
        })?;
    Ok(Json(McpToolsResponse {
        server: name,
        tools: tools.iter().map(McpToolView::from).collect(),
    }))
}

fn no_such_server(state: &ServerState, name: &str) -> ProblemDetail {
    let known = state
        .shared
        .mcp_manager
        .as_ref()
        .map(|manager| manager.server_names())
        .unwrap_or_default();
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        crate::text::unknown_name("MCP server", name, known),
    )
    .with("server", name.to_string())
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
    State(state): State<ServerState>,
    _scoped: scope::Scoped<scope::McpWrite>,
    Path(name): Path<String>,
) -> Result<Json<McpReconnectResponse>, ProblemDetail> {
    let manager = state
        .shared
        .mcp_manager
        .as_ref()
        .ok_or_else(|| no_such_server(&state, &name))?;
    let entry = manager
        .server_entry(&name)
        .ok_or_else(|| no_such_server(&state, &name))?;

    // Read once, before the attempt, and classify the outcome against it rather than against the
    // wording of the error. `reconnect_server` refuses two states outright, and telling them apart
    // by sniffing the message for "disabled" makes a status code hostage to a string an upstream
    // server could also produce.
    let state_before = entry.state().await;
    if matches!(state_before, crate::mcp::ServerState::Pending) {
        // Not an error. The startup connector owns every `Pending` entry and is already connecting
        // it, so nothing is wrong and nothing needs doing; reporting the refusal as 502 would tell
        // a dashboard the server had failed when it is merely still starting, which is exactly
        // when a dashboard polling `GET /v1/mcp` reaches for this button.
        return Ok(Json(McpReconnectResponse {
            server: name,
            state: state_before.label().to_string(),
        }));
    }

    let timeout = state.shared.config.mcp_connect_timeout;
    let resolved = manager
        .reconnect_server(&name, timeout)
        .await
        .map_err(|error| {
            // A disabled server is the caller asking for something the config forbids (422); a
            // transport failure is upstream (502), the same classification `mcp_tools` gives it.
            // Collapsing both into 422 would tell a client to fix its request when the fix is to
            // start the server.
            let (kind, status) = if matches!(state_before, crate::mcp::ServerState::Disabled) {
                (ErrorKind::InvalidBody, StatusCode::UNPROCESSABLE_ENTITY)
            } else {
                (ErrorKind::Provider, StatusCode::BAD_GATEWAY)
            };
            // The reason stays in the log, for the reason `mcp_tools` gives.
            tracing::warn!("failed to reconnect MCP server '{name}' via HTTP: {error}");
            ProblemDetail::new(
                kind,
                status,
                format!(
                    "MCP server '{name}' did not reconnect; it is {}; the reason is in the Meka log",
                    state_before.label()
                ),
            )
            .with("server", name.clone())
        })?;
    tracing::info!(
        "reconnected MCP server '{name}' via HTTP: {state}",
        state = resolved.label()
    );
    Ok(Json(McpReconnectResponse {
        server: name,
        state: resolved.label().to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn principal(scopes: &[&str]) -> Principal {
        Principal {
            token_id: "token".to_string(),
            scopes: scopes.iter().map(ToString::to_string).collect(),
        }
    }

    /// The directory is stated when its name is text, and left out when the server cannot determine
    /// it or JSON cannot carry it, so neither fails the answer.
    #[test]
    fn a_directory_is_stated_only_as_text() {
        let work = std::path::PathBuf::from("/work");
        assert_eq!(stated_directory(Ok(work)).as_deref(), Some("/work"));
        assert_eq!(stated_directory(Err(std::io::Error::other("gone"))), None);
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let not_text = std::ffi::OsString::from_vec(b"/work-\xff".to_vec());
            assert_eq!(stated_directory(Ok(not_text.into())), None);
        }
    }

    /// Either `sessions` scope shows where sessions work, and no other scope does.
    #[test]
    fn only_a_sessions_scope_shows_where_sessions_work() {
        assert!(sees_session_directories(&principal(&["sessions:r"])));
        assert!(sees_session_directories(&principal(&[
            "mcp:r",
            "sessions:w"
        ])));
        assert!(!sees_session_directories(&principal(&[
            "config:r",
            "mcp:r",
            "memory:r",
            "schedule:r",
            "skills:r",
        ])));
    }
}
