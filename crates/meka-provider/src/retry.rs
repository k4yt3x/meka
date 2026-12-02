//! Backoff policy for [`meka_base::error::MekaError::RetryableProvider`]. Pure, provider-agnostic:
//! no knowledge of streaming vs. non-streaming, no I/O. Callers (`agent.rs`) own the retry loop and
//! the decision of *whether* a given failure is safe to retry (e.g. no user-visible content shown
//! yet); this module only answers *how long to wait* before the next attempt.

use std::time::Duration;

/// Maximum number of retries after the initial attempt (so `MAX_PROVIDER_RETRIES + 1` total
/// attempts). Hardcoded rather than config-exposed, like every turn-level retry knob (see
/// `MAX_OVERFLOW_RETRIES` in `agent.rs`).
pub const MAX_PROVIDER_RETRIES: u32 = 2;

/// How long a retry sequence may have been running before a further attempt is refused, measured
/// from the first attempt.
///
/// The attempt cap bounds the number of tries, not what they cost. An attempt that fails by running
/// out the idle timeout costs 300 seconds ([`crate::STREAM_IDLE_TIMEOUT`]), and three of
/// those is fifteen minutes of a user waiting on a turn that will fail anyway, plus up to three
/// completions a non-streaming provider may have generated and charged for.
///
/// One window, so a stream that hung for its whole idle timeout spends the budget exactly and
/// `elapsed >= RETRY_BUDGET` refuses the next attempt. Retrying is for a call that failed without
/// costing much: a reset connection, a refused port, a body that stopped short.
///
/// It bounds when the next attempt may *start*, not what the sequence totals, so a failure just
/// short of the window permits a second attempt that may itself run the full 300. A total is not
/// available to bound, because a streaming attempt has no length of its own (the idle timeout
/// resets on every event), so the only honest ceiling is on starting another one.
///
/// Tied to that timeout rather than picked, so the two cannot drift. This is also the only layer
/// that *can* bound the cost: the classifier sees one failure with no idea how long the sequence
/// has run.
pub const RETRY_BUDGET: Duration = crate::STREAM_IDLE_TIMEOUT;

/// Delay cap for the computed exponential backoff (no `Retry-After` header present).
///
/// Unreachable at the current [`MAX_PROVIDER_RETRIES`], which only ever asks for attempts 1 and 2
/// and so only ever gets 1s and 2s. It is kept as the guard it is: raising the retry count without
/// it would take the fourth wait to 8s, the sixth to 32s, and the tenth past eight minutes, and
/// nothing about `1u64 << attempt` announces that on the way past.
const BACKOFF_CAP: Duration = Duration::from_secs(8);

/// Delay cap for a provider-supplied `Retry-After` value.
///
/// Sized to honor the hint rather than to override it. Rate-limit windows in the wild are seconds
/// to a minute, and a cap below them turns "the provider told us exactly when to come back" into
/// "we came back too early and were refused again", which spends a retry to learn nothing. At
/// [`MAX_PROVIDER_RETRIES`] = 2 there are only two to spend.
///
/// A cap is still needed, because `parse_retry_after` relays whatever the header said and the sleep
/// happens before the next budget check, so a broken or hostile upstream saying a day would be
/// obeyed. A minute bounds any single wait, and two of them are well inside [`RETRY_BUDGET`].
/// Ctrl-C works throughout regardless: the caller sleeps via `tokio::select!` against the turn's
/// cancellation token.
const RETRY_AFTER_CAP: Duration = Duration::from_secs(60);

/// How long a turn waits, once its retry sequence is spent, before sending the *unmodified* request
/// one last time rather than degrading its own content.
///
/// This is not another retry. It is the one attempt that can tell the two readings of a spent
/// budget apart. A 5xx answering a completion means either "the provider cannot handle this body"
/// or "the provider is having a moment", and the agent loop cannot see which; degrading answers the
/// first, and answering the second that way destroys content on the strength of a coincidence,
/// because the degraded retry then succeeds simply because the outage ended and
/// `TurnRecovery::persist_vindicated_repair` writes the loss to the store as proven-good. The whole
/// retry sequence is only [`MAX_PROVIDER_RETRIES`] attempts across three seconds of backoff, which
/// a routine `529` burst outlasts easily, so without this the common case is the loss and the rare
/// case is the recovery.
///
/// Cheap in the case that matters and free in the case that does not: it is paid only by a turn
/// whose alternative was to start deleting things, and a payload that is genuinely broken costs one
/// wait before the degrade proceeds exactly as it would without it.
///
/// [`BACKOFF_CAP`] rather than a number of its own, because that is already this module's answer to
/// "the longest a single wait is ever worth", and two constants would drift. It is a *floor*, not
/// the whole answer: see [`outage_reprieve`].
pub(crate) const OUTAGE_REPRIEVE: Duration = BACKOFF_CAP;

