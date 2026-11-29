//! What the model subscribed to on each server, and the stream a modern server's notifications
//! arrive on.
//!
//! A server of the era with an `initialize` handshake pushes `tools/list_changed` and
//! `resources/updated` on its own and takes `resources/subscribe` per URI. A server of the
//! 2026-07-28 era pushes nothing unsolicited: every notification kind a client wants rides one
//! `subscriptions/listen` stream the client opened, acknowledged with the subset the server will
//! honor, and the URIs the client wants updates for are part of that stream's filter. So the
//! subscribed set lives here, per entry, and is applied to whichever connection the entry holds:
//! as the per-URI requests on a legacy one, as the stream's filter on a modern one, and again on
//! every connection the entry adopts after the first.
//!
//! Each URI in the set has its holders, the sessions that subscribed to it: the process has one
//! connection per server, and one session's unsubscribe must not end what another still watches.
//! The holders are the sessions', not the connection's: a restart builds the server a new entry,
//! which takes them over and asks its first connection for them as it would a later one, and only
//! a removal ends them with the entry.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use meka_base::error::{MekaError, Result};
use rmcp::{
    model::{
        ServerNotification, SubscribeRequestParams, SubscriptionFilter, UnsubscribeRequestParams,
    },
    service::{Subscription, SubscriptionEnd},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{McpClientManager, ServerEntry, bounded, handler};

/// How long the pump waits before opening another stream in place of one that ended while its
/// connection lives. Doubled after each stream that ended within [`REOPEN_MAX_BACKOFF`] of
/// opening, up to that bound, so a server that ends every stream at once is asked again at a
/// walking pace rather than in a loop; a stream that lived longer starts the schedule over.
const REOPEN_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const REOPEN_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// The wait before opening a stream in place of one that lived `lived`: the schedule starts over
/// after a stream that lived out the longest wait, and continues from `backoff` after a shorter
/// one.
fn backoff_before_reopen(backoff: Duration, lived: Duration) -> Duration {
    if lived >= REOPEN_MAX_BACKOFF {
        REOPEN_INITIAL_BACKOFF
    } else {
        backoff
    }
}

/// The wait after `backoff`: doubled, up to the longest.
fn next_backoff(backoff: Duration) -> Duration {
    backoff.saturating_mul(2).min(REOPEN_MAX_BACKOFF)
}

/// One server entry's subscribed set, and the pump draining its stream while one is open.
#[derive(Default)]
pub(crate) struct Subscriptions {
    /// Each URI subscribed to, with the sessions holding it. A URI is in the map only while it has
    /// a holder, so the keys are the set the server is asked to watch.
    holders: std::sync::Mutex<BTreeMap<String, BTreeSet<Uuid>>>,
    /// Held while the server is told anything about the set; see [`telling`]. Across a re-issue,
    /// so two tools changing the set at once open their streams in turn and the pump installed
    /// last drains a stream opened for the set as it stood by then; across a legacy server's
    /// subscribe or unsubscribe, which are two requests the server may take in either order once
    /// both are in flight; and across a URI's first hold until the server has answered for it, so
    /// a URI with a holder is one the server has accepted.
    pump: tokio::sync::Mutex<Option<Pump>>,
}

/// What adding one session to one URI's holders found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// The URI had no holder: it has joined the set, and the server is to be asked for it.
    First,
    /// Another session held it, or this one did already: the server watches it.
    Joined,
}

/// What ends the task draining one stream: canceled when a later stream replaces it.
struct Pump {
    stop: CancellationToken,
}

/// What taking one session off one URI's holders left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Released {
    /// The session was not among them, and nothing changed.
    NotHeld,
    /// Another session holds it still, so the server goes on watching it.
    StillHeld,
    /// It was the last holder: the URI has left the set, and the server is to be told.
    Ended,
}

impl Subscriptions {
    /// The URIs some session holds, in one order.
    pub(crate) fn uris(&self) -> Vec<String> {
        meka_base::sync::lock(&self.holders)
            .keys()
            .cloned()
            .collect()
    }

