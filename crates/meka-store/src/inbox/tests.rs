use meka_base::inbox::InboxState;

use super::*;

/// One row this build cannot decode is quarantined, not the whole read: withdrawn with the
/// reason, so it leaves the pending count the driver re-wakes on, while the session's other
/// items still read and drain.
#[tokio::test]
async fn an_unreadable_inbox_row_is_withdrawn_and_the_rest_still_read() {
    let store = crate::Store::for_test().await;
    let session = store
        .create_session(None, "p".to_string())
        .await
        .expect("create");
    store
        .inbox_store()
        .enqueue(item(session, InboxClass::Followup, "hello"))
        .await
        .expect("enqueue");
    let bad_id = Uuid::new_v4().to_string();
    let bad_for_insert = bad_id.clone();
    let session_text = session.to_string();
    store
        .connection
        .call(move |connection| -> rusqlite::Result<()> {
            connection.execute(
                "INSERT INTO inbox_items (id, session_id, class, source, body, created_at) \
                     VALUES (?1, ?2, 'bogus', 'test', 'unreadable', ?3)",
                rusqlite::params![bad_for_insert, session_text, Utc::now().to_rfc3339()],
            )?;
            Ok(())
        })
        .await
        .expect("a row no build decodes");

    let items = store
        .inbox_store()
        .take_pending(session, &[], Utc::now())
        .await
        .expect("the read survives the row");
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].body, "hello");

    let (withdrawn_at, failure): (Option<String>, Option<String>) = store
        .connection
        .call(move |connection| {
            connection.query_row(
                "SELECT withdrawn_at, failure FROM inbox_items WHERE id = ?1",
                [bad_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .await
        .expect("the row");
    assert!(
        withdrawn_at.is_some(),
        "the row is out of the pending count"
    );
    assert!(
        failure
            .as_deref()
            .is_some_and(|why| why.starts_with("unreadable")),
        "{failure:?}"
    );
}

/// The delivery mark takes the write lock up front. A deferred transaction that read while
/// another process wrote cannot upgrade, and SQLite answers that with `SQLITE_BUSY` at once,
/// past the busy timeout; a screen beside `serve` then leaves the items appended, and a rewind
/// delivers them again. A second connection stands in for the other process, writing and
/// committing while the mark would sit between its read and its write.
#[tokio::test]
async fn mark_delivered_waits_for_a_writer_beside_it_instead_of_failing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("meka.db");
    let store = crate::Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    let session = store
        .create_session(None, "p".to_string())
        .await
        .expect("create");
    let now = Utc::now().to_rfc3339();
    let other = rusqlite::Connection::open(&path).expect("second connection");
    other
        .execute(
            "INSERT INTO inbox_items (id, session_id, class, source, body, created_at, \
                 appended_at) VALUES (?1, ?2, 'followup', 'test', 'hello', ?3, ?3)",
            rusqlite::params![Uuid::new_v4().to_string(), session.to_string(), now],
        )
        .expect("an appended item");
    let writer = std::thread::spawn({
        let session = session.to_string();
        move || {
            other.execute_batch("BEGIN IMMEDIATE").expect("begin");
            other
                .execute(
                    "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                    rusqlite::params!["2026-01-01T00:00:00Z", session],
                )
                .expect("write");
            std::thread::sleep(std::time::Duration::from_millis(400));
            other.execute_batch("COMMIT").expect("commit");
        }
    });
    // The writer holds the lock by now, and commits while the mark is waiting on it.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let delivered = store
        .inbox_store()
        .mark_delivered(session)
        .await
        .expect("the mark waits for the writer rather than failing on a stale snapshot");
    assert_eq!(delivered.len(), 1);
    writer.join().expect("the writer committed");
}

async fn store_with_session() -> (Store, Uuid) {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    (store, session_id)
}

fn item(session_id: Uuid, class: InboxClass, body: &str) -> NewInboxItem {
    NewInboxItem::from_parts(session_id, class, Some("test".to_string()), body)
        .expect("a non-blank body")
}

/// The ids of the items a write answered.
fn ids(changed: &[ChangedItem]) -> Vec<Uuid> {
    changed.iter().map(|changed| changed.item.id).collect()
}

#[tokio::test]
async fn a_replayed_key_answers_the_first_row_and_enqueues_nothing() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let first = inbox
        .enqueue(
            item(session_id, InboxClass::Steer, "hello")
                .idempotent("token".to_string(), "k1".to_string()),
        )
        .await
        .expect("enqueue");
    let again = inbox
        .enqueue(
            item(session_id, InboxClass::Steer, "hello")
                .idempotent("token".to_string(), "k1".to_string()),
        )
        .await
        .expect("enqueue again");
    assert_eq!(again.id, first.id);
    assert!(again.replayed && !first.replayed);
    assert_eq!(inbox.list_open(session_id).await.expect("list").len(), 1);

    // The same key from another token is another submission.
    let other = inbox
        .enqueue(
            item(session_id, InboxClass::Steer, "hello")
                .idempotent("other".to_string(), "k1".to_string()),
        )
        .await
        .expect("enqueue from another token");
    assert_ne!(other.id, first.id);
}

/// The column holds an empty string for an item nobody was named on, and only this module
/// knows that: a reader gets `None` back, never the empty name.
#[tokio::test]
async fn an_item_named_by_nobody_reads_back_with_no_source() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let unnamed = inbox
        .enqueue(
            NewInboxItem::from_parts(session_id, InboxClass::Steer, None, "who's there?")
                .expect("item"),
        )
        .await
        .expect("enqueue");
    let named = inbox
        .enqueue(item(session_id, InboxClass::Steer, "me"))
        .await
        .expect("enqueue");
    let unnamed = inbox.get(unnamed.id).await.expect("get").expect("row");
    assert_eq!(unnamed.origin, InboxOrigin::Sent { source: None });
    let named = inbox.get(named.id).await.expect("get").expect("row");
    assert_eq!(named.origin, InboxOrigin::Sent {
        source: Some("test".to_string())
    });
}

