//! Stripe-style `Idempotency-Key` cache for the `POST /turns` answers there is an envelope to
//! replay: a held JSON turn's response, and a detached request's `202` in either encoding. A held
//! stream has none, and its key is not looked up.
//!
//! Key scope: `(token_id, scope, key)`, `scope` being what the request acts on. Tokens get
//! independent dedup namespaces. Body mismatch on
//! replay returns 409. Entries expire after 24 h and are pruned in the background.
//!
//! Concurrency: a per-key slot state machine (`Pending` → `Completed`) ensures only one
//! request executes; concurrent same-keyed requests see 409. Drop without commit clears the
//! `Pending` marker so retries aren't blocked.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::http::{HeaderMap, StatusCode};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use crate::errors::{ErrorKind, ProblemDetail};

/// How long a completed entry replays: Stripe's documented guarantee, which is the contract a
/// retrying client was written against.
const STANDARD_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// The grace after a ticket is gone without committing or rolling back, which only a process that
/// lost its runtime mid-drop can leave. While the ticket lives the slot does not expire, so this
/// bounds nothing about how long a turn may run.
const PENDING_TTL: Duration = Duration::from_secs(10 * 60);
/// How often expired entries are swept: short enough that they do not sit forever, long enough that
/// the lock contention is negligible.
const PRUNE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Covers any realistic retry pattern: Stripe-style clients re-use keys for hours, and a thousand
/// unique keys in a day is already an aggressive cadence.
const MAX_ENTRIES_PER_TOKEN: usize = 1000;
/// Room for a normal retry window of full transcripts, far below what a thousand large envelopes
/// would have held.
const MAX_BYTES_PER_TOKEN: usize = 64 * meka_base::text::MIB;

/// Cached envelope for a single completed request. The body is stored as JSON bytes so it can
/// be re-served byte-identical regardless of which serde-derived shape produced it.
#[derive(Debug, Clone)]
pub(crate) struct CachedResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
    /// The `Location` the answer named its resource by, a detached turn's, which its replay names
    /// again.
    pub(crate) location: Option<String>,
    /// Hash of the original request body, for body-mismatch detection on replays.
    pub(crate) body_hash: [u8; 32],
    pub(crate) stored_at: Instant,
}

impl CachedResponse {
    pub(crate) fn is_expired(&self, ttl: Duration) -> bool {
        self.stored_at.elapsed() > ttl
    }
}

/// Slot state for a single `(token_id, scope, key)` entry. Distinguishes "first request is running"
/// from "first request finished" so concurrent same-key requests can be rejected cleanly.
#[derive(Debug, Clone)]
enum Slot {
    /// First request observed this key; the request holds an [`IdempotencyTicket`] that will
    /// either commit (→ `Cached`) or be dropped (→ entry removed). Carries the request's body
    /// hash so a same-key-different-body racing request can be told `409 Conflict` before its
    /// turn would even start.
    Pending {
        body_hash: [u8; 32],
        stored_at: Instant,
        /// Held strongly by the ticket. While it is, the request is running and the slot is not
        /// expired whatever the clock says: a fixed grace shorter than a real turn makes the retry
        /// of a long turn a `Miss`, and the client gets `turn-in-flight` in place of the
        /// idempotency answer it is owed.
        alive: std::sync::Weak<()>,
    },
    /// First request committed its response. Subsequent same-key + same-body requests get
    /// `Hit`; same-key + different-body requests get `Conflict`.
    Cached(CachedResponse),
}

impl Slot {
    fn is_expired(&self, ttl: Duration, pending_ttl: Duration) -> bool {
        match self {
            Slot::Pending {
                stored_at, alive, ..
            } => alive.strong_count() == 0 && stored_at.elapsed() > pending_ttl,
            Slot::Cached(entry) => entry.is_expired(ttl),
        }
    }
}

/// What identifies one idempotent request: the token that sent it, what it acts on, and the
/// client's key. Named because it appears in five signatures and reads as three anonymous strings
/// otherwise.
type CacheKey = (String, String, String);