    /// Every session that holds a URI here.
    fn sessions(&self) -> BTreeSet<Uuid> {
        meka_base::sync::lock(&self.holders)
            .values()
            .flatten()
            .copied()
            .collect()
    }

    /// A set holding what `previous` holds, for the entry a restart builds in place of the one
    /// `previous` belongs to, before anything can reach the new entry.
    pub(crate) fn carried_from(previous: &Self) -> Self {
        Self {
            holders: std::sync::Mutex::new(meka_base::sync::lock(&previous.holders).clone()),
            pump: tokio::sync::Mutex::new(None),
        }
    }

    /// Add `session` to `uri`'s holders.
    pub(crate) fn hold(&self, uri: &str, session: Uuid) -> Held {
        let mut holders = meka_base::sync::lock(&self.holders);
        let holding = holders.entry(uri.to_string()).or_default();
        let first = holding.is_empty();
        holding.insert(session);
        drop(holders);
        if first { Held::First } else { Held::Joined }
    }

    /// Whether some session holds `uri`.
    fn is_held(&self, uri: &str) -> bool {
        meka_base::sync::lock(&self.holders).contains_key(uri)
    }

    /// Take `session` off `uri`'s holders.
    fn release(&self, uri: &str, session: Uuid) -> Released {
        let mut holders = meka_base::sync::lock(&self.holders);
        let Some(holding) = holders.get_mut(uri) else {
            return Released::NotHeld;
        };
        if !holding.remove(&session) {
            return Released::NotHeld;
        }
        if !holding.is_empty() {
            return Released::StillHeld;
        }
        holders.remove(uri);
        Released::Ended
    }

    /// Take `session` off every URI it holds, answered with the URIs that leaves with no holder.
    fn release_session(&self, session: Uuid) -> Vec<String> {
        let mut holders = meka_base::sync::lock(&self.holders);
        let mut ended = Vec::new();
        holders.retain(|uri, holding| {
            if holding.remove(&session) && holding.is_empty() {
                ended.push(uri.clone());
                return false;
            }
            true
        });
        ended
    }
}

/// What ending one session's subscription to a URI came to.
#[must_use = "a URI no session holds is watched by its server until the ending is told"]
pub enum Unsubscribed {
    /// The session held no subscription to the URI, and nothing changed.
    NotHeld,
    /// Another session holds the URI still, so the server goes on watching it.
    StillHeld,
    /// The session was the URI's last holder: the URI has left the set, and the server is told
    /// through the ending.
    Ended(Ending),
}

/// A URI no session holds now, which its server watches until [`Ending::tell`] tells it.
pub struct Ending {
    entry: Arc<ServerEntry>,
    uri: String,
}

/// Whether the entry's connection is of the era whose notifications ride a listen stream.
async fn is_modern(entry: &ServerEntry) -> bool {
    entry
        .protocol_version()
        .await
        .is_some_and(|version| !version.has_initialize())
}

/// The lock on what `entry`'s server is told about the set, waited for until `cancellation` fires.
/// The wait is the caller's to stop: whoever holds the lock is inside a bounded request, and a tool
/// call stopped by the user should not sit that bound out first.
async fn telling<'a>(
    entry: &'a ServerEntry,
    cancellation: &CancellationToken,
) -> Result<tokio::sync::MutexGuard<'a, Option<Pump>>> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => Err(MekaError::Interrupted),
        pump = entry.subscriptions.pump.lock() => Ok(pump),
    }
}

