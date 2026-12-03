//! Plumbing for forwarding MCP `notifications/progress` updates from servers up to the session that
//! made the call. rmcp announces a `progressToken` on every request it sends; the server then emits
//! progress notifications carrying that token. The [`McpClientContext`] keeps a map from the
//! connection and token to the call's caller so the rmcp notification dispatch (which runs on a
//! separately-spawned task; see `rmcp::service::spawn_service_task`) can find the session even
//! though it can't read the caller's task-local. RAII guards remove the entry when the
//! in-flight call finishes so orphaned tokens don't pile up.
//!
//! [`McpClientContext`]: crate::McpClientContext

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use meka_base::ports::{EngineEvent, ProgressUpdate};
use rmcp::model::{NumberOrString, ProgressNotificationParam, ProgressToken};

use crate::handler::Caller;

/// The in-flight calls of one MCP client context. Per-call entries are keyed by the connection and
/// its progress token; the entry also holds the calling session's caller so the dispatch path can
/// route events to the right session without relying on task-local propagation (which doesn't
/// survive rmcp's spawned-handler tasks).
#[derive(Default)]
pub(crate) struct ProgressRegistry {
    entries: Arc<Mutex<HashMap<Key, Entry>>>,
    /// The last [`ConnectionId`] handed out.
    connections: AtomicU64,
}

/// One connection to a server, as the registry tells it from every other connection of the same
/// context: a server's connection and the one a restart or a reconnect put beside it while calls
/// still run on the first are two.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ConnectionId(u64);

/// What one in-flight request is found by. rmcp mints the token from a counter that starts at
/// zero on every connection, so two connections with calls in flight, of two servers or of one,
/// hand out the same numbers and a token names a request only beside the connection that minted
/// it.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    connection: ConnectionId,
    token: String,
}

struct Entry {
    tool_name: String,
    tool_use_id: Option<String>,
    /// The session that made this tool call. `None` outside an agent-driven call site (e.g. an MCP
    /// connection probe). When `None`, `dispatch` falls back to a tracing log and the user sees
    /// nothing.
    caller: Option<Caller>,
    /// When the call is cut at its own bound, which an elicitation it raises cannot outlive.
    deadline: tokio::time::Instant,
}

impl ProgressRegistry {
    /// A connection id no other connection of this context has: one per connection's handler.
    pub(crate) fn open_connection(&self) -> ConnectionId {
        ConnectionId(self.connections.fetch_add(1, Ordering::Relaxed) + 1)
    }

    /// Register an in-flight request sent on `connection` under `token`, the one rmcp minted for
    /// it and the server echoes. The caller is the calling session, stored alongside the call
    /// context so the rmcp notification handler can later look it up by token. Returns a
    /// [`ProgressGuard`] that removes the entry when dropped, the `_progress_guard` binding the
    /// MCP tool adapter holds while the request is in flight.
    pub(crate) fn register(
        &self,
        token: &ProgressToken,
        connection: ConnectionId,
        tool_name: String,
        tool_use_id: Option<String>,
        caller: Option<Caller>,
        deadline: tokio::time::Instant,
    ) -> ProgressGuard {
        let key = Key {
            connection,
            token: token_key(token),
        };
        meka_base::sync::lock(&self.entries).insert(key.clone(), Entry {
            tool_name,
            tool_use_id,
            caller,
            deadline,
        });
        ProgressGuard {
            entries: Arc::clone(&self.entries),
            key: Some(key),
        }
    }

    /// Called from `MekaClientHandler::on_progress` (the `ClientHandler` trait impl in
    /// `crates/meka-mcp/src/handler.rs`) with the connection the notification came on and its
    /// server's name. Looks up the registered context by connection and token, forwards the update
    /// to the calling session's events, and emits an `info!` log line for the audience off the
    /// session (e.g. a tail on the Meka stderr).
    pub(crate) async fn dispatch(
        &self,
        connection: ConnectionId,
        server_name: &str,
        params: ProgressNotificationParam,
    ) {
        let key = Key {
            connection,
            token: token_key(&params.progress_token),
        };
        let snapshot = {
            let entries = meka_base::sync::lock(&self.entries);
            entries.get(&key).map(|e| {
                (
                    e.tool_name.clone(),
                    e.tool_use_id.clone(),
                    e.caller.as_ref().map(|caller| Arc::clone(&caller.events)),
                )
            })
        };
        let Some((tool_name, tool_use_id, events)) = snapshot else {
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
        if let (Some(tool_use_id), Some(events)) = (tool_use_id, events) {
            events
                .emit(EngineEvent::McpProgress(ProgressUpdate {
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

    /// Where an elicitation that arrived on `connection` goes: the caller of the tool calls in
    /// flight on that connection, when they all belong to one. The server's request lands on the
    /// rmcp handler task with only its own request id and the connection it came on, and MCP's
    /// elicitation is a server-initiated request with no link back to the tool call that provoked
    /// it, so the calls in flight on the connection are all there is to go on; a call on another
    /// connection, the server's same name included, cannot have provoked it. One session with
    /// parallel calls on the connection is unambiguous; two sessions on it are not, and picking one
    /// would surface the prompt in the wrong editor and answer the other session's call with what
    /// this one typed.
    /// Callers whose askers name the session whose observers answer them
    /// ([`meka_base::ports::Asks::prompts_reach`]) are one route when they name the same one, a
    /// parent's and its sub-agent's included, since one person answers both.
    ///
    /// The route's deadline is the latest of those calls' own: whichever of them asked, the prompt
    /// is answerable for no longer than that call waits, and a call that ends sooner is canceled
    /// with its question by the server.
    pub(crate) fn elicitation_route(&self, connection: ConnectionId) -> ElicitationRoute {
        let calls: Vec<(Caller, tokio::time::Instant)> = meka_base::sync::lock(&self.entries)
            .iter()
            .filter(|(key, _entry)| key.connection == connection)
            .filter_map(|(_key, entry)| entry.caller.clone().map(|caller| (caller, entry.deadline)))
            .collect();
        let mut route = ElicitationRoute::Nobody;
        for (caller, deadline) in calls {
            route = match route {
                ElicitationRoute::Nobody => ElicitationRoute::To { caller, deadline },
                ElicitationRoute::To {
                    caller: known,
                    deadline: latest,
                } if one_route(&known, &caller) => ElicitationRoute::To {
                    caller: known,
                    deadline: latest.max(deadline),
                },
                _ => return ElicitationRoute::Ambiguous,
            };
        }
        route
    }

    /// Test helper: whether a request sent on `connection` is registered under `token`.
    #[cfg(test)]
    pub(crate) fn is_registered(&self, connection: ConnectionId, token: &ProgressToken) -> bool {
        meka_base::sync::lock(&self.entries).contains_key(&Key {
            connection,
            token: token_key(token),
        })
    }
}

/// Whether a question may go to either caller: they ask through the same asker, or both askers name
/// one session whose observers answer them.
fn one_route(known: &Caller, other: &Caller) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(&known.asks), Arc::as_ptr(&other.asks))
        || known
            .asks
            .prompts_reach()
            .is_some_and(|reach| other.asks.prompts_reach() == Some(reach))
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
    /// The one caller with calls in flight on the connection, and the latest of their deadlines.
    To {
        caller: Caller,
        deadline: tokio::time::Instant,
    },
    /// No call on the connection is in flight: the server elicited outside a tool call, or the
    /// call's guard is already gone.
    Nobody,
    /// Calls from more than one session are in flight on the connection.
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