/// A row that names a schedule reads back as that schedule's fire, with its facts; one whose
/// count is not a count or that lacks a time is no fire, and is quarantined as any row this
/// build cannot read is.
#[tokio::test]
async fn a_row_naming_a_schedule_reads_as_its_fire_and_one_missing_a_fact_is_quarantined() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let due_at = DateTime::parse_from_rfc3339("2026-11-15T14:03:00Z")
        .expect("time")
        .with_timezone(&Utc);
    let fire = Fire {
        schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
        gate_output: Some("state: failed\n".to_string()),
        occurrences: 3,
        due_at,
        fired_at: due_at + chrono::Duration::minutes(30),
    };
    let id = store
        .schedule_store()
        .queue_fire_for_test(session_id, "check the deploy", fire.clone())
        .await
        .expect("queue")
        .item_id;
    let read = inbox.get(id).await.expect("get").expect("row");
    assert_eq!(read.origin, InboxOrigin::Fire(fire));
    assert_eq!(
        (read.class, read.body.as_str()),
        (InboxClass::Steer, "check the deploy")
    );

    for (column, value) in [
        ("occurrences", Some("0")),
        ("occurrences", None),
        ("due_at", None),
        ("fired_at", None),
    ] {
        let broken = store
            .schedule_store()
            .queue_fire_for_test(session_id, "broken", Fire {
                schedule_id: "5e6f7a8b".to_string(),
                gate_output: None,
                occurrences: 1,
                due_at,
                fired_at: due_at,
            })
            .await
            .expect("queue")
            .item_id;
        store
            .connection
            .call(move |connection| -> rusqlite::Result<usize> {
                connection.execute(
                    &format!("UPDATE inbox_items SET {column} = ?2 WHERE id = ?1"),
                    rusqlite::params![broken.to_string(), value],
                )
            })
            .await
            .expect("break the row");
        let pending = inbox
            .take_pending(session_id, &[], Utc::now())
            .await
            .expect("the read survives the row");
        assert_eq!(
            pending.iter().map(|item| item.id).collect::<Vec<_>>(),
            [id],
            "{column} = {value:?}"
        );
        let (withdrawn_at, failure): (Option<String>, Option<String>) = store
            .connection
            .call(move |connection| {
                connection.query_row(
                    "SELECT withdrawn_at, failure FROM inbox_items WHERE id = ?1",
                    [broken.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .await
            .expect("the row");
        assert!(
            withdrawn_at.is_some()
                && failure
                    .as_deref()
                    .is_some_and(|why| why.starts_with("unreadable")),
            "{column} = {value:?}: {failure:?}"
        );
    }
}

/// A turn's stamp by the id a fire had before an occurrence joined it touches nothing: the
/// fire stays pending, and the next read takes it whole under its new id, so an occurrence can
/// be read twice and never lost.
#[tokio::test]
async fn a_stamp_by_the_id_a_joined_fire_had_touches_nothing_and_the_fire_is_read_again() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let schedule = meka_base::schedule::Schedule {
        attempts: 0,
        id: Uuid::new_v4().to_string(),
        session_id,
        timing: meka_base::schedule::Timing::parse_every("1h").expect("parses"),
        prompt: "check the deploy".to_string(),
        gate: None,
        created_at: Utc::now(),
        last_fired_at: None,
        next_fire_at: Utc::now(),
    };
    store
        .schedule_store()
        .create_schedule(&schedule, usize::MAX)
        .await
        .expect("create the schedule");
    let fire = |schedule: &meka_base::schedule::Schedule| {
        let store = store.clone();
        let schedule = schedule.clone();
        async move {
            let now = Utc::now();
            assert!(
                store
                    .schedule_store()
                    .claim_occurrence(
                        &schedule.id,
                        schedule.next_fire_at,
                        "host",
                        now,
                        now + chrono::Duration::hours(1),
                    )
                    .await
                    .expect("claim")
            );
            store
                .schedule_store()
                .queue_fire(
                    &schedule,
                    "host",
                    Some(schedule.next_fire_at + chrono::Duration::hours(1)),
                    None,
                    Fire {
                        schedule_id: schedule.id.clone(),
                        gate_output: None,
                        occurrences: 1,
                        due_at: schedule.next_fire_at,
                        fired_at: now,
                    },
                )
                .await
                .expect("queue")
        }
    };
    fire(&schedule).await;
    let read = inbox
        .take_pending(session_id, &[], Utc::now())
        .await
        .expect("a turn reads the inbox");
    let [read] = read.as_slice() else {
        panic!("one fire waits: {read:?}");
    };

    let advanced = store
        .schedule_store()
        .list_schedules(session_id)
        .await
        .expect("list")
        .into_iter()
        .next()
        .expect("the schedule");
    fire(&advanced).await;
    store
        .save_event_marking_inbox(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user_turn(
                "",
                "the fire as the turn read it",
                Vec::new(),
            )),
            &[read.id],
            None,
        )
        .await
        .expect("the turn's stamp, by the id it read");

    let again = inbox
        .take_pending(session_id, &[], Utc::now())
        .await
        .expect("the next pause reads the inbox");
    let [again] = again.as_slice() else {
        panic!("the fire is still waiting: {again:?}");
    };
    assert_ne!(again.id, read.id);
    let InboxOrigin::Fire(facts) = &again.origin else {
        panic!("a fire: {again:?}");
    };
    assert_eq!(facts.occurrences, 2, "and it stands for both occurrences");
}

/// A deferred item shows when it runs next and why it waits, and both read back off the row.
#[tokio::test]
async fn a_deferred_item_shows_when_it_runs_next_and_why_it_waits() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let id = inbox
        .enqueue(item(session_id, InboxClass::Steer, "later"))
        .await
        .expect("enqueue")
        .id;
    let fresh = inbox.get(id).await.expect("get").expect("row");
    assert_eq!(
        (fresh.not_before, fresh.last_error.as_deref()),
        (None, None)
    );
    let carried = inbox
        .enqueue(item(session_id, InboxClass::Steer, "already read"))
        .await
        .expect("enqueue")
        .id;
    inbox
        .stamp_appended_after_rewrite(&[carried])
        .await
        .expect("stamp");
    let not_before = Utc::now() + chrono::Duration::minutes(5);
    let record = r#"{"type":"https://meka.bot/errors/provider-exhausted","status":503}"#;
    let deferred = inbox
        .defer_pending_for_test(&[id, carried], not_before, Some(record))
        .await
        .expect("defer");
    assert_eq!(
        deferred,
        vec![id],
        "a row already in the conversation is left alone and not named"
    );
    let waiting = inbox.get(id).await.expect("get").expect("row");
    assert_eq!(waiting.attempts, 1);
    assert_eq!(
        waiting.not_before.map(|at| at.timestamp()),
        Some(not_before.timestamp())
    );
    assert_eq!(waiting.last_error.as_deref(), Some(record));

    inbox
        .stamp_appended_after_rewrite(&[id])
        .await
        .expect("stamp");
    let appended = inbox.get(id).await.expect("get").expect("row");
    assert_eq!(
        appended.last_error, None,
        "a turn that carried it clears why the last one failed"
    );
    assert_eq!(
        appended.not_before, None,
        "and when it would have been tried next"
    );
}

