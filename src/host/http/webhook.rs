//! Outbound webhooks for `meka serve`.
//!
//! Everything else in the HTTP API answers a question a client asked. This is the one direction
//! that has to work when nobody is asking: a schedule fires at 3am and a background task
//! finishes twenty minutes after the turn that started it, and without a push the only trace either
//! leaves is rows in SQLite that something has to poll to discover.
//!
//! Two decisions shape the whole module.
//!
//! **Payloads carry identifiers and metadata, never message content.** A webhook endpoint is a URL
//! in a config file: it can be mistyped, it can outlive the service that owned it, and it is
//! reachable by anything that learns it. So a delivery says *what happened to which session*, and
//! the client fetches the conversation with its own bearer token over the API it already trusts. A
//! compromised endpoint learns that a session was active, not what was said in it.
//!
//! **Delivery never blocks the work that triggered it.** Each send is a detached task with bounded
//! retries. A webhook receiver that hangs must not wedge the scheduler behind it, because the next
//! schedule is someone else's.

use std::{sync::Arc, time::Duration};

use hmac::{Hmac, KeyInit, Mac};
use serde::Serialize;
use sha2::Sha256;
use uuid::Uuid;

use crate::host::http::config::ResolvedWebhook;

/// The events a webhook can subscribe to.
///
/// Deliberately short, and every one of them is something no client is necessarily waiting on. A
/// turn a client submitted itself already has a response and an SSE stream; `turn.finished` is here
/// for the *other* consumers of a shared session, and for turns the server started on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WebhookEvent {
    TurnFinished,
    TurnFailed,
    TaskFinished,
    ScheduleFired,
    /// The model was shown an inbox item: a request carrying its text was accepted.
    InboxDelivered,
    /// A turn on inbox items failed in a way waiting can change, and they wait for the next.
    InboxDeferred,
    /// An inbox item was given up on, and withdrawn.
    InboxFailed,
}

impl WebhookEvent {
    /// Every event name, for config validation. Kept sorted so the error text listing them is
    /// stable.
    pub(crate) const ALL: &'static [&'static str] = &[
        "inbox.deferred",
        "inbox.delivered",
        "inbox.failed",
        "schedule.fired",
        "task.finished",
        "turn.failed",
        "turn.finished",
    ];

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::TurnFinished => "turn.finished",
            Self::TurnFailed => "turn.failed",
            Self::TaskFinished => "task.finished",
            Self::ScheduleFired => "schedule.fired",
            Self::InboxDelivered => "inbox.delivered",
            Self::InboxDeferred => "inbox.deferred",
            Self::InboxFailed => "inbox.failed",
        }
    }
}

/// When a claimed outcome's announcement is tried: at once, then twice more as a busy store clears.
pub(crate) const ANNOUNCE_RETRY_DELAYS: [std::time::Duration; 3] = [
    std::time::Duration::ZERO,
    std::time::Duration::from_millis(250),
    std::time::Duration::from_secs(1),
];

/// Whether subscribers were told, so a caller knows if it may go on to deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Announced {
    /// Nothing was owed.
    Nothing,
    /// Everything owed was told.
    Told,
    /// The stamp failed, so the batch must be left for the next sweep rather than delivered.
    Failed,
}

impl Announced {
    /// Whether the caller may go on to stamp these delivered.
    pub(crate) fn may_deliver(self) -> bool {
        !matches!(self, Self::Failed)
    }
}

/// One delivery's body. Flattened into the JSON object alongside the event-specific `data`.
#[derive(Debug, Serialize)]
struct DeliveryBody<'a> {
    /// Unique per delivery attempt series, so a receiver can deduplicate retries.
    delivery_id: &'a str,
    event: &'a str,
    /// RFC 3339. Also signed, so a replayed body cannot be passed off as current.
    timestamp: &'a str,
    #[serde(flatten)]
    data: serde_json::Value,
}

