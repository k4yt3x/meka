use super::*;

/// An `Idempotency-Key` names the client's unit of work, so reusing one across two sessions is
/// the natural thing to do. Without the session in the key, the second request would replay the
/// first session's transcript and its turn would never run.
#[tokio::test]
async fn the_same_key_against_two_sessions_does_not_cross_answer() {
    let cache = IdempotencyCache::new(Duration::from_secs(60));
    let hash = hash_body(b"same body");

    let ticket = match cache
        .lookup_and_mark("token", "session-a", "k", &hash)
        .await
    {
        LookupOutcome::Miss(ticket) => ticket,
        other => panic!("expected a miss, got {other:?}"),
    };
    ticket
        .commit(200, b"session-a transcript".to_vec(), None)
        .await;

    // The other session must run its own turn, not be handed session A's answer.
    match cache
        .lookup_and_mark("token", "session-b", "k", &hash)
        .await
    {
        LookupOutcome::Miss(_) => {}
        other => panic!("expected a miss for the second session, got {other:?}"),
    }

    // A genuine replay against the same session still hits.
    match cache
        .lookup_and_mark("token", "session-a", "k", &hash)
        .await
    {
        LookupOutcome::Hit(entry) => {
            assert_eq!(entry.body, b"session-a transcript");
        }
        other => panic!("expected a hit for the same session, got {other:?}"),
    }
}

/// An envelope is a whole turn response, so a thousand of them is memory the count cap alone
/// does not bound.
#[tokio::test]
async fn a_token_cannot_hold_more_than_its_byte_budget() {
    let mut cache = IdempotencyCache::new(Duration::from_secs(60));
    cache.max_bytes_per_token = 1000;

    for index in 0..5 {
        let key = format!("k{index}");
        let hash = hash_body(key.as_bytes());
        let ticket = match cache.lookup_and_mark("token", "s", &key, &hash).await {
            LookupOutcome::Miss(ticket) => ticket,
            other => panic!("expected a miss, got {other:?}"),
        };
        ticket.commit(200, vec![b'x'; 400], None).await;
    }

    let held: usize = cache
        .inner
        .read()
        .await
        .values()
        .filter_map(|slot| match slot {
            Slot::Cached(entry) => Some(entry.body.len()),
            Slot::Pending { .. } => None,
        })
        .sum();
    assert!(held <= 1000, "{held} bytes held, budget is 1000");
}

#[tokio::test]
async fn hit_returns_cached_response_after_commit() {
    let cache = IdempotencyCache::standard();
    let body = b"{\"message\":\"hi\"}";
    let hash = hash_body(body);
    let ticket = match cache.lookup_and_mark("token1", "", "key-a", &hash).await {
        LookupOutcome::Miss(t) => t,
        other => panic!("expected Miss, got {other:?}"),
    };
    ticket.commit(200, b"response".to_vec(), None).await;
    match cache.lookup_and_mark("token1", "", "key-a", &hash).await {
        LookupOutcome::Hit(entry) => {
            assert_eq!(entry.status, 200);
            assert_eq!(entry.body, b"response");
        }
        other => panic!("expected Hit, got {other:?}"),
    }
}

#[tokio::test]
async fn body_mismatch_returns_conflict() {
    let cache = IdempotencyCache::standard();
    let original = hash_body(b"original");
    let different = hash_body(b"different");
    let ticket = match cache
        .lookup_and_mark("token1", "", "key-a", &original)
        .await
    {
        LookupOutcome::Miss(t) => t,
        _ => panic!("expected Miss"),
    };
    ticket.commit(200, b"response".to_vec(), None).await;
    assert!(matches!(
        cache
            .lookup_and_mark("token1", "", "key-a", &different)
            .await,
        LookupOutcome::Conflict
    ));
}

#[tokio::test]
async fn concurrent_same_key_returns_in_flight() {
    let cache = IdempotencyCache::standard();
    let hash = hash_body(b"body");
    let _ticket = match cache.lookup_and_mark("token1", "", "key", &hash).await {
        LookupOutcome::Miss(t) => t,
        _ => panic!("expected Miss"),
    };
    // Second concurrent call with the same key + same body sees Pending, returns InFlight.
    assert!(matches!(
        cache.lookup_and_mark("token1", "", "key", &hash).await,
        LookupOutcome::InFlight
    ));
}

#[tokio::test]
async fn concurrent_same_key_different_body_returns_conflict() {
    let cache = IdempotencyCache::standard();
    let _ticket = match cache
        .lookup_and_mark("token1", "", "key", &hash_body(b"a"))
        .await
    {
        LookupOutcome::Miss(t) => t,
        _ => panic!("expected Miss"),
    };
    assert!(matches!(
        cache
            .lookup_and_mark("token1", "", "key", &hash_body(b"b"))
            .await,
        LookupOutcome::Conflict
    ));
}