/// A withdrawal records the error its caller says decided it, and nothing otherwise: a
/// give-up hands in the failed turn's, or the last attempt's when the ceiling decided, and a
/// cancel hands in none, so an earlier attempt's error is not read as the reason.
#[tokio::test]
async fn a_give_up_keeps_the_error_that_decided_it() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let at_once = inbox
        .enqueue(item(session_id, InboxClass::Steer, "first"))
        .await
        .expect("enqueue")
        .id;
    let decided = r#"{"type":"https://meka.bot/errors/provider","status":502}"#;
    inbox
        .withdraw(
            at_once,
            Some("waiting would not change that".to_string()),
            Some(decided.to_string()),
        )
        .await
        .expect("withdraw");
    let failed = inbox.get(at_once).await.expect("get").expect("row");
    assert_eq!(failed.last_error.as_deref(), Some(decided));
    assert_eq!(
        failed.failure.as_deref(),
        Some("waiting would not change that")
    );

    let at_the_ceiling = inbox
        .enqueue(item(session_id, InboxClass::Steer, "second"))
        .await
        .expect("enqueue")
        .id;
    let deferred_for = r#"{"type":"https://meka.bot/errors/provider-exhausted"}"#;
    inbox
        .defer_pending_for_test(&[at_the_ceiling], Utc::now(), Some(deferred_for))
        .await
        .expect("defer");
    inbox
        .withdraw(
            at_the_ceiling,
            Some("past the ceiling".to_string()),
            Some(deferred_for.to_string()),
        )
        .await
        .expect("withdraw");
    let expired = inbox.get(at_the_ceiling).await.expect("get").expect("row");
    assert_eq!(expired.last_error.as_deref(), Some(deferred_for));
    assert_eq!(
        expired.not_before, None,
        "and no next attempt is scheduled for an item given up on"
    );

    let canceled = inbox
        .enqueue(item(session_id, InboxClass::Steer, "third"))
        .await
        .expect("enqueue")
        .id;
    inbox
        .defer_pending_for_test(&[canceled], Utc::now(), Some(deferred_for))
        .await
        .expect("defer");
    inbox
        .withdraw(canceled, Some("canceled".to_string()), None)
        .await
        .expect("withdraw");
    let canceled = inbox.get(canceled).await.expect("get").expect("row");
    assert_eq!(
        canceled.last_error, None,
        "a cancel decided nothing about the error, so none is shown as the reason"
    );
}