/// [`OUTAGE_REPRIEVE`], for a test above.
#[cfg(any(test, feature = "testing"))]
pub const OUTAGE_REPRIEVE_FOR_TEST: Duration = OUTAGE_REPRIEVE;

/// How long a profile that failed a turn over to a fallback is skipped at the start of later
/// turns: long enough that an outage is not probed on every turn, short enough that a recovered
/// upstream is back within one.
pub(crate) const FALLBACK_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// How long a failed profile's breaker stays open: the default, or sooner when the upstream said
/// access resumes sooner. A stated reset never lengthens the skip: it is an estimate the operator
/// can overtake by topping an account up, and the probe that notices costs one request.
pub fn fallback_cooldown(stated: Option<Duration>) -> Duration {
    stated.map_or(FALLBACK_COOLDOWN, |stated| stated.min(FALLBACK_COOLDOWN))
}

// `Duration::clamp` panics on an inverted range, and the floor and the ceiling in
// `outage_reprieve` are two independent constants that nothing else relates: `OUTAGE_REPRIEVE`
// tracks `BACKOFF_CAP`, tuned for interactive latency, while `RETRY_AFTER_CAP` bounds what a
// hostile upstream can ask for. Raising the first past the second is an ordinary-looking edit that
// would turn every `Retry-After` on a 5xx into an abort. A `const` assertion so it fails at compile
// time rather than on the one path a user reaches during an outage.
//
// A comment rather than a doc comment: this item is anonymous, so rustdoc renders nothing and a
// `///` here would silently swallow the next item's documentation instead.
const _: () = assert!(OUTAGE_REPRIEVE.as_nanos() <= RETRY_AFTER_CAP.as_nanos());

/// How long the reprieve waits, given whatever the failing response asked for.
///
/// The provider's own `Retry-After` decides, up to [`RETRY_AFTER_CAP`], with [`OUTAGE_REPRIEVE`] as
/// the floor. Honored here as well as in [`backoff_delay`], because otherwise a `503` carrying
/// `Retry-After: 60` has both retries wait the full minute on the provider's instruction, and then
/// the one wait that decides whether to *delete the user's content* is eight seconds. The hint is
/// the only evidence anyone has about how long the outage lasts, and the wait it governs here is
/// the most consequential of the three.
///
/// Still floored, because a provider that answers `Retry-After: 0` on a 5xx is not telling us the
/// outage is over; it is telling us nothing, and re-sending instantly would spend the reprieve
/// without giving the outage any time to end.
///
/// The `clamp` cannot panic: a `const` assertion above pins the floor at or below the ceiling.
pub fn outage_reprieve(retry_after: Option<Duration>) -> Duration {
    match retry_after {
        Some(hint) => hint.clamp(OUTAGE_REPRIEVE, RETRY_AFTER_CAP),
        None => OUTAGE_REPRIEVE,
    }
}

/// How long to wait before retry attempt number `attempt` (1-indexed: the first retry is
/// `attempt == 1`). Honors the provider's `Retry-After` hint when present (capped); otherwise
/// exponential backoff `1s, 2s, 4s, ...` capped at [`BACKOFF_CAP`], mirroring the shape of the
/// existing MCP reconnect backoff (`crates/meka-mcp/src/mcp.rs`) but tuned tighter for interactive
/// turn latency.
pub fn backoff_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    match retry_after {
        Some(delay) => delay.min(RETRY_AFTER_CAP),
        None => {
            let computed = Duration::from_secs(1u64 << attempt.saturating_sub(1));
            computed.min(BACKOFF_CAP)
        }
    }
}

#[cfg(test)]
mod tests;