/// Ask `entry`'s server for updates to `uri` from now on, held by `session`.
///
/// Succeeds only when the server will send them: a legacy server's rejection is its error, a modern
/// server's is the acknowledgment leaving the URI out. Either takes `session`'s hold back, so a URI
/// the server will not watch is not asked for again on every later connection. A URI another
/// session holds is not asked for at all: its first holder was answered under the same lock, so
/// the server watches it already, and one still waiting on its answer is waited for.
pub async fn subscribe(
    entry: &Arc<ServerEntry>,
    session: Uuid,
    uri: String,
    cancellation: &CancellationToken,
) -> Result<()> {
    let mut pump = telling(entry, cancellation).await?;
    if entry.subscriptions.hold(&uri, session) == Held::Joined {
        return Ok(());
    }
    let outcome = if is_modern(entry).await {
        reopen_stream(entry, &mut pump, cancellation, Mending::Reconnect)
            .await
            .and_then(|accepted| {
                if accepted.contains(&uri) {
                    Ok(())
                } else {
                    Err(MekaError::McpConnection {
                        server_name: entry.server_name.clone(),
                        message: format!("does not accept a subscription to '{uri}'"),
                    })
                }
            })
    } else {
        legacy_subscribe(entry, &uri, cancellation, Mending::Reconnect).await
    };
    if outcome.is_err() {
        // Taken back before the lock goes, so no session waiting on it joins a hold the server
        // refused.
        entry.subscriptions.release(&uri, session);
    }
    drop(pump);
    outcome
}

/// End `session`'s subscription to `uri` on `entry`'s server, at once. The server is to be told
/// only when no other session holds the URI, which the answer's [`Ending`] does; a session that
/// holds nothing changes nothing.
pub fn unsubscribe(entry: &Arc<ServerEntry>, session: Uuid, uri: &str) -> Unsubscribed {
    match entry.subscriptions.release(uri, session) {
        Released::NotHeld => Unsubscribed::NotHeld,
        Released::StillHeld => Unsubscribed::StillHeld,
        Released::Ended => Unsubscribed::Ended(Ending {
            entry: Arc::clone(entry),
            uri: uri.to_string(),
        }),
    }
}

impl Ending {
    /// Ask the server to stop sending updates to the URI: a modern one by a stream for the set as
    /// it now stands, a legacy one by `resources/unsubscribe`. A server with no connection, one
    /// still connecting or one that failed, is asked nothing and the ending is done: the session's
    /// hold is released already, and the next connection is asked for the set as it then stands.
    /// An entry the manager took out answers why, since a restart built another that holds what
    /// this one held.
    pub async fn tell(self, cancellation: &CancellationToken) -> Result<()> {
        match self.entry.state().await {
            super::ServerState::Pending
            | super::ServerState::Failed { .. }
            | super::ServerState::Disabled => return Ok(()),
            super::ServerState::Connected { .. } | super::ServerState::Closed(_) => {}
        }
        unwatch(
            &self.entry,
            std::slice::from_ref(&self.uri),
            cancellation,
            Mending::Reconnect,
        )
        .await
    }
}

/// Tell `entry`'s server it is to watch `ended` no longer, under the lock on what it is told: a
/// modern server by a stream for the set as it now stands, a legacy one by an unsubscribe per URI.
/// A URI a session subscribed to between its release and this taking the lock has a holder again,
/// who was told the server watches it, so it is left out: an unsubscribe sent for it would end
/// what that session asked for. Every hold is made under this lock, so none joins while the server
/// is told. Every URI is tried, and the first failure is the answer.
async fn unwatch(
    entry: &Arc<ServerEntry>,
    ended: &[String],
    cancellation: &CancellationToken,
    mending: Mending,
) -> Result<()> {
    let mut pump = telling(entry, cancellation).await?;
    let ended: Vec<&String> = ended
        .iter()
        .filter(|uri| !entry.subscriptions.is_held(uri))
        .collect();
    if ended.is_empty() {
        return Ok(());
    }
    if is_modern(entry).await {
        reopen_stream(entry, &mut pump, cancellation, mending).await?;
        return Ok(());
    }
    let mut told = Ok(());
    for uri in ended {
        if let Err(error) = legacy_unsubscribe(entry, uri, cancellation, mending).await
            && told.is_ok()
        {
            told = Err(error);
        }
    }
    drop(pump);
    told
}

impl McpClientManager {
    /// Every session that holds a resource subscription on one of this manager's servers.
    pub fn subscription_holders(&self) -> BTreeSet<Uuid> {
        self.entries()
            .into_iter()
            .flat_map(|(_, entry)| entry.subscriptions.sessions())
            .collect()
    }