/// Process-wide idempotency cache. The key is `(token_id, scope, idempotency_key)`; the value is a
/// `Slot` describing whether the first request is pending or completed.
///
/// `scope` is what the request acts on, which for a turn is the session id (empty when the turn
/// creates one). Without it, one client reusing an `Idempotency-Key` across two sessions -- the
/// natural thing to do when the key identifies *the client's* unit of work -- would get the first
/// session's transcript back for the second session, and the second turn would never run.
///
/// `RwLock` over `Mutex` so read-only diagnostic queries can take a shared lock without
/// blocking writers.
#[derive(Clone)]
pub(crate) struct IdempotencyCache {
    inner: Arc<RwLock<HashMap<CacheKey, Slot>>>,
    /// TTL for `Cached` entries, Stripe's documented 24h.
    ttl: Duration,
    /// The grace of a `Pending` entry whose ticket is gone without committing or rolling back,
    /// after which the pruner sweeps it so a retry can proceed. A live ticket's slot is kept by
    /// its `alive` reference however long its request runs, as `PENDING_TTL` says.
    pending_ttl: Duration,
    /// Soft cap on the number of cached entries per `token_id`. When a token's entry count
    /// reaches the cap, the oldest `Cached` entry is evicted to make room for the new
    /// `Pending`. `Pending` entries are never evicted mid-flight: they're a contract with
    /// the in-flight ticket holder.
    ///
    /// Bounds the DoS surface from a malicious client sending many unique keys: the worst
    /// case is `max_entries_per_token` × (token count) cached entries plus in-flight
    /// `Pending`s. The full cap is per-token rather than global so a single misbehaving
    /// token can't push other tokens' entries out of the cache.
    max_entries_per_token: usize,
    /// Ceiling on the bytes one token's cached envelopes may occupy. The entry count alone does
    /// not bound memory: an envelope is a whole turn response, so a thousand of them at a few
    /// megabytes each is gigabytes held for the 24-hour TTL. When a commit would take a token
    /// past this, its oldest cached envelopes are dropped until it fits; a single envelope
    /// larger than the budget is not cached at all, and its retry re-executes, which is the
    /// correct outcome for a response nobody can afford to keep.
    max_bytes_per_token: usize,
}

