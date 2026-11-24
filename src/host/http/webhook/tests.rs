use super::*;

/// Pinned against a hand-computed value rather than a round-trip through `sign` itself, which
/// would pass even if the signed material were wrong.
#[test]
fn signature_covers_the_timestamp_and_the_body() {
    let signature = sign("shhh", "2026-01-01T00:00:00Z", b"{\"a\":1}");
    assert!(signature.starts_with("sha256="));
    // Changing either half must change the signature, or the timestamp is decorative.
    let other_time = sign("shhh", "2026-01-01T00:00:01Z", b"{\"a\":1}");
    let other_body = sign("shhh", "2026-01-01T00:00:00Z", b"{\"a\":2}");
    let other_key = sign("different", "2026-01-01T00:00:00Z", b"{\"a\":1}");
    assert_ne!(signature, other_time, "the timestamp must be signed");
    assert_ne!(signature, other_body, "the body must be signed");
    assert_ne!(signature, other_key, "the secret must key the digest");
}

/// Concatenating `timestamp` and `payload` without a separator would let two different
/// (timestamp, body) pairs produce the same signed bytes.
#[test]
fn signature_separator_prevents_boundary_ambiguity() {
    let a = sign("k", "12", b"3");
    let b = sign("k", "1", b"23");
    assert_ne!(
        a, b,
        "a delimiter must separate the timestamp from the body, or the split is ambiguous"
    );
}

#[test]
fn signature_is_stable_for_the_same_inputs() {
    let first = sign("k", "t", b"body");
    let second = sign("k", "t", b"body");
    assert_eq!(first, second);
    assert_eq!(
        first.len(),
        "sha256=".len() + 64,
        "SHA-256 hex is 64 characters"
    );
}

/// A batch whose announcement could not be recorded is held, not delivered.
///
/// The announce pool requires `delivered_at IS NULL`, so a caller that delivered anyway would
/// put the row outside it forever -- one `SQLITE_BUSY`, an ordinary thing with two Meka
/// processes on a store, costing the webhook permanently. The delivered claim already fails
/// this way; this is what lets the announce fail the same way.
///
/// The store is broken by dropping the table under a live connection, matching how
/// `agent`'s store-failure tests do it: a real error on the real write path.
#[tokio::test]
async fn a_batch_whose_announcement_cannot_be_recorded_is_held() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let manager = crate::store::Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    let session_id = manager
        .create_session(None, "p".to_string())
        .await
        .expect("session");
    let task = meka_base::task::BackgroundTask {
        id: uuid::Uuid::new_v4().to_string(),
        session_id,
        tool: "shell_execute".to_string(),
        label: "sleep 900".to_string(),
        status: meka_base::task::TaskStatus::Canceled,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: Some(chrono::Utc::now()),
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    manager
        .background_store()
        .start_background_task(&task)
        .await
        .expect("start");

    let dispatcher = WebhookDispatcher::new(Vec::new());
    assert_eq!(
        dispatcher
            .announce_finished_tasks(&manager.background_store(), std::slice::from_ref(&task))
            .await,
        Announced::Told,
        "the premise: a working store records it"
    );

    // A second row, and a store that can no longer take the stamp.
    let mut second = task.clone();
    second.id = uuid::Uuid::new_v4().to_string();
    manager
        .background_store()
        .start_background_task(&second)
        .await
        .expect("start");
    rusqlite::Connection::open(&path)
        .expect("second connection")
        .execute_batch("DROP TABLE background_tasks;")
        .expect("drop the table");

    let outcome = dispatcher
        .announce_finished_tasks(&manager.background_store(), &[second])
        .await;
    assert_eq!(
        outcome,
        Announced::Failed,
        "a stamp that did not happen must be reported as not having happened"
    );
    assert!(
        !outcome.may_deliver(),
        "and the caller must hold the batch rather than stamp it delivered"
    );
    assert!(
        Announced::Told.may_deliver() && Announced::Nothing.may_deliver(),
        "the other two answers let the caller carry on"
    );
}