    /// Take `session` off every resource subscription it holds, as a deleted session's go, at
    /// once. Each server whose URIs that leaves with no holder is told in the background, so the
    /// deletion waits on no server; what a server fails to take is logged.
    pub fn release_subscriptions_of(&self, session: Uuid) {
        for (_, entry) in self.entries() {
            let ended = entry.subscriptions.release_session(session);
            if !ended.is_empty() {
                tokio::spawn(stop_watching(entry, ended));
            }
        }
    }
}

/// Tell `entry`'s server it is to watch `ended` no longer: a modern server by a stream for the set
/// as it now stands, a legacy one by an unsubscribe per URI. Only on the connection the entry
/// holds, since a closed one is no reason to make another: the next connection is asked for the
/// set without them.
async fn stop_watching(entry: Arc<ServerEntry>, ended: Vec<String>) {
    let server_name = entry.server_name.as_str();
    if entry.require_connected().await.is_err() {
        tracing::debug!(
            "MCP server '{server_name}' is not connected; its next connection is asked for the \
             subscriptions as they now stand"
        );
        return;
    }
    if let Err(error) = unwatch(&entry, &ended, &CancellationToken::new(), Mending::Never).await {
        tracing::warn!(
            "failed to stop MCP server '{server_name}' watching {ended:?}, which no session holds \
             now: {error}"
        );
    }
}

/// Whether a request that meets a connection a fresh one would mend asks for one: a closed
/// transport, or a rejection as unauthorized under `headers_helper`. The carry-over onto a
/// connection just adopted never does, nor does telling a server what a deleted session held: the
/// fresh connection would carry the set over again, and a server that rejects it on every
/// connection would be reconnected to without end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mending {
    Reconnect,
    Never,
}

/// [`resume`] as a task's future, boxed under a named type: the stream it opens can, elsewhere, ask
/// for a reconnect, whose adoption spawns this again, and the future's own type would otherwise
/// contain itself.
pub(super) fn resumption(entry: Arc<ServerEntry>) -> futures::future::BoxFuture<'static, ()> {
    Box::pin(async move { resume(&entry).await })
}

/// Carry the set over onto the connection `entry` has just adopted, and open the stream a modern
/// one delivers on: the first connection of an entry a restart built carries over what the entry
/// it replaces held. A URI the server will not watch keeps its holders, and is logged: the model
/// asked on a connection that is gone, and nothing is waiting on the answer.
///
/// Runs beside the connection rather than ahead of it, so by the time it runs a shutdown may have
/// closed what it was to carry the set onto; nothing is owed then, and nothing is said.
pub(super) async fn resume(entry: &Arc<ServerEntry>) {
    let cancellation = CancellationToken::new();
    if entry.connects.stopping().is_cancelled() || entry.require_connected().await.is_err() {
        return;
    }
    // Under the lock, so an unsubscribe told meanwhile reaches the server after the subscribe it
    // ends, and no URI joins the set between the asking and the reading of the answer.
    let Ok(mut pump) = telling(entry, &cancellation).await else {
        return;
    };
    if is_modern(entry).await {
        match reopen_stream(entry, &mut pump, &cancellation, Mending::Never).await {
            Ok(accepted) => {
                let refused: Vec<String> = entry
                    .subscriptions
                    .uris()
                    .into_iter()
                    .filter(|uri| !accepted.contains(uri))
                    .collect();
                if !refused.is_empty() {
                    tracing::warn!(
                        "MCP server '{server_name}' does not accept a subscription to {refused:?} \
                         on its new connection",
                        server_name = entry.server_name
                    );
                }
            }
            Err(error) => tracing::debug!(
                "MCP server '{server_name}' opened no notification stream: {error}",
                server_name = entry.server_name
            ),
        }
        return;
    }
    for uri in entry.subscriptions.uris() {
        if let Err(error) = legacy_subscribe(entry, &uri, &cancellation, Mending::Never).await {
            if entry.connects.stopping().is_cancelled() {
                return;
            }
            tracing::warn!(
                "failed to subscribe to '{uri}' again on MCP server '{server_name}': {error}",
                server_name = entry.server_name
            );
        }
    }
    drop(pump);
}