#[tokio::test]
async fn a_blank_body_is_refused_before_it_reaches_the_store() {
    let session_id = Uuid::new_v4();
    assert!(matches!(
        NewInboxItem::from_parts(session_id, InboxClass::Steer, None, "  \n"),
        Err(MekaError::EmptyPrompt)
    ));
}

#[tokio::test]
async fn pending_items_come_oldest_first_and_honor_their_class_and_wait() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let steer = inbox
        .enqueue(item(session_id, InboxClass::Steer, "first"))
        .await
        .expect("enqueue")
        .id;
    let followup = inbox
        .enqueue(item(session_id, InboxClass::Followup, "second"))
        .await
        .expect("enqueue")
        .id;
    let now = Utc::now();

    let interrupt = inbox
        .enqueue(item(session_id, InboxClass::Interrupt, "third"))
        .await
        .expect("enqueue")
        .id;
    let all = inbox
        .take_pending(session_id, &[], now)
        .await
        .expect("pending");
    assert_eq!(all.iter().map(|item| item.id).collect::<Vec<_>>(), vec![
        steer, followup, interrupt
    ]);
    let boundary = inbox
        .take_pending(session_id, &[InboxClass::Steer, InboxClass::Interrupt], now)
        .await
        .expect("pending at a boundary");
    assert_eq!(
        boundary.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![steer, interrupt]
    );
    assert!(
        inbox
            .has_pending(session_id, InboxClass::Interrupt, now, &[])
            .await
            .expect("has pending")
    );
    assert!(
        !inbox
            .has_pending(session_id, InboxClass::Interrupt, now, &[interrupt])
            .await
            .expect("has pending"),
        "an item the turn already carries is not news"
    );
    inbox
        .withdraw(interrupt, None, None)
        .await
        .expect("withdraw the interrupt");
    assert!(
        !inbox
            .has_pending(session_id, InboxClass::Interrupt, now, &[])
            .await
            .expect("has pending")
    );

    // A deferred item waits out `not_before`, then is offered again with the attempt counted.
    inbox
        .defer_pending_for_test(&[steer], now + chrono::Duration::minutes(5), None)
        .await
        .expect("defer");
    let soon = inbox
        .take_pending(session_id, &[], now)
        .await
        .expect("pending");
    assert_eq!(soon.iter().map(|item| item.id).collect::<Vec<_>>(), vec![
        followup
    ]);
    let later = inbox
        .take_pending(session_id, &[], now + chrono::Duration::minutes(6))
        .await
        .expect("pending later");
    assert_eq!(later.len(), 2);
    assert_eq!(later[0].attempts, 1, "the deferral counted an attempt");
}