/// Dispatches deliveries to every configured endpoint that subscribed to the event.
///
/// Cheap to clone and to call: [`Self::send`] returns as soon as the tasks are spawned, and does
/// nothing at all when no endpoint wants the event.
#[derive(Clone)]
pub(crate) struct WebhookDispatcher {
    endpoints: Arc<Vec<ResolvedWebhook>>,
    /// `None` when no endpoint is configured, or when the client could not be built.
    ///
    /// An `Option` rather than an eagerly-unwrapped client: `reqwest::Client::new()` panics on a
    /// TLS-init failure, so `build().unwrap_or_default()` would swap one panic for another. A
    /// server that cannot build an HTTP client should still start and serve every other endpoint;
    /// webhooks are the thing that degrades.
    client: Option<reqwest::Client>,
}

impl WebhookDispatcher {
    pub(crate) fn new(endpoints: Vec<ResolvedWebhook>) -> Self {
        // One client for the process: it pools connections, which matters for a receiver being hit
        // once per schedule. Built only when something is configured, so the common
        // no-webhooks deployment pays nothing.
        let client = if endpoints.is_empty() {
            None
        } else {
            match reqwest::Client::builder()
                .user_agent(concat!("meka/", env!("CARGO_PKG_VERSION")))
                .build()
            {
                Ok(client) => Some(client),
                Err(error) => {
                    tracing::warn!(
                        "failed to build the webhook HTTP client; deliveries are disabled: {error}"
                    );
                    None
                }
            }
        };
        Self {
            endpoints: Arc::new(endpoints),
            client,
        }
    }

