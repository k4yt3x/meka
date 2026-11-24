use super::*;

/// Regression test for the umask-dependent permission bug: the session database file stores
/// OAuth tokens and MCP credentials, so it must be readable by the owner only (0600) and the
/// surrounding directory by the owner only (0700), regardless of the user's umask.
#[cfg(unix)]
#[tokio::test]
async fn session_db_file_mode() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let db_path = temp_dir.path().join("data").join("meka.db");

    let _manager = Store::open(
        &db_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open session");

    let db_mode = std::fs::metadata(&db_path)
        .expect("stat db")
        .permissions()
        .mode();
    assert_eq!(
        db_mode & 0o777,
        0o600,
        "db file should be 0600 (got {:o})",
        db_mode & 0o777
    );

    let dir_mode = std::fs::metadata(db_path.parent().expect("parent"))
        .expect("stat dir")
        .permissions()
        .mode();
    assert_eq!(
        dir_mode & 0o777,
        0o700,
        "data dir should be 0700 (got {:o})",
        dir_mode & 0o777
    );

    let lock_mode = std::fs::metadata(db_path.parent().expect("parent").join("locks"))
        .expect("stat lock dir")
        .permissions()
        .mode();
    assert_eq!(
        lock_mode & 0o777,
        0o700,
        "lock dir should be 0700 (got {:o})",
        lock_mode & 0o777
    );
}

/// Opening a fresh database while another connection holds its write lock must wait, and must
/// come out of it in WAL: converting a rollback journal takes an exclusive lock, and a database
/// left unconverted is a permanent contention problem, not a slow start.
///
/// What this does *not* isolate is the retry loop. `rusqlite` installs a five-second busy
/// timeout at open, so any hold shorter than that is waited out on the first attempt and the
/// retry never runs. The case the retry exists for is the one where SQLite declines to consult
/// the busy handler for this pragma at all -- observed at a couple of launches per few hundred,
/// and not reproducible on demand. So this pins the property (a contended open waits and gets
/// WAL) and the retry's own arm is covered by argument, not by a test.
///
/// The writer is a plain `rusqlite` connection holding `BEGIN EXCLUSIVE`, which is what an
/// unrelated process mid-transaction looks like from outside.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_open_waits_out_a_writer_instead_of_failing() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let db_path = temp_dir.path().join("meka.db");

    // A rollback-journal database with something in it, so the open below has a real conversion
    // to do rather than a no-op on an empty file.
    let blocker = rusqlite::Connection::open(&db_path).expect("open");
    blocker
        .execute_batch("CREATE TABLE placeholder (id INTEGER);")
        .expect("seed");
    blocker.execute_batch("BEGIN EXCLUSIVE;").expect("hold");

    let released = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(600));
        blocker.execute_batch("COMMIT;").expect("release");
    });

    let store = Store::open(
        &db_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("a contended first open must wait, not fail");
    released.join().expect("the writer thread finishes");

    let mode: String = store
        .connection
        .call(|connection| {
            connection.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
        })
        .await
        .expect("read the journal mode");
    assert_eq!(
        mode.to_lowercase(),
        "wal",
        "and must actually get WAL, not settle for the rollback journal"
    );
}

/// A transaction the store opens takes the write lock at `BEGIN`, so one that reads before it
/// writes waits out another process's writer. Opened deferred, it holds a read snapshot when it
/// comes to write, and SQLite refuses it at once, past the busy timeout. A second connection
/// stands in for the other process and holds the lock before the transaction begins; a write
/// that comes after the hold ends passes either way.
#[tokio::test]
async fn a_transaction_that_reads_before_it_writes_waits_for_another_writer() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    let store = Store::open(
        &database_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    let session = store
        .create_session(None, "p".to_string())
        .await
        .expect("create");
    let (held, holding) = std::sync::mpsc::channel();
    let writer = std::thread::spawn({
        let database_path = database_path.clone();
        move || {
            let other = rusqlite::Connection::open(&database_path).expect("second connection");
            other
                .execute_batch("BEGIN IMMEDIATE")
                .expect("the write lock");
            held.send(()).expect("say it is held");
            std::thread::sleep(std::time::Duration::from_millis(500));
            other.execute_batch("COMMIT").expect("let go");
        }
    });
    holding.recv().expect("the lock is held");
    store
        .connection
        .call(move |connection| -> rusqlite::Result<()> {
            let transaction = connection.transaction()?;
            transaction.query_row("SELECT count(*) FROM sessions", [], |row| {
                row.get::<_, i64>(0)
            })?;
            transaction.execute("UPDATE sessions SET title = 'renamed' WHERE id = ?1", [
                session.to_string(),
            ])?;
            transaction.commit()
        })
        .await
        .expect("the write waits for the other writer rather than failing");
    writer.join().expect("the other writer let go");
}

// End-to-end regression tests for `meka session list`'s title. These tests mock the complete
// pipeline that produces the `Title` column: build the turn-context block the agent actually
// sends, put it in front of a user prompt the way `agent::Agent::run_turn` does, persist the
// event, then call `list_sessions` and assert the title matches the raw user prompt. Any future
// change to `build_turn_context`'s output shape, `run_turn`'s message shape, the event
// encoding, `list_sessions`'s SQL or `title_of_first_user_row` that breaks the title will fail
// one of these tests.