impl IdempotencyCache {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
            ttl,
            pending_ttl: PENDING_TTL,
            max_entries_per_token: MAX_ENTRIES_PER_TOKEN,
            max_bytes_per_token: MAX_BYTES_PER_TOKEN,
        }
    }

    /// A cache whose completed entries live for [`STANDARD_TTL`].
    pub(crate) fn standard() -> Self {
        Self::new(STANDARD_TTL)
    }

    /// Atomically look up the slot for `(token_id, scope, key)` and, if absent, reserve it by
    /// inserting a `Pending` marker. The returned `LookupOutcome` reflects what the caller
    /// should do:
    ///
    /// - `Hit(envelope)`: a previous request with the same key + same body completed; replay.
    /// - `Conflict`: a previous request with the same key but a different body completed (or is
    ///   pending). Return 409 `idempotency-conflict`.
    /// - `InFlight`: another request with the same key + same body is currently running. Return 409
    ///   `idempotency-conflict` (with a different `detail` message). Clients can retry after a
    ///   brief delay.
    /// - `Miss(ticket)`: no prior request; the caller now owns the slot via the ticket. Must call
    ///   `ticket.commit(...)` on completion to upgrade the slot to `Cached`; drop without commit
    ///   removes the `Pending` entry so retries aren't blocked forever.
    pub(crate) async fn lookup_and_mark(
        &self,
        token_id: &str,
        scope: &str,
        key: &str,
        body_hash: &[u8; 32],
    ) -> LookupOutcome {
        let composite_key = (token_id.to_string(), scope.to_string(), key.to_string());
        let mut inner = self.inner.write().await;
        // Take the slot (if any) for in-place inspection.
        match inner.get(&composite_key) {
            Some(slot) if slot.is_expired(self.ttl, self.pending_ttl) => {
                // Expired: fall through and treat as absent.
                inner.remove(&composite_key);
            }
            Some(Slot::Cached(entry)) => {
                if &entry.body_hash != body_hash {
                    return LookupOutcome::Conflict;
                }
                return LookupOutcome::Hit(entry.clone());
            }
            Some(Slot::Pending {
                body_hash: pending_hash,
                ..
            }) => {
                if pending_hash != body_hash {
                    return LookupOutcome::Conflict;
                }
                return LookupOutcome::InFlight;
            }
            None => {}
        }
        // Enforce per-token cap: evict the oldest `Cached` to make room. `Pending` entries are
        // never evicted: they're owed to the in-flight ticket holder. The common path (under
        // the cap) only counts; the scan-and-evict pass runs solely when the cap is hit.
        let token_count = inner.keys().filter(|(tid, ..)| tid == token_id).count();
        if token_count >= self.max_entries_per_token {
            let victim = inner
                .iter()
                .filter_map(|(key, slot)| match slot {
                    Slot::Cached(entry) if key.0 == token_id => Some((entry.stored_at, key)),
                    _ => None,
                })
                .min_by_key(|(stored_at, _)| *stored_at)
                .map(|(_, key)| key.clone());
            match victim {
                Some(victim) => {
                    inner.remove(&victim);
                }
                None => {
                    // All `max_entries_per_token` slots are `Pending`. Refuse the new key:
                    // evicting one would break a still-in-flight entry's contract. Surface as a
                    // 429 back-pressure signal so the client slows its unique-key cadence.
                    return LookupOutcome::CapExceeded;
                }
            }
        }
        // Reserve the slot and hand the caller a ticket.
        let alive = Arc::new(());
        inner.insert(composite_key.clone(), Slot::Pending {
            body_hash: *body_hash,
            stored_at: Instant::now(),
            alive: Arc::downgrade(&alive),
        });
        drop(inner);
        LookupOutcome::Miss(IdempotencyTicket {
            cache: self.clone(),
            key: composite_key,
            body_hash: *body_hash,
            committed: false,
            _alive: alive,
        })
    }

    /// Replace the `Pending` slot at `key` with a `Cached` envelope. Called by
    /// `IdempotencyTicket::commit`. Not public: callers acquire a ticket via `lookup_and_mark`.
    async fn commit(
        &self,
        key: CacheKey,
        body_hash: [u8; 32],
        status: u16,
        body: Vec<u8>,
        location: Option<String>,
    ) {
        let mut inner = self.inner.write().await;
        if body.len() > self.max_bytes_per_token {
            tracing::debug!(
                "idempotency envelope of {bytes} bytes exceeds the {budget} byte per-token \
                 budget; not caching it, so a retry re-executes",
                bytes = body.len(),
                budget = self.max_bytes_per_token
            );
            inner.remove(&key);
            return;
        }

        // Make room before inserting, oldest first. Only `Cached` entries are evictable: a
        // `Pending` is a contract with an in-flight ticket holder.
        let token_id = key.0.clone();
        let mut used: usize = inner
            .iter()
            .filter(|(other, _)| other.0 == token_id)
            .filter_map(|(_, slot)| match slot {
                Slot::Cached(entry) => Some(entry.body.len()),
                Slot::Pending { .. } => None,
            })
            .sum();
        while used + body.len() > self.max_bytes_per_token {
            let oldest = inner
                .iter()
                .filter(|(other, _)| other.0 == token_id && **other != key)
                .filter_map(|(other, slot)| match slot {
                    Slot::Cached(entry) => Some((entry.stored_at, other.clone(), entry.body.len())),
                    Slot::Pending { .. } => None,
                })
                .min_by_key(|(stored_at, ..)| *stored_at);
            match oldest {
                Some((_, victim, freed)) => {
                    inner.remove(&victim);
                    used = used.saturating_sub(freed);
                }
                // Nothing left to evict, which means this token holds only pending entries.
                None => break,
            }
        }

        inner.insert(
            key,
            Slot::Cached(CachedResponse {
                status,
                body,
                location,
                body_hash,
                stored_at: Instant::now(),
            }),
        );
    }

    /// Remove the `Pending` slot at `key` without recording a cached envelope. Called by
    /// `IdempotencyTicket::drop` when the ticket's holder ended without committing: the request
    /// was refused, its outcome is one a retry should run again, or its client hung up before its
    /// turn was started. Removing the entry lets retries proceed.
    async fn rollback(&self, key: CacheKey) {
        let mut inner = self.inner.write().await;
        if let Some(Slot::Pending { .. }) = inner.get(&key) {
            inner.remove(&key);
        }
    }

    /// Background pruning task that removes expired entries periodically. Spawned at server
    /// startup; cancel by aborting the returned handle.
    pub(crate) fn spawn_pruner(&self) -> tokio::task::JoinHandle<()> {
        let inner = self.inner.clone();
        let ttl = self.ttl;
        let pending_ttl = self.pending_ttl;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(PRUNE_INTERVAL);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                // Supervised like the other resident loops. A panic here is unlikely -- the body is
                // a `retain` over owned data -- but the consequence is the same shape as the
                // others: the task dies, nothing joins it, and the cache grows without bound for
                // the life of the process with no symptom until the memory shows.
                let prune = std::panic::AssertUnwindSafe(async {
                    let mut guard = inner.write().await;
                    let before = guard.len();
                    guard.retain(|_, slot| !slot.is_expired(ttl, pending_ttl));
                    before.saturating_sub(guard.len())
                });
                match futures::FutureExt::catch_unwind(prune).await {
                    Ok(pruned) if pruned > 0 => {
                        tracing::debug!("idempotency cache: pruned {pruned} expired entries");
                    }
                    Ok(_) => {}
                    Err(panic) => tracing::warn!(
                        "idempotency cache prune panicked ({panic}); continuing",
                        panic = meka_base::error::panic_message(&*panic)
                    ),
                }
            }
        })
    }
}

