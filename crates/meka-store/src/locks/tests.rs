use super::*;

/// Every in-memory `open()` mints a temp lock dir; unremoved, a few hundred `cargo test` runs
/// leave thousands of stray directories in the system temp dir.
#[tokio::test]
async fn in_memory_lock_dir_is_removed_when_the_last_clone_drops() {
    let store = Store::for_test().await;
    let lock_dir = store.lock_dir.clone();
    assert!(lock_dir.exists(), "open() should have created the lock dir");

    // A clone still holding it must keep the directory alive: sub-agents and tool builders
    // clone the store, and a lock taken through one of them has to keep working.
    let clone = store.clone();
    drop(store);
    assert!(
        lock_dir.exists(),
        "the dir must outlive the first clone to drop"
    );

    drop(clone);
    assert!(
        !lock_dir.exists(),
        "the last clone dropping should remove '{}'",
        lock_dir.display()
    );
}

/// The on-disk counterpart must survive: its `locks/` directory lives beside the database and
/// outlives the process.
#[tokio::test]
async fn on_disk_lock_dir_survives_the_manager() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let db_path = temp_dir.path().join("meka.db");
    let store = Store::open(
        &db_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open on-disk database");
    let lock_dir = store.lock_dir.clone();
    drop(store);
    assert!(
        lock_dir.exists(),
        "an on-disk lock dir must not be swept away with the store"
    );
}

#[tokio::test]
async fn session_locking_acquire_and_release() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("failed to create session");

    let lock = store
        .lock_session(session_id)
        .expect("failed to lock session");

    // While the lock handle is alive, a second attempt must fail.
    match store.lock_session(session_id) {
        Err(MekaError::SessionLocked(id)) => assert_eq!(id, session_id),
        other => panic!("expected SessionLocked, got {:?}", other.map(|_| "Ok(_)")),
    }

    // Dropping the handle releases the OS lock; re-acquisition succeeds.
    drop(lock);
    let _lock2 = store
        .lock_session(session_id)
        .expect("failed to re-acquire session lock after drop");
}

#[tokio::test]
async fn the_prune_removes_orphan_lock_files_and_leaves_live_and_stray_ones() {
    let store = Store::for_test().await;
    let live = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");

    let live_lock = store.lock_dir.join(format!("{live}.lock"));
    let orphan_lock = store.lock_dir.join(format!("{}.lock", Uuid::new_v4()));
    let stray = store.lock_dir.join("not-a-uuid.lock");
    std::fs::write(&live_lock, "").expect("write live lock");
    std::fs::write(&orphan_lock, "").expect("write orphan lock");
    std::fs::write(&stray, "").expect("write stray file");

    store.prune_orphan_lock_files().await;

    assert!(live_lock.exists(), "live session's lock file must be kept");
    assert!(!orphan_lock.exists(), "orphan lock file must be removed");
    assert!(stray.exists(), "non-UUID file must be left untouched");
}

/// The prune's own question, asked of the lock rather than inferred from a snapshot.
///
/// The old rule -- unlink any file whose id is not in the live set -- was justified by a
/// session's row being committed before its lock file is acquired. That constrains the
/// creator, not the sweeper: the `SELECT` can finish before a row commits while the `read_dir`
/// runs after that session's lock file exists. Against a running `meka serve`, 21 of 401 live
/// sessions lost their lock file, after which a second process attached to a session `serve`
/// still held and wrote a whole turn into it.
///
/// The id here is deliberately absent from `sessions`, which is exactly what a row-only rule
/// would call an orphan. Holding the lock is the only thing standing between it and deletion.
#[tokio::test]
async fn prune_spares_a_lock_file_that_is_held() {
    let store = Store::for_test().await;
    let unrecorded = Uuid::new_v4();
    let path = store.lock_dir.join(format!("{unrecorded}.lock"));
    let held = store.lock_session(unrecorded).expect("take the lock");

    store.prune_orphan_lock_files().await;
    assert!(
        path.exists(),
        "a file whose lock is held belongs to a live process, whatever the sessions table says"
    );

    // And the same file, once nobody holds it, is the garbage the sweep exists for.
    drop(held);
    store.prune_orphan_lock_files().await;
    assert!(!path.exists(), "an unheld orphan is still swept");
}

#[tokio::test]
async fn open_prunes_orphan_lock_files() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let db_path = temp_dir.path().join("meka.db");
    let lock_dir = temp_dir.path().join("locks");
    std::fs::create_dir_all(&lock_dir).expect("create locks dir");
    let orphan = lock_dir.join(format!("{}.lock", Uuid::new_v4()));
    std::fs::write(&orphan, "").expect("write orphan");

    // A fresh DB has no sessions, so the planted file is an orphan.
    let _manager = Store::open(
        &db_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open should succeed");
    assert!(
        !orphan.exists(),
        "open() must prune pre-existing orphan lock files"
    );
}

/// An in-memory store takes its lock directory with it when the last handle drops.
///
/// On-disk stores keep `locks/` beside the database, where it belongs; an in-memory one gets a
/// per-`open()` temp directory so concurrent tests cannot sweep each other's lock files. That
/// isolation is only free if something removes it, and nothing else ever will -- a developer's
/// temp directory otherwise collects one empty directory per store opened, forever.
#[tokio::test]
async fn an_in_memory_store_removes_its_temp_lock_directory() {
    let lock_dir = {
        let store = Store::for_test().await;
        let lock_dir = store.lock_dir.clone();
        assert!(
            lock_dir.is_dir(),
            "the store locks somewhere while it is open: {}",
            lock_dir.display()
        );
        // A handle taken from the store keeps the directory alive, which is the whole reason
        // the guard is behind an `Arc` rather than owned outright.
        let token_store = store.token_store();
        drop(store);
        assert!(
            lock_dir.is_dir(),
            "a live `TokenStore` still locks under it: {}",
            lock_dir.display()
        );
        drop(token_store);
        lock_dir
    };
    assert!(
        !lock_dir.exists(),
        "the last handle is gone, so nothing is left behind: {}",
        lock_dir.display()
    );
}