/// Open a stream for the set as it stands and make its pump the entry's, under the lock whose
/// guard `pump` is, ending the previous pump once the new stream is acknowledged so no
/// notification falls between the two. Returns the URIs the acknowledgment accepted.
async fn reopen_stream(
    entry: &Arc<ServerEntry>,
    pump: &mut Option<Pump>,
    cancellation: &CancellationToken,
    mending: Mending,
) -> Result<BTreeSet<String>> {
    let subscription = open_stream(entry, cancellation, mending).await?;
    tracing::debug!(
        "MCP server '{server_name}' acknowledged a notification stream for {filter:?}",
        server_name = entry.server_name,
        filter = subscription.acknowledged()
    );
    let accepted = subscription
        .acknowledged()
        .resource_subscriptions
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();
    if let Some(previous) = pump.take() {
        previous.stop.cancel();
    }
    *pump = Some(spawn_pump(entry, subscription));
    Ok(accepted)
}

/// `subscriptions/listen` for the set as it stands, acknowledged. When `mending` allows, a
/// connection that closed or was rejected as unauthorized is mended as any request's is, and the
/// stream is asked for once more on the new one. The adoption carries the set over too, and the
/// later of the two streams is the one the entry keeps.
async fn open_stream(
    entry: &Arc<ServerEntry>,
    cancellation: &CancellationToken,
    mending: Mending,
) -> Result<Subscription> {
    bounded(entry, "subscriptions/listen", cancellation, async {
        let listen = |peer: rmcp::Peer<rmcp::RoleClient>| async move {
            peer.listen(listen_filter(&entry.subscriptions.uris()))
                .await
        };
        let opened = match mending {
            Mending::Reconnect => entry.on_a_connection(cancellation, listen).await?,
            Mending::Never => {
                let connection = entry.live_connection().await?;
                listen(connection.peer.clone()).await
            }
        };
        opened.map_err(|error| MekaError::McpConnection {
            server_name: entry.server_name.clone(),
            message: format!("failed to open the notification stream: {error}"),
        })
    })
    .await
}

/// The stream's filter: every list-changed kind, which the acknowledgment trims to what the
/// server advertises, and the URIs the model asked for.
fn listen_filter(uris: &[String]) -> SubscriptionFilter {
    let mut filter = SubscriptionFilter::builder()
        .tools_list_changed()
        .prompts_list_changed()
        .resources_list_changed();
    if !uris.is_empty() {
        filter = filter.resource_subscriptions(uris.iter().cloned());
    }
    filter.build()
}

fn spawn_pump(entry: &Arc<ServerEntry>, subscription: Subscription) -> Pump {
    let stop = CancellationToken::new();
    tokio::spawn(drain(Arc::clone(entry), subscription, stop.clone()));
    Pump { stop }
}

/// How a stream ended, in the words of the line that reports it, and whether the server chose to
/// end it, which is its prerogative and no cause for a warning.
struct Ended {
    what: String,
    by_the_server: bool,
}

impl Ended {
    fn of(end: Option<&SubscriptionEnd>) -> Self {
        let (what, by_the_server) = match end {
            Some(SubscriptionEnd::Lagged { capacity }) => (
                format!("sent notifications faster than Meka read them ({capacity} buffered)"),
                false,
            ),
            Some(SubscriptionEnd::Graceful(_)) => {
                ("ended its notification stream".to_string(), true)
            }
            Some(SubscriptionEnd::Cancelled) => {
                ("canceled its notification stream".to_string(), true)
            }
            Some(SubscriptionEnd::Abrupt) => (
                "notification stream ended without a final result".to_string(),
                false,
            ),
            Some(other) => (format!("notification stream ended ({other:?})"), false),
            None => ("notification stream ended".to_string(), false),
        };
        Self {
            what,
            by_the_server,
        }
    }
}

