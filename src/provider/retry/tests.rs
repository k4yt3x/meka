use super::*;

/// The budget is the limit that binds, and it can only be that between two bounds.
///
/// Below one attempt-window there is nothing left for a retry to spend, so no failure would
/// ever be tried again and the whole mechanism would be dead. At `MAX_PROVIDER_RETRIES + 1`
/// windows or more it could never fire before the attempt cap already had, so it would be
/// decoration. [`RETRY_BUDGET`] currently sits at the low end of that range on purpose, which
/// its own doc explains; what this pins is that a later edit to either constant keeps them in a
/// relationship where the budget still does something.
///
/// Worth asserting because the two constants live apart and neither reads the other's
/// intent: `MAX_PROVIDER_RETRIES` could be raised to 8 and every behavioral test would still
/// pass while the budget quietly became the only limit that ever fires.
#[test]
fn the_budget_can_still_be_the_limit_that_binds() {
    let window = crate::provider::STREAM_IDLE_TIMEOUT;
    let attempts = MAX_PROVIDER_RETRIES + 1;
    assert!(
        RETRY_BUDGET >= window,
        "a budget under one {window:?} window would refuse every retry"
    );
    assert!(
        RETRY_BUDGET < window * attempts,
        "a budget of {RETRY_BUDGET:?} can never fire before the {attempts}-attempt cap does"
    );
}

/// The breaker takes the upstream's own reset when it is sooner than the default, and never a
/// later one: a stated reset shortens the skip or leaves it alone.
#[test]
fn a_fallback_cooldown_never_outlasts_the_default() {
    assert_eq!(fallback_cooldown(None), FALLBACK_COOLDOWN);
    assert_eq!(
        fallback_cooldown(Some(Duration::from_secs(10))),
        Duration::from_secs(10)
    );
    assert_eq!(
        fallback_cooldown(Some(Duration::from_secs(3 * 60 * 60))),
        FALLBACK_COOLDOWN
    );
}

#[test]
fn backoff_delay_exponential_without_retry_after() {
    assert_eq!(backoff_delay(1, None), Duration::from_secs(1));
    assert_eq!(backoff_delay(2, None), Duration::from_secs(2));
    assert_eq!(backoff_delay(3, None), Duration::from_secs(4));
    // Capped at BACKOFF_CAP (8s) even though 2^(4-1) = 8s exactly; confirm attempt 5 (16s
    // uncapped) is clamped too.
    assert_eq!(backoff_delay(4, None), Duration::from_secs(8));
    assert_eq!(backoff_delay(5, None), Duration::from_secs(8));
}

#[test]
fn backoff_delay_zero_attempt_does_not_panic() {
    // `attempt.saturating_sub(1)` guards against underflow if ever called with 0.
    assert_eq!(backoff_delay(0, None), Duration::from_secs(1));
}

#[test]
fn backoff_delay_uses_retry_after_when_present() {
    assert_eq!(
        backoff_delay(1, Some(Duration::from_secs(3))),
        Duration::from_secs(3)
    );
    // retry_after takes priority over the computed exponential value even at a later attempt.
    assert_eq!(
        backoff_delay(3, Some(Duration::from_secs(5))),
        Duration::from_secs(5)
    );
}

#[test]
fn backoff_delay_caps_large_retry_after() {
    assert_eq!(
        backoff_delay(1, Some(Duration::from_secs(120))),
        RETRY_AFTER_CAP
    );
}

/// The reprieve waits as long as the provider asked, within the same bounds as a retry.
///
/// Sleeping the constant and dropping `retry_after` reads badly once stated: a `503` carrying
/// `Retry-After: 60` has both retries wait the full minute on the provider's own instruction,
/// and then the wait that decides whether to *delete the user's content* is eight seconds. All
/// three bounds are asserted, because each exists for a different reason and a single-value
/// test would pin none of them.
#[test]
fn the_reprieve_honors_the_hint_between_its_floor_and_the_shared_cap() {
    assert_eq!(
        outage_reprieve(None),
        OUTAGE_REPRIEVE,
        "no hint is the case the constant was chosen for"
    );
    assert_eq!(
        outage_reprieve(Some(Duration::from_secs(30))),
        Duration::from_secs(30),
        "a hint inside the bounds is the whole point"
    );
    assert_eq!(
        outage_reprieve(Some(Duration::from_secs(3600))),
        RETRY_AFTER_CAP,
        "and it is bounded by the same cap a retry is, not by the provider's patience"
    );
    assert_eq!(
        outage_reprieve(Some(Duration::ZERO)),
        OUTAGE_REPRIEVE,
        "`Retry-After: 0` on a 5xx says nothing; re-sending instantly would spend the \
             reprieve without giving the outage any time to end"
    );
}