/// A withdrawal written with the reset, and a rewind, both take an item's text out of the log
/// and offer the item again in the same write; a rewind leaves a delivered item delivered.
#[tokio::test]
async fn taking_an_items_text_out_of_the_log_offers_it_again_in_the_same_write() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let carried = inbox
        .enqueue(item(session_id, InboxClass::Steer, "carried"))
        .await
        .expect("enqueue")
        .id;
    let prompt = meka_base::conversation::Message::user_turn("", "hello", Vec::new());
    store
        .save_event_marking_inbox(
            session_id,
            &meka_base::conversation::Event::Append(prompt),
            &[carried],
            None,
        )
        .await
        .expect("save with stamp");
    let not_before = Utc::now() + chrono::Duration::seconds(30);
    store
        .save_event_resetting_inbox(
            session_id,
            &meka_base::conversation::Event::Repair {
                replaced_count: 1,
                messages: Vec::new(),
            },
            &[carried],
            not_before,
            None,
        )
        .await
        .expect("withdraw with reset");
    let row = inbox.get(carried).await.expect("get").expect("row");
    assert_eq!(row.state(), InboxState::Pending);
    assert!(
        inbox
            .take_pending(session_id, &[], Utc::now())
            .await
            .expect("pending")
            .is_empty(),
        "held back until the driver's wait has passed"
    );
    assert_eq!(
        store.load_events(session_id).await.expect("events").len(),
        2,
        "the withdrawal row is there"
    );

    // A rewind offers everything appended and undelivered again, and nothing delivered.
    let delivered = inbox
        .enqueue(item(session_id, InboxClass::Steer, "delivered"))
        .await
        .expect("enqueue")
        .id;
    let undelivered = inbox
        .enqueue(item(session_id, InboxClass::Followup, "undelivered"))
        .await
        .expect("enqueue")
        .id;
    store
        .save_event_marking_inbox(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user_turn(
                "",
                "again",
                Vec::new(),
            )),
            &[delivered],
            None,
        )
        .await
        .expect("save");
    inbox.mark_delivered(session_id).await.expect("deliver");
    store
        .save_event_marking_inbox(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user_turn(
                "",
                "later",
                Vec::new(),
            )),
            &[undelivered],
            None,
        )
        .await
        .expect("save");
    store
        .save_rewind(session_id, &meka_base::conversation::Event::Repair {
            replaced_count: 1,
            messages: Vec::new(),
        })
        .await
        .expect("rewind");
    assert_eq!(
        inbox
            .get(undelivered)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Pending,
        "its text left the log before any request carried it"
    );
    assert_eq!(
        inbox
            .get(delivered)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Delivered,
        "the model read it; a rewind does not unsay that"
    );
}

/// A withdrawal offers an item again though a request had delivered it: the conversation no
/// longer holds its words, so the delivery is unsaid with them.
#[tokio::test]
async fn a_withdrawal_offers_an_item_again_though_a_request_delivered_it() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let carried = inbox
        .enqueue(item(session_id, InboxClass::Followup, "carried"))
        .await
        .expect("enqueue")
        .id;
    store
        .save_event_marking_inbox(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user_turn(
                "",
                "hello",
                Vec::new(),
            )),
            &[carried],
            None,
        )
        .await
        .expect("save with stamp");
    inbox.mark_delivered(session_id).await.expect("deliver");
    assert_eq!(
        inbox.get(carried).await.expect("get").expect("row").state(),
        InboxState::Delivered
    );
    let not_before = Utc::now();
    store
        .save_event_resetting_inbox(
            session_id,
            &meka_base::conversation::Event::Repair {
                replaced_count: 1,
                messages: Vec::new(),
            },
            &[carried],
            not_before,
            None,
        )
        .await
        .expect("withdraw with reset");
    let row = inbox.get(carried).await.expect("get").expect("row");
    assert_eq!(
        (row.state(), row.delivered_at),
        (InboxState::Pending, None),
        "nothing of the delivery stands"
    );
    let offered = inbox
        .take_pending(session_id, &[], not_before)
        .await
        .expect("pending");
    assert_eq!(
        offered.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![carried],
        "offered again"
    );
}