/// Feed one stream's notifications where the handler feeds a legacy server's, until `stop` says a
/// later stream has taken over. A stream that ends while its connection lives, whether the server
/// closed it, Meka fell behind on it, or a proxy cut the long request it rides on, is replaced by
/// another for the set as it now stands: the server sends nothing again until asked. One that
/// ended with its connection is left to the next connection, whose adoption opens its own.
async fn drain(entry: Arc<ServerEntry>, mut subscription: Subscription, stop: CancellationToken) {
    let mut backoff = REOPEN_INITIAL_BACKOFF;
    let mut opened = tokio::time::Instant::now();
    let mut announced: Option<String> = None;
    loop {
        let next = tokio::select! {
            biased;
            _ = stop.cancelled() => {
                if let Err(error) = subscription.cancel().await {
                    tracing::debug!(
                        "failed to cancel MCP server '{server_name}' notification stream: {error}",
                        server_name = entry.server_name
                    );
                }
                return;
            }
            next = subscription.next() => next,
        };
        let ended = match next {
            Ok(Some(notification)) => {
                // On a task of its own, as rmcp runs a legacy server's notification handlers: a
                // tool refresh is a request round trip, and a stream read behind one for its
                // length fills and ends the stream.
                tokio::spawn(dispatch(Arc::clone(&entry), notification));
                continue;
            }
            Ok(None) => Ended::of(subscription.end()),
            Err(error) => Ended {
                what: format!("notification stream failed: {error}"),
                by_the_server: false,
            },
        };
        backoff = backoff_before_reopen(backoff, opened.elapsed());
        let Some(reopened) = reopen(&entry, &stop, &mut backoff, &mut announced, &ended).await
        else {
            return;
        };
        subscription = reopened;
        opened = tokio::time::Instant::now();
    }
}

/// Whether a stream the entry's connection carried can be opened again on it: the connection is
/// still the entry's, still open, and still of the era that has streams.
async fn stream_can_be_reopened(entry: &ServerEntry) -> bool {
    is_modern(entry).await
        && entry
            .require_connected()
            .await
            .is_ok_and(|peer| !peer.is_transport_closed())
}

/// Another stream for the set as it now stands, opened after `backoff` for as long as the
/// connection lives and this pump is still the entry's; `backoff` doubles with every attempt,
/// whether it opens a stream or not. `None` when the connection is gone, whose successor opens
/// its own stream on adoption, or a later stream has its own pump.
///
/// The wait comes before the first look at the connection: a stream that ended with its
/// connection is told apart from one the server ended only once the transport has had a moment
/// to close behind it. An end and a refusal are each said once per cause, as a connect failure
/// is: the first end of a kind, the first refusal and a changed one are warnings, and the repeats
/// are not, so a proxy that cuts every stream at its idle timeout is reported once; the stream
/// opening again after a refusal is news. `announced` is the last end warned about.
async fn reopen(
    entry: &Arc<ServerEntry>,
    stop: &CancellationToken,
    backoff: &mut Duration,
    announced: &mut Option<String>,
    ended: &Ended,
) -> Option<Subscription> {
    let server_name = entry.server_name.as_str();
    let mut last_failure: Option<String> = None;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return None,
            _ = tokio::time::sleep(*backoff) => {}
        }
        *backoff = next_backoff(*backoff);
        if !stream_can_be_reopened(entry).await {
            tracing::debug!(
                "MCP server '{server_name}' {what}; the next connection opens another stream",
                what = ended.what
            );
            return None;
        }
        if last_failure.is_none() {
            if ended.by_the_server || announced.as_deref() == Some(ended.what.as_str()) {
                tracing::debug!(
                    "MCP server '{server_name}' {what}; opening another stream",
                    what = ended.what
                );
            } else {
                tracing::warn!(
                    "MCP server '{server_name}' {what}; opening another stream",
                    what = ended.what
                );
                *announced = Some(ended.what.clone());
            }
        }
        // Under the pump lock, as a re-issue is: a stream opened for a newer set cancels this
        // pump's token under that lock, so a pump whose token is live here is still the entry's,
        // and the stream it opens is the one the entry drains.
        let pump = entry.subscriptions.pump.lock().await;
        if stop.is_cancelled() {
            return None;
        }
        let opened = open_stream(entry, &CancellationToken::new(), Mending::Reconnect).await;
        drop(pump);
        match opened {
            Ok(subscription) => {
                if last_failure.is_some() {
                    tracing::info!("MCP server '{server_name}' notification stream is open again");
                }
                return Some(subscription);
            }
            Err(error) => {
                let failure = error.to_string();
                if last_failure.as_deref() == Some(failure.as_str()) {
                    tracing::debug!(
                        "MCP server '{server_name}' notification stream still not open: {failure}"
                    );
                } else {
                    tracing::warn!(
                        "failed to open another notification stream to MCP server \
                         '{server_name}': {failure}"
                    );
                }
                last_failure = Some(failure);
            }
        }
    }
}