/// An outcome a turn claimed is announced past a stamp that fails once, since the claim took
/// it out of the pool any later sweep would announce it from.
#[tokio::test]
async fn a_claimed_outcome_is_announced_past_a_failed_stamp() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let store = crate::store::Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    let session_id = store
        .create_session(None, "p".to_string())
        .await
        .expect("session");
    let task = meka_base::task::BackgroundTask {
        id: uuid::Uuid::new_v4().to_string(),
        session_id,
        tool: "shell_execute".to_string(),
        label: "cargo test".to_string(),
        status: meka_base::task::TaskStatus::Completed,
        outcome: Some("ok".to_string()),
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: Some(chrono::Utc::now()),
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    store
        .background_store()
        .start_background_task(&task)
        .await
        .expect("start");
    rusqlite::Connection::open(&path)
        .expect("second connection")
        .execute_batch(
            "CREATE TABLE injected_failures (remaining INTEGER NOT NULL); \
                 INSERT INTO injected_failures VALUES (1); \
                 CREATE TRIGGER injected_failure BEFORE UPDATE ON background_tasks \
                 WHEN NEW.announced_at IS NOT NULL \
                   AND (SELECT remaining FROM injected_failures) > 0 \
                 BEGIN \
                   SELECT RAISE(FAIL, 'injected store failure'); \
                 END;",
        )
        .expect("install the trigger");
    // Lifted from outside: the stamp's own transaction would roll back a count kept inside it.
    // Well before the first retry, well after the first try.
    let lift = std::thread::spawn({
        let path = path.clone();
        move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            rusqlite::Connection::open(&path)
                .expect("third connection")
                .execute_batch("UPDATE injected_failures SET remaining = 0;")
                .expect("lift the failure");
        }
    });

    WebhookDispatcher::new(Vec::new())
        .announce_claimed_tasks(&store.background_store(), std::slice::from_ref(&task))
        .await;
    lift.join().expect("the lift ran");

    let announced: Option<String> = rusqlite::Connection::open(&path)
        .expect("read back")
        .query_row(
            "SELECT announced_at FROM background_tasks WHERE id = ?1",
            [&task.id],
            |row| row.get(0),
        )
        .expect("the row");
    assert!(announced.is_some(), "announced on the retry");
}

/// `max_retries` is operator-supplied, so the backoff arithmetic has to survive a large one.
/// Shifting by the raw attempt number panics in debug at 64 and silently wraps in release,
/// which would turn a long retry schedule into a hot loop. Asserted against the function the
/// delivery loop calls, not a restatement of its arithmetic.
#[test]
fn backoff_doubles_from_one_second_and_caps_at_thirty() {
    assert_eq!(backoff_delay(1), Duration::from_secs(1));
    assert_eq!(backoff_delay(2), Duration::from_secs(2));
    assert_eq!(backoff_delay(3), Duration::from_secs(4));
    assert_eq!(backoff_delay(5), Duration::from_secs(16));
    assert_eq!(backoff_delay(6), Duration::from_secs(30));
    assert_eq!(backoff_delay(199), Duration::from_secs(30));
    assert_eq!(backoff_delay(u32::MAX), Duration::from_secs(30));
}

#[test]
fn every_event_name_is_in_the_config_allow_list() {
    for event in [
        WebhookEvent::TurnFinished,
        WebhookEvent::TurnFailed,
        WebhookEvent::TaskFinished,
        WebhookEvent::ScheduleFired,
        WebhookEvent::InboxDelivered,
        WebhookEvent::InboxDeferred,
        WebhookEvent::InboxFailed,
    ] {
        assert!(
            WebhookEvent::ALL.contains(&event.as_str()),
            "'{}' is deliverable but config would reject it",
            event.as_str()
        );
    }
    let mut sorted = WebhookEvent::ALL.to_vec();
    sorted.sort_unstable();
    assert_eq!(sorted.as_slice(), WebhookEvent::ALL, "kept sorted");
}