#[tokio::test]
async fn delivery_stamps_only_what_was_appended_and_withdrawal_only_what_was_not() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let appended = inbox
        .enqueue(item(session_id, InboxClass::Steer, "in the log"))
        .await
        .expect("enqueue")
        .id;
    let waiting = inbox
        .enqueue(item(session_id, InboxClass::Steer, "not yet"))
        .await
        .expect("enqueue")
        .id;
    // The stamp travels with a conversation write; here the write is a user message.
    store
        .save_event_marking_inbox(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user_turn(
                "",
                "in the log",
                Vec::new(),
            )),
            &[appended],
            None,
        )
        .await
        .expect("save with stamp");
    assert_eq!(
        inbox
            .get(appended)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Appended
    );
    assert_eq!(
        inbox.get(waiting).await.expect("get").expect("row").state(),
        InboxState::Pending
    );

    let delivered = inbox.mark_delivered(session_id).await.expect("deliver");
    assert_eq!(ids(&delivered), vec![appended]);
    assert!(
        inbox
            .mark_delivered(session_id)
            .await
            .expect("deliver again")
            .is_empty(),
        "a delivered item is not delivered twice"
    );
    assert_eq!(inbox.pending_count(session_id).await.expect("count"), 1);

    assert_eq!(
        inbox
            .withdraw(appended, None, None)
            .await
            .expect("withdraw"),
        Withdrawal::Closed
    );
    assert_eq!(
        inbox
            .withdraw(waiting, Some("gave up".to_string()), None)
            .await
            .expect("withdraw"),
        Withdrawal::Withdrawn(Some(Box::new(
            inbox.get(waiting).await.expect("get").expect("row")
        )))
    );
    assert_eq!(
        inbox
            .withdraw(Uuid::new_v4(), None, None)
            .await
            .expect("withdraw"),
        Withdrawal::Missing
    );
    let row = inbox.get(waiting).await.expect("get").expect("row");
    assert_eq!(row.state(), InboxState::Withdrawn);
    assert_eq!(row.failure.as_deref(), Some("gave up"));
    assert!(inbox.list_open(session_id).await.expect("list").is_empty());
}

#[tokio::test]
async fn only_root_sessions_with_pending_items_have_work_for_a_driver() {
    let (store, root) = store_with_session().await;
    let inbox = store.inbox_store();
    let (child, _lock) = store
        .create_child_session_for_test(
            root,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("create child");
    inbox
        .enqueue(item(child, InboxClass::Steer, "for the worker"))
        .await
        .expect("enqueue");
    let now = Utc::now();
    assert!(
        inbox
            .sessions_with_work(now)
            .await
            .expect("work")
            .is_empty(),
        "a worker's items wait for its parent, not a driver"
    );
    inbox
        .enqueue(item(root, InboxClass::Followup, "for the root"))
        .await
        .expect("enqueue");
    assert_eq!(inbox.sessions_with_work(now).await.expect("work"), vec![
        root
    ]);
}

/// Items are put off as their caller read them, each only while it is still as read: one as read
/// is put off and counted once, a second put-off over the same read touching it no more; one taken
/// back since is not touched and not named; one another caller put off since, due again, is not
/// touched either, its attempts having moved.
#[tokio::test]
async fn an_item_is_put_off_as_read_only_while_it_is_still_as_it_was_read() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let as_read = inbox
        .enqueue(item(session_id, InboxClass::Followup, "as read"))
        .await
        .expect("enqueue")
        .id;
    let taken_back = inbox
        .enqueue(item(session_id, InboxClass::Followup, "taken back"))
        .await
        .expect("enqueue")
        .id;
    let moved = inbox
        .enqueue(item(session_id, InboxClass::Followup, "put off by another"))
        .await
        .expect("enqueue")
        .id;
    let read = inbox
        .take_pending(session_id, &[], Utc::now())
        .await
        .expect("read");
    assert_eq!(read.len(), 3);
    inbox
        .withdraw(taken_back, None, None)
        .await
        .expect("taken back");
    let due_again = Utc::now() - chrono::Duration::seconds(1);
    inbox
        .defer_pending_for_test(&[moved], due_again, None)
        .await
        .expect("put off by another");

    let not_before = Utc::now() + chrono::Duration::minutes(5);
    let deferred = inbox
        .defer_as_read(&read, not_before, None)
        .await
        .expect("put off");
    assert_eq!(ids(&deferred), vec![as_read]);
    let again = inbox
        .defer_as_read(&read, not_before, None)
        .await
        .expect("put off again");
    assert!(again.is_empty(), "{again:?}");

    let put_off = inbox.get(as_read).await.expect("get").expect("row");
    assert_eq!(put_off.attempts, 1, "{put_off:?}");
    assert_eq!(
        put_off.not_before.map(|at| at.timestamp()),
        Some(not_before.timestamp())
    );
    let withdrawn = inbox.get(taken_back).await.expect("get").expect("row");
    assert_eq!(withdrawn.state(), InboxState::Withdrawn, "{withdrawn:?}");
    assert_eq!(withdrawn.attempts, 0, "{withdrawn:?}");
    let other = inbox.get(moved).await.expect("get").expect("row");
    assert_eq!(other.attempts, 1, "{other:?}");
    assert_eq!(
        other.not_before.map(|at| at.timestamp()),
        Some(due_again.timestamp())
    );
}

