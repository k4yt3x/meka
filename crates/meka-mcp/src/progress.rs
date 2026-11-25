//! Plumbing for forwarding MCP `notifications/progress` updates from servers up into the active
//! frontend. rmcp announces a `progressToken` on every request it sends; the server then emits
//! progress notifications carrying that token. The [`McpClientContext`] keeps a map from the
//! server and token to the call's frontend so the rmcp notification dispatch (which runs on a
//! separately-spawned task; see `rmcp::service::spawn_service_task`) can find the per-session UI
//! even though it can't read the caller's task-local. RAII guards remove the entry when the
//! in-flight call finishes so orphaned tokens don't pile up.
//!
//! [`McpClientContext`]: crate::McpClientContext

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use meka_base::frontend::{Frontend, FrontendEvent, ProgressUpdate};
use rmcp::model::{NumberOrString, ProgressNotificationParam, ProgressToken};

/// The in-flight calls of one MCP client context. Per-call entries are keyed by the server and
/// its progress token; the entry also owns the per-session frontend so the dispatch path can route
/// events to the correct UI without relying on task-local propagation (which doesn't survive
/// rmcp's spawned-handler tasks).
#[derive(Default)]
pub(crate) struct ProgressRegistry {
    entries: Arc<Mutex<HashMap<Key, Entry>>>,
}

/// What one in-flight request is found by. rmcp mints the token from a counter that starts at
/// zero on every connection, so two servers with calls in flight hand out the same numbers and a
/// token names a request only beside the server whose connection minted it.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    server_name: String,
    token: String,
}

struct Entry {
    tool_name: String,
    tool_use_id: Option<String>,
    /// The session's frontend that initiated this tool call. `None` outside an agent-driven call
    /// site (e.g. an MCP connection probe). When `None`, `dispatch` falls back to a tracing log
    /// and the user sees nothing.
    frontend: Option<Arc<dyn Frontend>>,
    /// When the call is cut at its own bound, which an elicitation it raises cannot outlive.
    deadline: tokio::time::Instant,
}

impl ProgressRegistry {
    /// Register an in-flight request to `server_name` under `token`, the one rmcp minted for it
    /// and the server echoes. The frontend is the calling session's, stored alongside the call
    /// context so the rmcp notification handler can later look it up by token. Returns a
    /// [`ProgressGuard`] that removes the entry when dropped, the `_progress_guard` binding the
    /// MCP tool adapter holds while the request is in flight.
    pub(crate) fn register(
        &self,
        token: &ProgressToken,
        server_name: String,
        tool_name: String,
        tool_use_id: Option<String>,
        frontend: Option<Arc<dyn Frontend>>,
        deadline: tokio::time::Instant,
    ) -> ProgressGuard {
        let key = Key {
            server_name,
            token: token_key(token),
        };
        meka_base::sync::lock(&self.entries).insert(key.clone(), Entry {
            tool_name,
            tool_use_id,
            frontend,
            deadline,
        });
        ProgressGuard {
            entries: Arc::clone(&self.entries),
            key: Some(key),
        }
    }

    /// Called from `MekaClientHandler::on_progress` (the `ClientHandler` trait impl in
    /// `crates/meka-mcp/src/handler.rs`) with the server the notification came from. Looks up the
    /// registered context by server and token, forwards the update to the per-session frontend, and
    /// emits an `info!` log line for the off-frontend audience (e.g. a tail on the Meka stderr).
    pub(crate) async fn dispatch(&self, server_name: &str, params: ProgressNotificationParam) {
        let key = Key {
            server_name: server_name.to_string(),
            token: token_key(&params.progress_token),
        };
        let snapshot = {
            let entries = meka_base::sync::lock(&self.entries);
            entries.get(&key).map(|e| {
                (
                    e.tool_name.clone(),
                    e.tool_use_id.clone(),
                    e.frontend.clone(),
                )
            })
        };
        let Some((tool_name, tool_use_id, frontend)) = snapshot else {
            tracing::debug!(
                "MCP '{server_name}' progress for unknown token '{token}' (likely canceled); \
                 ignored",
                token = key.token
            );
            return;
        };
        // Sanitized at ingress like a connector's stderr: the line below reaches the terminal at
        // `-v` with whatever escapes the server put in it.
        let message = params
            .message
            .map(|message| meka_base::text::sanitize_to_line(&message, usize::MAX));
        tracing::info!(
            "MCP '{server_name}' {tool_name} progress: {progress}{total}{shown}",
            progress = params.progress,
            total = params
                .total
                .map(|total| format!("/{total}"))
                .unwrap_or_default(),
            shown = message
                .as_deref()
                .map(|message| format!(", {message}"))
                .unwrap_or_default(),
        );
        // A call with no live view open on it, one in the background, has nowhere to show its
        // progress but the log above: a screen draws progress on whichever call is running.
        if let (Some(tool_use_id), Some(frontend)) = (tool_use_id, frontend) {
            frontend
                .emit(FrontendEvent::McpProgress(ProgressUpdate {
                    server_name: server_name.to_string(),
                    tool_name,
                    tool_use_id,
                    progress: params.progress,
                    total: params.total,
                    message,
                }))
                .await;
        }
    }