    /// Stamp a batch of finished tasks announced and tell subscribers, at most once each.
    ///
    /// The two consumers of the undelivered pool both call this, because an outcome must be
    /// announced whichever one takes it: the poller sweeps everything terminal, and a user turn can
    /// claim an outcome inside the same tick the poller would have swept it. Stamped before the
    /// send, so a task is announced once even if the process dies mid-batch; the send is detached
    /// anyway and reports its own failures.
    ///
    /// Nothing here waits on a delivery turn. The fact a task finished is the news, and it should
    /// not wait on a model call that may itself fail, nor on a session ever being live again.
    pub(crate) async fn announce_finished_tasks(
        &self,
        store: &meka_store::background::BackgroundStore,
        tasks: &[meka_base::task::BackgroundTask],
    ) -> Announced {
        let unannounced: Vec<&meka_base::task::BackgroundTask> = tasks
            .iter()
            .filter(|task| task.announced_at.is_none())
            .collect();
        if unannounced.is_empty() {
            return Announced::Nothing;
        }
        let ids: Vec<String> = unannounced.iter().map(|task| task.id.clone()).collect();
        let claimed = match store.mark_background_tasks_announced(&ids).await {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::warn!("failed to stamp background outcomes as announced: {error}");
                // The caller has to hold the batch. Delivering it anyway would stamp
                // `delivered_at`, and the announce pool requires that to be NULL, so one
                // `SQLITE_BUSY`, an ordinary thing with two Meka processes on a store, would cost
                // the webhook permanently. The delivered claim fails the same way.
                return Announced::Failed;
            }
        };
        // Sent for what the stamp actually won, not for the snapshot it was chosen from. Filtered
        // in place rather than through `only_what_was_won`, which owns its input: these are
        // borrowed rows and cloning them to drop them again would be the only difference. Both
        // callers read `announced_at IS NULL` before either writes, so sending off the snapshot
        // delivers the same event twice; the `WHERE` clause is the arbiter and this is where its
        // answer is honored. The delivered claim is filtered the same way at its three sites.
        for task in unannounced
            .into_iter()
            .filter(|task| claimed.contains(&task.id))
        {
            self.send(
                WebhookEvent::TaskFinished,
                // No `label`. It is the tool's primary argument, which for `shell_execute` is
                // the shell command line -- the highest-entropy field in the system and the one
                // most likely to carry a credential someone pasted into a `curl`. A subscriber
                // that wants it reads `GET /v1/tasks` with its own token, which is
                // the whole reason deliveries carry identifiers rather than content.
                serde_json::json!({
                    "task_id": task.id,
                    "session_id": task.session_id,
                    "tool": task.tool,
                    "status": task.status.name(),
                }),
            );
        }
        Announced::Told
    }

    /// [`Self::announce_finished_tasks`] for outcomes a turn has claimed, tried again past a stamp
    /// that fails. The claim stamped them delivered, which takes them out of the pool the poller
    /// announces from, so nothing else would announce them: one `SQLITE_BUSY` from another
    /// process's write would cost the webhook for good.
    pub(crate) async fn announce_claimed_tasks(
        &self,
        store: &meka_store::background::BackgroundStore,
        tasks: &[meka_base::task::BackgroundTask],
    ) {
        for delay in ANNOUNCE_RETRY_DELAYS {
            tokio::time::sleep(delay).await;
            if self
                .announce_finished_tasks(store, tasks)
                .await
                .may_deliver()
            {
                return;
            }
        }
        tracing::warn!(
            "failed to announce {count} claimed background outcome(s); their `task.finished` \
             webhooks are not sent",
            count = tasks.len()
        );
    }

    /// Queue `event` for delivery to every endpoint subscribed to it.
    ///
    /// `data` becomes the event-specific part of the body. Returns immediately; failures are
    /// reported through `tracing` because there is nobody on this side of the call to return them
    /// to.
    ///
    /// The body's `timestamp` is when the *event* happened, taken once here, so every endpoint sees
    /// the same value and a retry does not appear to be a later event. The `X-Meka-Timestamp`
    /// header is when *this attempt* was sent and is re-stamped per retry, because that is what a
    /// receiver checks against its replay window: a retry carrying the original time is rejected as
    /// stale by exactly the check the header exists for. The two therefore differ on a retry, on
    /// purpose, and the signature covers the header's.
    pub(crate) fn send(&self, event: WebhookEvent, data: serde_json::Value) {
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let timestamp = chrono::Utc::now().to_rfc3339();
        for endpoint in self.endpoints.iter() {
            if !endpoint.events.iter().any(|name| name == event.as_str()) {
                continue;
            }
            let delivery_id = Uuid::new_v4().to_string();
            let body = DeliveryBody {
                delivery_id: &delivery_id,
                event: event.as_str(),
                timestamp: &timestamp,
                data: data.clone(),
            };
            let payload = match serde_json::to_vec(&body) {
                Ok(payload) => payload,
                Err(error) => {
                    tracing::warn!("failed to serialize webhook payload: {error}");
                    continue;
                }
            };
            let task = DeliveryTask {
                client: client.clone(),
                url: endpoint.url.clone(),
                secret: endpoint.secret.clone(),
                timeout: endpoint.timeout,
                max_retries: endpoint.max_retries,
                event: event.as_str(),
                delivery_id,
                payload,
            };
            tokio::spawn(task.run());
        }
    }
}

struct DeliveryTask {
    client: reqwest::Client,
    url: String,
    secret: Option<String>,
    timeout: Duration,
    max_retries: u32,
    event: &'static str,
    delivery_id: String,
    payload: Vec<u8>,
}

/// The wait before retry `attempt` (counting from 1): 1s, 2s, 4s, capped at 30s.
///
/// Same shape as the MCP reconnect backoff, but the exponent is clamped before the shift rather
/// than after: `max_retries` comes from config, and `1u64 << 64` is a panic in debug and a silently
/// wrapped shift in release. Clamping at 5 is free because the result is capped at 30 anyway.
fn backoff_delay(attempt: u32) -> Duration {
    let exponent = attempt.saturating_sub(1).min(5);
    Duration::from_secs(std::cmp::min(30, 1u64 << exponent))
}

