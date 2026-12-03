use super::*;

/// Calls queued behind a busy connection run in the order they were handed over, not in
/// whatever order the thread finds them.
#[tokio::test]
async fn queued_calls_run_in_the_order_they_were_handed_over() {
    use std::future::Future;

    let connection = Connection::open_in_memory().await.expect("open");
    connection
        .call(|connection| connection.execute_batch("CREATE TABLE t (n INTEGER)"))
        .await
        .expect("create");
    // Holds the thread until every call below is queued behind it. Each call hands its
    // closure over on its first poll, so polling them once, in order, queues them in order.
    let (release, gate) = mpsc::channel::<()>();
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let mut held = Box::pin(connection.call(move |_| gate.recv()));
    assert!(held.as_mut().poll(&mut context).is_pending());
    let mut queued: Vec<_> =
        (0..10)
            .map(|n| {
                Box::pin(connection.call(move |connection| {
                    connection.execute("INSERT INTO t (n) VALUES (?1)", [n])
                }))
            })
            .collect();
    for call in &mut queued {
        assert!(call.as_mut().poll(&mut context).is_pending());
    }
    release.send(()).expect("release");
    held.await.expect("held");
    for call in queued {
        call.await.expect("insert");
    }
    let order: Vec<i64> = connection
        .call(|connection| {
            let mut statement = connection.prepare("SELECT n FROM t ORDER BY rowid")?;
            let order = statement
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok::<_, rusqlite::Error>(order)
        })
        .await
        .expect("read");
    assert_eq!(order, (0..10).collect::<Vec<i64>>());
}

/// A closure's own error comes back as the closure's, not as a closed connection.
#[tokio::test]
async fn a_closure_s_error_comes_back_as_its_own() {
    let connection = Connection::open_in_memory().await.expect("open");
    let failed = connection
        .call(|connection| connection.execute_batch("SELECT * FROM missing"))
        .await;
    assert!(matches!(failed, Err(Error::Error(_))), "{failed:?}");
}

/// A closure that panics takes the connection's thread with it; every later call is told the
/// connection is closed rather than waiting forever.
#[tokio::test]
async fn a_panicking_closure_closes_the_connection() {
    let connection = Connection::open_in_memory().await.expect("open");
    let panicked = connection
        .call(|_| -> rusqlite::Result<()> { panic!("a closure that panics") })
        .await;
    assert!(
        matches!(panicked, Err(Error::ConnectionClosed)),
        "{panicked:?}"
    );
    let after = connection
        .call(|_| -> rusqlite::Result<()> { Ok(()) })
        .await;
    assert!(matches!(after, Err(Error::ConnectionClosed)), "{after:?}");
}

/// A database SQLite cannot open fails with SQLite's own error.
#[tokio::test]
async fn a_database_that_cannot_be_opened_fails_with_sqlite_s_error() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("missing").join("meka.db");
    let failed = Connection::open(&path).await;
    assert!(matches!(failed, Err(OpenError::Sqlite(_))), "{failed:?}");
}

/// A close answers once every call handed over before it has run, and every call after it, on any
/// clone, is told the connection is closed.
#[tokio::test]
async fn a_close_waits_for_every_call_before_it_and_refuses_every_call_after() {
    use std::future::Future;

    let connection = Connection::open_in_memory().await.expect("open");
    let clone = connection.clone();
    let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    // Handed over on its first poll, and held on the thread until the test lets it go.
    let (release, gate) = mpsc::channel::<()>();
    let mut held = Box::pin(connection.call({
        let ran = std::sync::Arc::clone(&ran);
        move |_| {
            let released = gate.recv();
            ran.store(true, std::sync::atomic::Ordering::SeqCst);
            released.map_err(|_| rusqlite::Error::InvalidQuery)
        }
    }));
    assert!(held.as_mut().poll(&mut context).is_pending());
    let mut closing = Box::pin(connection.close());
    assert!(
        closing.as_mut().poll(&mut context).is_pending(),
        "the close waits for the call handed over first"
    );
    release.send(()).expect("release");
    closing.await;
    assert!(
        ran.load(std::sync::atomic::Ordering::SeqCst),
        "the call handed over first had run"
    );
    held.await.expect("answered");
    let after = clone
        .call(|connection| connection.execute_batch("SELECT 1"))
        .await;
    assert!(matches!(after, Err(Error::ConnectionClosed)), "{after:?}");
    connection.close().await;
}
