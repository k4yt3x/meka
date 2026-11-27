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
        meka_store::recall::RecallStore::open(&path, 100, store.clock().clone()).expect("recall");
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

fn empty_live_output() -> LiveOutput {
    LiveOutput::new(LiveOutputMode::Text)
}

/// The first chunk goes out immediately (a command that prints one line and exits must still
/// show it), and chunks inside the interval accumulate silently rather than being dropped.
#[test]
fn live_output_throttles_but_keeps_every_byte() {
    let start = std::time::Instant::now();
    let mut live = empty_live_output();

    assert_eq!(live.push("first\n", start).as_deref(), Some("first\n"));
    assert_eq!(
        live.push("swallowed\n", start + LIVE_OUTPUT_INTERVAL / 2),
        None,
        "a second chunk inside the interval must not produce an update",
    );
    assert_eq!(
        live.push("later\n", start + LIVE_OUTPUT_INTERVAL * 2)
            .as_deref(),
        Some("first\nswallowed\nlater\n"),
        "the throttled chunk must reappear in the next update, not be lost",
    );
}

/// The live view is capped, so a command that dumps far more than the cap doesn't make every
/// subsequent update carry the whole history. Cutting must land on a line boundary and must
/// never split a multi-byte character (slicing off one panics).
#[test]
fn live_output_trims_to_a_tail_on_a_line_boundary() {
    let start = std::time::Instant::now();
    let mut live = empty_live_output();
    // Multi-byte content so a naive byte-offset cut would panic rather than merely look wrong.
    let line = "ünïcödé filler line to push past the cap\n";
    let mut now = start;
    for _ in 0..(LIVE_OUTPUT_TAIL_BYTES / line.len() + 10) {
        now += LIVE_OUTPUT_INTERVAL * 2;
        live.push(line, now);
    }
    let tail = live
        .push("final\n", now + LIVE_OUTPUT_INTERVAL * 2)
        .expect("update");
    assert!(
        tail.len() <= LIVE_OUTPUT_TAIL_BYTES + line.len(),
        "tail should stay near the cap; got {} bytes",
        tail.len(),
    );
    assert!(tail.ends_with("final\n"), "the newest output must survive");
    assert!(
        tail.starts_with(line),
        "the cut must land at a line start; got {:?}",
        &tail[..line.len().min(tail.len())],
    );
}

/// Terminal mode appends into a buffer the client owns, so each send must carry only what has
/// arrived since the last one. Re-sending the running total (which is what text mode does)
/// would make the terminal show every line duplicated more times the longer the command ran.
#[test]
fn live_output_terminal_mode_sends_each_byte_once() {
    let start = std::time::Instant::now();
    let mut live = LiveOutput::new(LiveOutputMode::Terminal);

    assert_eq!(live.push("alpha\n", start).as_deref(), Some("alpha\n"));
    assert_eq!(
        live.push("beta\n", start + LIVE_OUTPUT_INTERVAL * 2)
            .as_deref(),
        Some("beta\n"),
        "the second send must not repeat the first chunk",
    );
    // Throttled chunks coalesce into the next send rather than being dropped or re-sent.
    assert_eq!(live.push("gamma\n", start + LIVE_OUTPUT_INTERVAL * 2), None);
    assert_eq!(
        live.push("delta\n", start + LIVE_OUTPUT_INTERVAL * 4)
            .as_deref(),
        Some("gamma\ndelta\n"),
    );
}

/// The throttle can swallow the final chunk of a command that exits right after printing. In
/// terminal mode the client's scrollback is the only copy of those bytes, so completion has to
/// flush them; in text mode the completion update re-sends everything anyway.
#[test]
fn live_output_terminal_mode_flushes_what_the_throttle_held_back() {
    let start = std::time::Instant::now();
    let mut live = LiveOutput::new(LiveOutputMode::Terminal);
    live.push("first\n", start).expect("first send");
    assert_eq!(live.push("last gasp\n", start), None, "inside the interval");
    assert_eq!(live.take_pending().as_deref(), Some("last gasp\n"));
    assert_eq!(live.take_pending(), None, "flushing twice would duplicate");

    let mut text_mode = LiveOutput::new(LiveOutputMode::Text);
    text_mode.push("buffered\n", start);
    assert_eq!(
        text_mode.take_pending(),
        None,
        "text mode's completion update carries the whole output already",
    );
}

/// The tail cap exists only because text mode re-sends its buffer every tick. Applying it to
/// terminal mode would silently drop output the client can no longer recover.
#[test]
fn live_output_terminal_mode_never_drops_output_to_the_tail_cap() {
    let start = std::time::Instant::now();
    let mut live = LiveOutput::new(LiveOutputMode::Terminal);
    let line = "x".repeat(1024) + "\n";
    let mut now = start;
    let mut delivered = String::new();
    let rounds = (LIVE_OUTPUT_TAIL_BYTES / line.len()) + 8;
    for _ in 0..rounds {
        now += LIVE_OUTPUT_INTERVAL * 2;
        if let Some(chunk) = live.push(&line, now) {
            delivered.push_str(&chunk);
        }
    }
    assert_eq!(
        delivered.len(),
        line.len() * rounds,
        "every byte must reach the client exactly once, past the text-mode cap",
    );
}