// Child-session tests: parent→sub-agent linkage, cascade-on-delete, and `meka session list`
// filter behavior.

// MCP TokenStore tests. Exercise the methods backing `meka mcp login/logout`. In-memory DB
// keeps each case hermetic.

/// A store an older build is still running on is not migrated under it: the open that would
/// carry it forward refuses while another holder has it, and goes ahead once it is gone.
#[tokio::test]
async fn a_store_another_process_holds_is_not_migrated_under_it() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    let holder = Store::open(
        &database_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the first open builds the store");
    let head: i64 = holder
        .connection
        .call(|connection| {
            connection.query_row("SELECT * FROM pragma_user_version", [], |row| row.get(0))
        })
        .await
        .expect("a version");
    rusqlite::Connection::open(&database_path)
        .expect("open")
        .execute_batch(&format!("PRAGMA user_version = {}", head - 1))
        .expect("step the store back by its last, empty step");

    let Err(refused) = Store::open(
        &database_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    else {
        panic!("a store another holder has open was migrated under it");
    };
    assert!(
        refused.to_string().contains("another Meka process"),
        "{refused}"
    );

    drop(holder);
    let reopened = Store::open(
        &database_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("with nobody else on it, the store is carried forward");
    let version: i64 = reopened
        .connection
        .call(|connection| {
            connection.query_row("SELECT * FROM pragma_user_version", [], |row| row.get(0))
        })
        .await
        .expect("a version");
    assert_eq!(version, head);
}

/// Two hosts starting together against one unmigrated store. The schema lock is what makes the
/// loser re-read the winner's answer instead of acting on its own stale one, and a migration
/// applied twice is how a store gets a duplicated column or a half-converted table.
///
/// Spawned rather than `join!`ed, and that is not a style choice. `initialize_schema` holds a
/// *blocking* file lock across an `await`, so two opens driven by one task deadlock: the second
/// blocks the thread that the first needs in order to be polled again and release. Separate
/// tasks put them on separate workers, which is also what two real hosts are.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_hosts_opening_one_unmigrated_store_migrate_it_once() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    {
        let connection = rusqlite::Connection::open(&database_path).expect("open");
        connection
            .execute_batch(crate::store::migrations::baseline_for_test())
            .expect("the baseline builds");
    }

    let one = tokio::spawn({
        let database_path = database_path.clone();
        async move {
            Store::open(
                &database_path,
                &Default::default(),
                meka_base::clock::Clock::system(),
            )
            .await
        }
    });
    let other = tokio::spawn({
        let database_path = database_path.clone();
        async move {
            Store::open(
                &database_path,
                &Default::default(),
                meka_base::clock::Clock::system(),
            )
            .await
        }
    });
    let first = one
        .await
        .expect("the task finishes")
        .expect("one host opens");
    let second = other
        .await
        .expect("the task finishes")
        .expect("the other host opens too");

    let version: i64 = first
        .connection
        .call(|connection| {
            connection.query_row("SELECT * FROM pragma_user_version", [], |row| row.get(0))
        })
        .await
        .expect("a version");
    assert!(version > 0, "the store was migrated");
    // One migration, not two: a second pass would have tried to add columns that now exist.
    let claim_columns: i64 = second
        .connection
        .call(|connection| {
            connection.query_row(
                "SELECT count(*) FROM pragma_table_info('schedules') WHERE name = 'claimed_by'",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("column count");
    assert_eq!(claim_columns, 1);
}

/// A store call is work a paused tokio clock can see. A wait on the connection's own thread
/// is not, and with a timer pending elsewhere the clock would jump to it during the call: an
/// hour, here, in which nothing happened.
#[tokio::test(start_paused = true)]
async fn a_store_call_does_not_move_a_paused_clock() {
    let clock = Clock::following_tokio_for_test(
        chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .expect("a fixed instant")
            .with_timezone(&chrono::Utc),
    );
    let store = Store::with_clock_for_test(clock.clone()).await;
    let timer = tokio::spawn(tokio::time::sleep(std::time::Duration::from_secs(60 * 60)));
    tokio::task::yield_now().await;
    let before = clock.now();

    let id = store
        .create_session(None, "test-profile")
        .await
        .expect("create");
    let session = store
        .session_info(id)
        .await
        .expect("read")
        .expect("the row reads back");

    assert_eq!(clock.now(), before, "the clock moved during the calls");
    assert_eq!(session.created_at, before.to_rfc3339());
    assert!(!timer.is_finished(), "the hour's timer fired");
}

/// Opening a store waits for its connection's thread too, and a second store opened while a
/// timer is pending must not move the clock the first one reads: two runtimes on one clock are
/// how a test stands in for two processes.
#[tokio::test(start_paused = true)]
async fn opening_a_store_does_not_move_a_paused_clock() {
    let clock = Clock::following_tokio_for_test(
        chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .expect("a fixed instant")
            .with_timezone(&chrono::Utc),
    );
    let timer = tokio::spawn(tokio::time::sleep(std::time::Duration::from_secs(60 * 60)));
    tokio::task::yield_now().await;
    let before = clock.now();

    let store = Store::with_clock_for_test(clock.clone()).await;

    assert_eq!(
        clock.now(),
        before,
        "the clock moved while the store opened"
    );
    assert_eq!(store.clock().now(), before);
    assert!(!timer.is_finished(), "the hour's timer fired");
}