async fn dispatch(entry: Arc<ServerEntry>, notification: ServerNotification) {
    match notification {
        ServerNotification::ToolListChangedNotification(_) => {
            handler::refresh_tools_after_list_changed(&entry.server_name, &entry.client_context)
                .await;
        }
        ServerNotification::ResourceUpdatedNotification(updated) => {
            handler::record_resource_update(
                &entry.server_name,
                &entry.client_context,
                &updated.params.uri,
            );
        }
        ServerNotification::ResourceListChangedNotification(_) => {
            tracing::debug!(
                "MCP server '{server_name}' sent resources/list_changed",
                server_name = entry.server_name
            );
        }
        ServerNotification::PromptListChangedNotification(_) => {
            tracing::debug!(
                "MCP server '{server_name}' sent prompts/list_changed",
                server_name = entry.server_name
            );
        }
        other => {
            tracing::debug!(
                "MCP server '{server_name}' sent {other:?} on its notification stream; ignored",
                server_name = entry.server_name
            );
        }
    }
}

// `resources/subscribe` and `resources/unsubscribe` are the mechanism of the era before
// `subscriptions/listen`, and a connection of that era has no other: rmcp deprecates the pair in
// favor of `Peer::listen`, which a legacy server never negotiated.
#[allow(
    deprecated,
    reason = "the one mechanism a legacy connection has; see above"
)]
async fn legacy_subscribe(
    entry: &Arc<ServerEntry>,
    uri: &str,
    cancellation: &CancellationToken,
    mending: Mending,
) -> Result<()> {
    bounded(entry, "resources/subscribe", cancellation, async {
        let subscribe = |peer: rmcp::Peer<rmcp::RoleClient>| async move {
            peer.subscribe(SubscribeRequestParams::new(uri.to_string()))
                .await
        };
        let subscribed = match mending {
            Mending::Reconnect => entry.on_a_connection(cancellation, subscribe).await?,
            Mending::Never => {
                let connection = entry.live_connection().await?;
                subscribe(connection.peer.clone()).await
            }
        };
        subscribed.map_err(|error| MekaError::McpConnection {
            server_name: entry.server_name.clone(),
            message: format!("failed to subscribe to '{uri}': {error}"),
        })
    })
    .await
}

#[allow(
    deprecated,
    reason = "the one mechanism a legacy connection has; see `legacy_subscribe`"
)]
async fn legacy_unsubscribe(
    entry: &Arc<ServerEntry>,
    uri: &str,
    cancellation: &CancellationToken,
    mending: Mending,
) -> Result<()> {
    bounded(entry, "resources/unsubscribe", cancellation, async {
        let unsubscribe = |peer: rmcp::Peer<rmcp::RoleClient>| async move {
            peer.unsubscribe(UnsubscribeRequestParams::new(uri.to_string()))
                .await
        };
        let unsubscribed = match mending {
            Mending::Reconnect => entry.on_a_connection(cancellation, unsubscribe).await?,
            Mending::Never => {
                let connection = entry.live_connection().await?;
                unsubscribe(connection.peer.clone()).await
            }
        };
        unsubscribed.map_err(|error| MekaError::McpConnection {
            server_name: entry.server_name.clone(),
            message: format!("failed to unsubscribe from '{uri}': {error}"),
        })
    })
    .await
}

#[cfg(test)]
mod tests;
