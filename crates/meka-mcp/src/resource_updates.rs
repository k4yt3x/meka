//! In-memory ledger of resources that have been reported as changed via
//! `notifications/resources/updated`. The agent can query this via the `mcp_resource_updates_list`
//! builtin tool to see which resources need refreshing without subscribing again. One per
//! [`McpClientContext`], which is what a notification arrives on.
//!
//! [`McpClientContext`]: crate::McpClientContext

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

type Ledger = HashMap<(String /* server */, String /* uri */), u64>;

#[derive(Default)]
pub struct ResourceUpdates {
    ledger: Mutex<Ledger>,
}

/// How much of one URI the ledger keeps, in terminal columns. A URI comes from the server, any
/// length it likes up to a message's bound, and reaches the model in every listing of the ledger
/// and the log of every update: past this it is cut and marked, far above any URI a server means.
const MAX_URI_COLUMNS: usize = 2048;

/// The most entries the ledger will hold. Keyed by `(server, uri)`, so a server that invents a
/// fresh URI per notification grows it without bound, and nothing ever removes an entry. The bound
/// is generous: a server with more than this many *distinct* resources changing in one process
/// lifetime is not one the agent can act on resource by resource anyway.
const MAX_LEDGER_ENTRIES: usize = 10_000;

impl ResourceUpdates {
    /// Record that a resource was updated, answering the URI as the ledger keeps it: on one line,
    /// without the characters that would repaint a terminal or reorder what a reader sees, and cut
    /// at [`MAX_URI_COLUMNS`]. The one door a `resources/updated` of either era takes, so what
    /// the server wrote reaches neither the model nor the log as written. Stamp is unix seconds.
    pub(crate) fn record(&self, server_name: &str, uri: &str) -> String {
        let uri = meka_base::text::sanitize_to_line(uri, MAX_URI_COLUMNS);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut state = meka_base::sync::lock(&self.ledger);
        let key = (server_name.to_string(), uri.clone());
        // Re-recording a URI already in the ledger is just a restamp and cannot grow it.
        if state.len() >= MAX_LEDGER_ENTRIES && !state.contains_key(&key) {
            // Drop the oldest rather than refusing the new one: the agent asks this list what to
            // re-read, and the freshest changes are the ones it has not seen.
            if let Some(oldest) = state
                .iter()
                .min_by_key(|(_, stamp)| **stamp)
                .map(|(key, _)| key.clone())
            {
                state.remove(&oldest);
                tracing::debug!(
                    "resource update ledger is full at {MAX_LEDGER_ENTRIES} entries; evicted {server}:{uri}",
                    server = oldest.0,
                    uri = oldest.1
                );
            }
        }
        state.insert(key, stamp);
        uri
    }

    /// Drop every update recorded for `server_name`: the server is out of the configuration, and
    /// a URI of its would send the agent to re-read what no tool can reach.
    pub(crate) fn forget(&self, server_name: &str) {
        meka_base::sync::lock(&self.ledger).retain(|(server, _), _| server != server_name);
    }

    /// Snapshot every recorded update. Returned entries are sorted by server name then URI for
    /// stable output.
    pub fn snapshot(&self) -> Vec<(String, String, u64)> {
        let state = meka_base::sync::lock(&self.ledger);
        let mut out: Vec<(String, String, u64)> = state
            .iter()
            .map(|((server, uri), stamp)| (server.clone(), uri.clone(), *stamp))
            .collect();
        drop(state);
        out.sort_by(|a, b| (a.0.as_str(), a.1.as_str()).cmp(&(b.0.as_str(), b.1.as_str())));
        out
    }
}

#[cfg(test)]
mod tests;