/// The interrupts waiting for the sessions named, in one read: not a steer, not one put off, not
/// one taken back, and nothing of a session not named.
#[tokio::test]
async fn the_interrupts_waiting_for_the_sessions_named_are_read_at_once() {
    let (store, named) = store_with_session().await;
    let other = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let unnamed = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let inbox = store.inbox_store();
    let enqueue = |session, class, body| {
        let inbox = store.inbox_store();
        async move {
            inbox
                .enqueue(item(session, class, body))
                .await
                .expect("enqueue")
                .id
        }
    };
    let waiting = enqueue(named, InboxClass::Interrupt, "stop").await;
    enqueue(named, InboxClass::Steer, "a steer").await;
    let put_off = enqueue(named, InboxClass::Interrupt, "later").await;
    inbox
        .defer_pending_for_test(&[put_off], Utc::now() + chrono::Duration::minutes(5), None)
        .await
        .expect("put off");
    let taken_back = enqueue(other, InboxClass::Interrupt, "never mind").await;
    inbox
        .withdraw(taken_back, None, None)
        .await
        .expect("taken back");
    let elsewhere = enqueue(other, InboxClass::Interrupt, "stop there").await;
    enqueue(unnamed, InboxClass::Interrupt, "not asked").await;

    let found = inbox
        .pending_interrupts(&[named, other], Utc::now())
        .await
        .expect("read");
    assert_eq!(found, vec![(named, waiting), (other, elsewhere)]);
    assert_eq!(inbox.interrupt_reads_for_test(), (0, 1));
}

// What a write that changes items answers.

/// A write answers each row it changed, as it was before and as the write left it, and nothing
/// for a row it found already as it would leave it or an id no row has.
#[tokio::test]
async fn a_write_answers_only_the_rows_it_changed_as_they_were_and_as_it_left_them() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let waiting = inbox
        .enqueue(item(session_id, InboxClass::Steer, "waits"))
        .await
        .expect("enqueue")
        .id;
    let appended = inbox
        .enqueue(item(session_id, InboxClass::Steer, "already read"))
        .await
        .expect("enqueue")
        .id;
    let (_, stamped) = store
        .save_event_marking_inbox(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "already read",
            )),
            &[appended],
            None,
        )
        .await
        .expect("saved");
    assert_eq!(ids(&stamped), vec![appended]);

    let answered = inbox
        .stamp_appended_after_rewrite(&[waiting, appended, Uuid::new_v4()])
        .await
        .expect("stamped");
    let now = inbox.get(waiting).await.expect("get").expect("the row");
    assert_eq!(now.state(), InboxState::Appended);
    assert_eq!(
        answered,
        vec![ChangedItem {
            was: Some(InboxState::Pending),
            item: now,
        }],
        "the item that waited, as it was and as it is; nothing of the one already appended or \
         of an id no row has"
    );
}

/// A reset of an item a request delivered says it was delivered.
#[tokio::test]
async fn a_reset_of_a_delivered_item_says_it_was_delivered() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let id = inbox
        .enqueue(item(session_id, InboxClass::Followup, "read it"))
        .await
        .expect("enqueue")
        .id;
    store
        .save_event_marking_inbox(
            session_id,
            &meka_base::conversation::Event::Append(meka_base::conversation::Message::user(
                "read it",
            )),
            &[id],
            None,
        )
        .await
        .expect("saved");
    assert_eq!(
        ids(&inbox.mark_delivered(session_id).await.expect("delivered")),
        vec![id]
    );

    let reset = inbox.reset_pending(&[id], Utc::now()).await.expect("reset");
    let states: Vec<(Option<InboxState>, InboxState)> = reset
        .iter()
        .map(|changed| (changed.was, changed.item.state()))
        .collect();
    assert_eq!(states, vec![(
        Some(InboxState::Delivered),
        InboxState::Pending
    )]);
}

/// The read on either side of an inbox write runs only under the write lock: a transaction that
/// does not hold it is refused before anything is read, and one begun immediate holds it at once.
#[tokio::test]
async fn an_inbox_write_outside_the_write_lock_is_refused() {
    let (store, _) = store_with_session().await;
    let refused = store
        .connection
        .call(|connection| -> rusqlite::Result<()> {
            let transaction =
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
            changing(&transaction, &[], || Ok(()))?;
            transaction.commit()
        })
        .await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.to_string().contains("without holding the write lock")),
        "{refused:?}"
    );
    store
        .connection
        .call(|connection| -> rusqlite::Result<()> {
            let transaction =
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            changing(&transaction, &[], || Ok(()))?;
            transaction.commit()
        })
        .await
        .expect("an immediate transaction holds the write lock from its start");
}