/// RAII guard handed to the first caller that observes a miss for a given `(token_id, scope, key)`.
/// The slot is held in `Pending` state for as long as the ticket is alive; calling
/// `commit(status, body)` upgrades to `Cached`. Dropping without committing removes the
/// `Pending` entry so retries are unblocked.
///
/// `commit` is async; `Drop` cannot await, so the rollback is a task of its own, spawned as the
/// ticket drops, which takes the `Pending` slot out once the runtime runs it: a same-key request
/// that lands before then is answered in flight, as one racing the request itself is.
pub(crate) struct IdempotencyTicket {
    cache: IdempotencyCache,
    key: CacheKey,
    body_hash: [u8; 32],
    committed: bool,
    /// Keeps the `Pending` slot current for as long as the request runs.
    _alive: Arc<()>,
}

impl std::fmt::Debug for IdempotencyTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdempotencyTicket")
            .field("token", &self.key.0)
            .field("key", &self.key.1)
            .field("committed", &self.committed)
            .finish()
    }
}

impl IdempotencyTicket {
    /// Replace the reserved `Pending` slot with a `Cached` envelope, the answer's `status`, `body`
    /// and the `location` it named its resource by. Marks the ticket committed so `Drop` skips the
    /// rollback.
    pub(crate) async fn commit(mut self, status: u16, body: Vec<u8>, location: Option<String>) {
        self.cache
            .commit(self.key.clone(), self.body_hash, status, body, location)
            .await;
        self.committed = true;
    }
}

impl Drop for IdempotencyTicket {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // `tokio::spawn` panics if no runtime is bound (e.g. during shutdown). Guard with
        // `Handle::try_current` so a ticket dropped at exit-time doesn't crash the process.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::debug!(
                "idempotency ticket dropped without a tokio runtime; skipping rollback (likely shutdown)"
            );
            return;
        };
        let cache = self.cache.clone();
        let key = self.key.clone();
        handle.spawn(async move {
            cache.rollback(key).await;
        });
    }
}

#[derive(Debug)]
pub(crate) enum LookupOutcome {
    Hit(CachedResponse),
    Conflict,
    InFlight,
    Miss(IdempotencyTicket),
    /// Per-token entry cap reached and only `Pending` slots are available to evict. Surface to
    /// the client as 429 `idempotency` (cache capacity) with a `Retry-After` hint; they should
    /// slow down the unique-key cadence.
    CapExceeded,
}

/// The request's `Idempotency-Key`, trimmed, or none when it sent no such header: the one rule
/// every route that takes a key reads it by. A key that is not visible ASCII, is blank, or runs
/// past 255 bytes is a 422 `invalid-body`, as a body that does not parse is.
pub(crate) fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, ProblemDetail> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let refused = |detail: &str| {
        ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            detail,
        )
    };
    let key = value
        .to_str()
        .map_err(|_| refused("Idempotency-Key header must be ASCII"))?
        .trim();
    if key.is_empty() {
        return Err(refused("Idempotency-Key header must not be empty"));
    }
    if key.len() > 255 {
        return Err(refused(
            "Idempotency-Key header is too long (max 255 chars)",
        ));
    }
    Ok(Some(key.to_string()))
}

/// Compute the body hash used as the cache's tamper-detection signal. SHA-256 over the raw
/// request bytes: clients that re-send byte-identical bodies get a hit, anything else gets
/// a conflict.
pub(crate) fn hash_body(body: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(body);
    hasher.finalize().into()
}

#[cfg(test)]
mod tests;