    /// Where an elicitation from `server_name` goes: the frontend of the tool calls in flight on
    /// that server, when they all belong to one. The server's request lands on the rmcp handler
    /// task with only its own request id and the originating server, and MCP's elicitation is a
    /// server-initiated request with no link back to the tool call that provoked it, so the
    /// in-flight calls are all there is to go on. One session with parallel calls to the server is
    /// unambiguous; two sessions on the same server are not, and picking one would surface the
    /// prompt in the wrong editor and answer the other session's call with what this one typed.
    /// Frontends that name the session whose observers answer them
    /// ([`Frontend::prompts_reach`]) are one route when they name the same one, a parent's and
    /// its sub-agent's included, since one person answers both.
    ///
    /// The route's deadline is the latest of those calls' own: whichever of them asked, the prompt
    /// is answerable for no longer than that call waits, and a call that ends sooner is canceled
    /// with its question by the server.
    pub(crate) fn elicitation_route(&self, server_name: &str) -> ElicitationRoute {
        let calls: Vec<(Arc<dyn Frontend>, tokio::time::Instant)> =
            meka_base::sync::lock(&self.entries)
                .iter()
                .filter(|(key, _entry)| key.server_name == server_name)
                .filter_map(|(_key, entry)| {
                    entry
                        .frontend
                        .clone()
                        .map(|frontend| (frontend, entry.deadline))
                })
                .collect();
        let mut route = ElicitationRoute::Nobody;
        for (frontend, deadline) in calls {
            route = match route {
                ElicitationRoute::Nobody => ElicitationRoute::To { frontend, deadline },
                ElicitationRoute::To {
                    frontend: known,
                    deadline: latest,
                } if one_route(&known, &frontend) => ElicitationRoute::To {
                    frontend: known,
                    deadline: latest.max(deadline),
                },
                _ => return ElicitationRoute::Ambiguous,
            };
        }
        route
    }

    /// Test helper: whether a request to `server_name` is registered under `token`.
    #[cfg(test)]
    pub(crate) fn is_registered(&self, server_name: &str, token: &ProgressToken) -> bool {
        meka_base::sync::lock(&self.entries).contains_key(&Key {
            server_name: server_name.to_string(),
            token: token_key(token),
        })
    }
}

/// Whether a question may go to either frontend: they are the same one, or both name one session
/// whose observers answer them.
fn one_route(known: &Arc<dyn Frontend>, other: &Arc<dyn Frontend>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(known), Arc::as_ptr(other))
        || known
            .prompts_reach()
            .is_some_and(|reach| other.prompts_reach() == Some(reach))
}

/// The registry's spelling of a token: rmcp mints numbers, and a number and its decimal string
/// are one token however a server writes it back.
fn token_key(token: &ProgressToken) -> String {
    match &token.0 {
        NumberOrString::String(text) => text.to_string(),
        NumberOrString::Number(number) => number.to_string(),
    }
}

/// Where an elicitation goes, from [`ProgressRegistry::elicitation_route`].
pub(crate) enum ElicitationRoute {
    /// The one frontend with calls in flight on the server, and the latest of their deadlines.
    To {
        frontend: Arc<dyn Frontend>,
        deadline: tokio::time::Instant,
    },
    /// No call on the server is in flight: it elicited outside a tool call, or the call's guard
    /// is already gone.
    Nobody,
    /// Calls from more than one frontend are in flight on the server.
    Ambiguous,
}

/// RAII guard that removes the registry entry when dropped.
pub(crate) struct ProgressGuard {
    entries: Arc<Mutex<HashMap<Key, Entry>>>,
    key: Option<Key>,
}

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            meka_base::sync::lock(&self.entries).remove(&key);
        }
    }
}

#[cfg(test)]
mod tests;