/// A row one of whose columns holds another storage class than its own is left out of what a
/// write answers, and the write stands, for that row and for the rest.
#[tokio::test]
async fn a_row_that_cannot_be_read_is_left_out_of_a_writes_answer_and_the_write_stands() {
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let readable = inbox
        .enqueue(item(session_id, InboxClass::Steer, "reads"))
        .await
        .expect("enqueue")
        .id;
    let unreadable = inbox
        .enqueue(item(session_id, InboxClass::Steer, "does not read"))
        .await
        .expect("enqueue")
        .id;
    let raw = unreadable.to_string();
    store
        .connection
        .call(move |connection| {
            connection.execute("UPDATE inbox_items SET attempts = 'many' WHERE id = ?1", [
                raw,
            ])
        })
        .await
        .expect("a column of another class");

    let stamped = inbox
        .stamp_appended_after_rewrite(&[readable, unreadable])
        .await
        .expect("the stamp stands");
    assert_eq!(ids(&stamped), vec![readable]);
    let raw = unreadable.to_string();
    let appended_at: Option<String> = store
        .connection
        .call(move |connection| {
            connection.query_row(
                "SELECT appended_at FROM inbox_items WHERE id = ?1",
                [raw],
                |row| row.get(0),
            )
        })
        .await
        .expect("the row");
    assert!(
        appended_at.is_some(),
        "the write stands for the row it could not read"
    );
}

/// A write that would carry an item taken back since its writer read it writes nothing and names
/// the item, through the door for one row and the door for a round alike, and the item stays as
/// its withdrawal left it; made again without it, the write carries the rest. An item withdrawn
/// once its words were in the conversation refuses no write: its stamp is there already.
#[tokio::test]
async fn a_write_carries_no_item_taken_back_since_it_was_read() {
    use meka_base::conversation::{Event, Message};
    let (store, session_id) = store_with_session().await;
    let inbox = store.inbox_store();
    let enqueue = async |body: &str| {
        inbox
            .enqueue(item(session_id, InboxClass::Steer, body))
            .await
            .expect("enqueue")
            .id
    };
    let (stays, taken_back) = (enqueue("stays").await, enqueue("taken back").await);
    // Both read as pending by a turn, which builds its message on them; then one is taken back.
    let read = inbox
        .take_pending(session_id, &[], Utc::now())
        .await
        .expect("read");
    assert_eq!(read.len(), 2);
    assert!(matches!(
        inbox
            .withdraw(taken_back, None, None)
            .await
            .expect("withdraw"),
        Withdrawal::Withdrawn(Some(_))
    ));
    let rows = async || store.last_log_row(session_id).await.expect("the log reads");
    let before = rows().await;
    let carrying = Event::Append(Message::user_turn("", "both items", Vec::new()));

    let refused = store
        .save_event_marking_inbox(session_id, &carrying, &[stays, taken_back], None)
        .await;
    assert!(
        matches!(&refused, Err(MekaError::InboxItemsWithdrawn { items }) if items == &[taken_back]),
        "{refused:?}"
    );
    let refused = store
        .save_events_atomic_marking_inbox(
            session_id,
            vec![carrying.clone()],
            &[stays, taken_back],
            None,
        )
        .await;
    assert!(
        matches!(&refused, Err(MekaError::InboxItemsWithdrawn { items }) if items == &[taken_back]),
        "{refused:?}"
    );
    assert_eq!(rows().await, before, "a refused write wrote no row");
    let state = async |id| inbox.get(id).await.expect("get").expect("row");
    assert_eq!(state(stays).await.state(), InboxState::Pending);
    let withdrawn = state(taken_back).await;
    assert_eq!(
        (withdrawn.state(), withdrawn.appended_at),
        (InboxState::Withdrawn, None)
    );

    let (_, stamped) = store
        .save_event_marking_inbox(
            session_id,
            &Event::Append(Message::user_turn("", "the one that stays", Vec::new())),
            &[stays],
            None,
        )
        .await
        .expect("written without it");
    assert_eq!(ids(&stamped), vec![stays]);
    // A rewrite that carried a message to disk stamps what still waits, and never the other.
    let stamped = inbox
        .stamp_appended_after_rewrite(&[stays, taken_back])
        .await
        .expect("stamp");
    assert!(stamped.is_empty(), "{stamped:?}");
    assert_eq!(state(taken_back).await.appended_at, None);
    assert!(inbox.mark_delivered(session_id).await.is_ok());
    assert_eq!(state(taken_back).await.state(), InboxState::Withdrawn);

    // The words of `stays` are in the conversation: a stamp by its id touches nothing from here
    // on, withdrawn or not, and a write that names it is no write of an item taken back.
    store
        .run_sql_for_test(&format!(
            "UPDATE inbox_items SET withdrawn_at = '{}' WHERE id = '{stays}'",
            Utc::now().to_rfc3339()
        ))
        .await;
    store
        .save_event_marking_inbox(session_id, &carrying, &[stays], None)
        .await
        .expect("an item in the conversation already refuses nothing");
}