#[tokio::test]
async fn ticket_drop_without_commit_unblocks_retries() {
    let cache = IdempotencyCache::standard();
    let hash = hash_body(b"body");
    let ticket = match cache.lookup_and_mark("token1", "", "key", &hash).await {
        LookupOutcome::Miss(t) => t,
        _ => panic!("expected Miss"),
    };
    // Simulate handler panic / abort: drop the ticket without commit.
    drop(ticket);
    // The drop spawns a cleanup task. Poll for its effect rather than sleeping and betting
    // it has run: a retry that lands before the rollback is the case the test exists for.
    let mut cleared = None;
    for _ in 0..2000 {
        match cache.lookup_and_mark("token1", "", "key", &hash).await {
            LookupOutcome::Miss(ticket) => {
                cleared = Some(ticket);
                break;
            }
            _ => tokio::time::sleep(Duration::from_millis(1)).await,
        }
    }
    // Retry succeeds: `Pending` was cleared by the drop.
    drop(cleared.expect("`Pending` was never cleared by the dropped ticket"));
}

#[tokio::test]
async fn per_token_namespacing() {
    let cache = IdempotencyCache::standard();
    let hash = hash_body(b"body");
    let ticket = match cache.lookup_and_mark("token1", "", "key", &hash).await {
        LookupOutcome::Miss(t) => t,
        _ => panic!("expected Miss"),
    };
    ticket.commit(200, b"a".to_vec(), None).await;
    // token2 sees no entry: distinct namespaces.
    assert!(matches!(
        cache.lookup_and_mark("token2", "", "key", &hash).await,
        LookupOutcome::Miss(_),
    ));
}

#[tokio::test]
async fn per_token_cap_evicts_oldest_cached_entry() {
    let mut cache = IdempotencyCache::standard();
    cache.max_entries_per_token = 3;

    // Fill the cap with three committed entries.
    for i in 0..3 {
        let key = format!("k{i}");
        let hash = hash_body(format!("body-{i}").as_bytes());
        let ticket = match cache.lookup_and_mark("token", "", &key, &hash).await {
            LookupOutcome::Miss(t) => t,
            _ => panic!("expected Miss for fresh key {i}"),
        };
        ticket
            .commit(200, format!("response-{i}").into_bytes(), None)
            .await;
        // Spread `stored_at` so LRU order is unambiguous.
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Fourth insert should succeed and evict `k0` (oldest).
    let hash = hash_body(b"body-3");
    let ticket = match cache.lookup_and_mark("token", "", "k3", &hash).await {
        LookupOutcome::Miss(t) => t,
        other => panic!("expected Miss after eviction, got {other:?}"),
    };
    ticket.commit(200, b"response-3".to_vec(), None).await;

    // `k0` is gone; `k1`, `k2`, `k3` remain.
    let h0 = hash_body(b"body-0");
    assert!(matches!(
        cache.lookup_and_mark("token", "", "k0", &h0).await,
        LookupOutcome::Miss(_),
    ));
}

#[tokio::test]
async fn per_token_cap_refuses_when_all_pending() {
    let mut cache = IdempotencyCache::standard();
    cache.max_entries_per_token = 2;
    let _t1 = match cache
        .lookup_and_mark("token", "", "k1", &hash_body(b"a"))
        .await
    {
        LookupOutcome::Miss(t) => t,
        _ => panic!("k1 should miss"),
    };
    let _t2 = match cache
        .lookup_and_mark("token", "", "k2", &hash_body(b"b"))
        .await
    {
        LookupOutcome::Miss(t) => t,
        _ => panic!("k2 should miss"),
    };
    // Both tickets held → both slots Pending. Third request should be refused.
    assert!(matches!(
        cache
            .lookup_and_mark("token", "", "k3", &hash_body(b"c"))
            .await,
        LookupOutcome::CapExceeded,
    ));
}

/// A pending slot outlives its grace while the ticket is held: the turn is still running, and
/// a retry must be told so rather than re-executed.
#[tokio::test]
async fn a_pending_slot_with_a_live_ticket_does_not_expire() {
    let mut cache = IdempotencyCache::new(Duration::from_secs(60));
    cache.pending_ttl = Duration::from_millis(1);
    let hash = hash_body(b"body");
    let ticket = match cache.lookup_and_mark("token1", "", "key", &hash).await {
        LookupOutcome::Miss(t) => t,
        _ => panic!("expected Miss"),
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        matches!(
            cache.lookup_and_mark("token1", "", "key", &hash).await,
            LookupOutcome::InFlight
        ),
        "the request is still running, whatever the clock says"
    );
    drop(ticket);
}

#[tokio::test]
async fn expired_cached_entry_is_a_miss() {
    let cache = IdempotencyCache::new(Duration::from_millis(1));
    let hash = hash_body(b"body");
    let ticket = match cache.lookup_and_mark("token1", "", "key", &hash).await {
        LookupOutcome::Miss(t) => t,
        _ => panic!("expected Miss"),
    };
    ticket.commit(200, b"a".to_vec(), None).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(matches!(
        cache.lookup_and_mark("token1", "", "key", &hash).await,
        LookupOutcome::Miss(_),
    ));
}
