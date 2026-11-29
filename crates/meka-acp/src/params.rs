//! What a `session/*` request names, read and refused in the words an editor is told (its
//! session, its roots, its MCP servers, a session already open or a sub-agent's), and the rows
//! `session/list` answers with.

use std::path::PathBuf;

use agent_client_protocol::v1::schema::SessionInfo;
use meka_base::paths::Directories;

use super::errors::invalid_params_error;

/// A client's `additionalDirectories`, each admitted as a workspace root by the rule a sub-agent's
/// are ([`meka_base::workspace::accept_root`]), in the canonical spelling the row records and
/// `session/list` reports; refused, naming every entry that fails, when any does.
///
/// A relative entry has no base to resolve against that the client named, and a missing one, a
/// file or one the sandbox masks grants the session nothing while the listing would report it, so
/// each is refused as `cwd` is, never kept as sent.
pub(super) fn accept_roots(
    roots: &[PathBuf],
    directories: &Directories,
) -> Result<Vec<PathBuf>, agent_client_protocol::Error> {
    let mut accepted = Vec::with_capacity(roots.len());
    let mut refusals = Vec::new();
    for root in roots {
        match meka_base::workspace::accept_root(root, directories) {
            Ok(canonical) => accepted.push(canonical),
            Err(reason) => refusals.push(format!(
                "additionalDirectories entry '{}' {reason}",
                root.display()
            )),
        }
    }
    if refusals.is_empty() {
        Ok(accepted)
    } else {
        Err(invalid_params_error(refusals.join("\n")))
    }
}
/// The `sessionId` a request names, as the id every session this host serves is keyed by.
/// Anything that is not a UUID names nothing this process could have handed out, so it is refused
/// as malformed rather than looked up.
pub(super) fn parse_session_id(
    session_id: &str,
) -> Result<uuid::Uuid, agent_client_protocol::Error> {
    uuid::Uuid::parse_str(session_id)
        .map_err(|_| invalid_params_error(format!("malformed sessionId: {session_id}")))
}

/// The refusal of a load or a resume of a session the editor has open.
pub(super) fn already_loaded() -> agent_client_protocol::Error {
    invalid_params_error("session is already loaded; call session/close first")
}

/// How many sessions one `session/list` page holds.
pub(super) const SESSION_LIST_PAGE: u32 = 50;

/// Where `session/list` says a session is when its row records no directory.
pub(super) fn listing_fallback_cwd() -> PathBuf {
    // Fallback for a row carrying no `cwd`, which an import produces when the archive omits it or
    // names one that is not a directory here. The process cwd matches what the agent would use for
    // relative-path resolution if the client picked one of these to load. That is better than
    // refusing to surface them. One whose path is not valid Unicode cannot be sent, and falls back
    // as one that cannot be read does.
    std::env::current_dir()
        .ok()
        .filter(|directory| meka_base::workspace::is_unicode(directory))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// One row of `session/list`, in `fallback_cwd` when the row records no directory.
pub(super) fn session_info(
    summary: meka_runtime::catalog::SessionSummary,
    fallback_cwd: &std::path::Path,
) -> SessionInfo {
    let cwd = summary.cwd.unwrap_or_else(|| fallback_cwd.to_path_buf());
    let mut info = SessionInfo::new(summary.id.to_string(), cwd).updated_at(summary.updated_at);
    if !summary.additional_roots.is_empty() {
        info = info.additional_directories(summary.additional_roots);
    }
    if !summary.title.is_empty() {
        info = info.title(summary.title);
    }
    info
}

/// The refusal of a fork of `source`, a sub-agent's session as `terms` say, whose copy would be
/// a sub-agent's too.
pub(super) fn fork_of_a_sub_agent(
    terms: &meka_runtime::catalog::SpawnTerms,
    source: uuid::Uuid,
) -> agent_client_protocol::Error {
    let remedy = match terms.parent {
        Some(_) => ", so a copy of it cannot be driven; continue it with `agent_followup` there",
        None => ", so a copy of it cannot be driven",
    };
    invalid_params_error(format!("{}{remedy}", terms.describe(source)))
}
/// Say in the log that the `mcpServers` a `door` was sent are not used: MCP servers come from
/// `config.toml`.
pub(super) fn ignore_client_mcp_servers(
    door: &str,
    servers: &[agent_client_protocol::v1::schema::McpServer],
) {
    if !servers.is_empty() {
        let provided = servers.len();
        tracing::warn!(
            "{door}: ignoring {provided} client-provided mcpServers; MCP servers come from \
             config.toml"
        );
    }
}