impl DeliveryTask {
    async fn run(self) {
        // Attempt 0 plus `max_retries` retries.
        for attempt in 0..=self.max_retries {
            if attempt > 0 {
                tokio::time::sleep(backoff_delay(attempt)).await;
            }
            // Stamped and signed per attempt, not once. Receivers reject a signature whose
            // timestamp is outside a replay window (the convention this header exists for), and the
            // backoff can put the last retry minutes past the first: the delivery was then rejected
            // as a replay of itself, which reads at the receiver as an attack rather than a retry.
            // The delivery id stays constant, which is what a receiver deduplicates on.
            let timestamp = chrono::Utc::now().to_rfc3339();
            let signature = self
                .secret
                .as_deref()
                .map(|secret| sign(secret, &timestamp, &self.payload));

            let mut request = self
                .client
                .post(&self.url)
                .timeout(self.timeout)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header("X-Meka-Event", self.event)
                .header("X-Meka-Delivery", &self.delivery_id)
                .header("X-Meka-Timestamp", &timestamp)
                .body(self.payload.clone());
            if let Some(signature) = &signature {
                request = request.header("X-Meka-Signature", signature);
            }

            match request.send().await {
                Ok(response) if response.status().is_success() => {
                    tracing::debug!(
                        "webhook {event} delivered to {url} (attempt {attempt})",
                        event = self.event,
                        url = self.url,
                        attempt = attempt + 1
                    );
                    return;
                }
                Ok(response) => {
                    let status = response.status();
                    // 4xx is the receiver saying the request itself is wrong, which retrying
                    // cannot fix; 5xx and transport errors are worth another go.
                    //
                    // 429 and 408 are the exceptions: both say "not now" rather than "not ever",
                    // and they are what a receiver returns for precisely the traffic shape this
                    // module produces. Several schedules sharing a cron minute deliver as a burst,
                    // and dropping a rate-limited delivery would lose the 9am report to the one
                    // thing the receiver was explicitly asking Meka to wait out.
                    let retryable = matches!(
                        status,
                        reqwest::StatusCode::TOO_MANY_REQUESTS
                            | reqwest::StatusCode::REQUEST_TIMEOUT
                    );
                    if status.is_client_error() && !retryable {
                        // Scheme + host, not the URL. `warn` is the default level, so this is the
                        // line that ends up pasted into an issue tracker -- and for a Slack- or
                        // Discord-style endpoint the path *is* the credential. Same rule the
                        // config-load warning follows; the full URL stays at `info`.
                        tracing::warn!(
                            "webhook {event} rejected by {host} with {status}; not retrying",
                            event = self.event,
                            host = crate::host::http::config::webhook_host(&self.url),
                        );
                        return;
                    }
                    tracing::debug!(
                        "webhook {event} to {url} returned {status} (attempt {attempt})",
                        event = self.event,
                        url = self.url,
                        attempt = attempt + 1
                    );
                }
                Err(error) => {
                    tracing::debug!(
                        "webhook {event} to {url} failed (attempt {attempt}): {error}",
                        event = self.event,
                        url = self.url,
                        attempt = attempt + 1,
                    );
                }
            }
        }
        // Said once, at `warn`, after everything has been tried: an endpoint that is down is a
        // configuration problem the operator needs to see, and the per-attempt lines above are
        // `debug` precisely so this one is not buried.
        // Scheme + host for the same reason as the rejection line above: this fires exactly when
        // an endpoint is down, which is exactly when the log gets shared.
        tracing::warn!(
            "webhook {event} to {host} failed after {attempts} attempt(s); giving up",
            event = self.event,
            host = crate::host::http::config::webhook_host(&self.url),
            attempts = self.max_retries + 1
        );
    }
}

/// `sha256=<hex>` over `<timestamp>.<body>`, keyed with the endpoint's secret.
///
/// The timestamp is inside the signed material, not merely alongside it. Signing the body alone
/// would let anyone who captured one delivery replay it forever with a valid signature; with the
/// timestamp signed, a receiver that rejects old timestamps closes that window, and cannot be
/// tricked by rewriting the header.
pub(crate) fn sign(secret: &str, timestamp: &str, payload: &[u8]) -> String {
    #[allow(
        clippy::expect_used,
        reason = "HMAC derives its block from a key of any length, so `InvalidLength` cannot occur"
    )]
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts keys of any length");
    mac.update(timestamp.as_bytes());
    mac.update(b".");
    mac.update(payload);
    let digest = mac.finalize().into_bytes();
    let mut out = String::with_capacity(7 + digest.len() * 2);
    out.push_str("sha256=");
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests;
