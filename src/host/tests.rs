use super::*;

/// What a person typed is swept by the shorter of the two windows: an entry older than the
/// turn window goes, one younger stays, and with neither window set nothing is swept.
#[tokio::test]
async fn recall_is_swept_by_the_shorter_window() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let store = Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("a migrated store");
    let recall =
        crate::store::recall::RecallStore::open(&path, 100, store.clock().clone()).expect("recall");
    recall.append("ten days ago").expect("append");
    recall.append("three days ago").expect("append");
    let raw = rusqlite::Connection::open(&path).expect("open");
    for (line, days) in [("ten days ago", 10), ("three days ago", 3)] {
        raw.execute(
            "UPDATE recall_entries SET created_at = ?1 WHERE command_line = ?2",
            rusqlite::params![
                (chrono::Utc::now() - chrono::TimeDelta::days(days)).to_rfc3339(),
                line
            ],
        )
        .expect("date the entry");
    }
    let day = std::time::Duration::from_secs(86_400);

    sweep_expired(RetentionWindows::default(), &store)
        .await
        .expect("sweep");
    assert_eq!(recall.recent(0).expect("read").len(), 2);

    sweep_expired(
        RetentionWindows {
            sessions: Some(30 * day),
            turns: Some(7 * day),
        },
        &store,
    )
    .await
    .expect("sweep");
    assert_eq!(recall.recent(0).expect("read"), ["three days ago"]);
}

/// A host that stays up re-applies the windows on the hour; what aged since startup goes at
/// the next tick. The one path the startup sweep does not cover, so the wiring is the test.
#[tokio::test(start_paused = true)]
async fn the_hourly_sweeper_takes_what_aged_since_startup() {
    use meka_base::{
        conversation::{Event, Message},
        turn::{TurnEnding, TurnUsage},
    };

    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let turn = uuid::Uuid::new_v4();
    let long_ago = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    store
        .turn_store()
        .open_turn(
            session,
            turn,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            &long_ago,
        )
        .await
        .expect("open");
    store
        .save_event(session, &Event::Append(Message::user("old")), Some(turn))
        .await
        .expect("save");
    store
        .turn_store()
        .close_turn(
            turn,
            &TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                TurnUsage::default(),
            ),
        )
        .await
        .expect("close");
    store
        .run_sql_for_test(&format!(
            "UPDATE turns SET ended_at = '{long_ago}' WHERE id = '{turn}'"
        ))
        .await;
    store
        .save_event(
            session,
            &Event::CompactBoundary {
                summary: Message::user("summary"),
                replaced_count: 1,
                record: meka_base::conversation::CompactionRecord::for_test(),
                loaded_tools_snapshot: Default::default(),
                checklist_snapshot: Default::default(),
            },
            None,
        )
        .await
        .expect("boundary");
    assert_eq!(store.load_events(session).await.expect("load").len(), 2);

    let unset = spawn_expiry_sweeper(RetentionWindows::default(), store.clone());
    unset
        .await
        .expect("a sweeper with no window finishes at once");

    let sweeper = spawn_expiry_sweeper(
        RetentionWindows {
            sessions: None,
            turns: Some(std::time::Duration::from_secs(30 * 86_400)),
        },
        store.clone(),
    );
    // Polled once before the clock moves, so the task takes its immediate first tick now and
    // the advance below is what fires the hourly one. Advanced first, the interval is created
    // after the move and the hourly tick fires only if the clock auto-advances while a store
    // reply is awaited, which is a race the runtime wins or loses by platform.
    tokio::task::yield_now().await;
    tokio::time::advance(EXPIRY_SWEEP_INTERVAL).await;
    // The sweep runs on the store's own thread, so give the task a few turns to finish it.
    let mut remaining = 2;
    for _ in 0..50 {
        tokio::task::yield_now().await;
        remaining = store.load_events(session).await.expect("load").len();
        if remaining == 1 {
            break;
        }
    }
    sweeper.abort();
    assert_eq!(remaining, 1, "the boundary alone is left");
}
