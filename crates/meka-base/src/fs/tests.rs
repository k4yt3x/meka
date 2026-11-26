/// A file named bare, as `meka session export` names its archive in the current directory, is
/// synced through the current directory rather than through an empty path no open accepts.
#[cfg(unix)]
#[test]
fn a_bare_file_name_is_named_by_the_current_directory() {
    assert_eq!(
        directory_of(Path::new("session-1.json")),
        Some(Path::new("."))
    );
    assert_eq!(
        directory_of(Path::new("/data/meka/session-1.json")),
        Some(Path::new("/data/meka"))
    );
    assert_eq!(directory_of(Path::new("/")), None);
}

use super::*;

/// A mode that could not be tightened is warned about: the file stays at the umask's mode,
/// which the user can act on and would otherwise never hear of.
#[cfg(unix)]
#[test]
fn a_failed_permission_restriction_is_warned_about() {
    let captured = crate::streams::capture::capture_logs(tracing::Level::WARN);

    let temp = tempfile::tempdir().expect("tempdir");
    restrict_permissions(&temp.path().join("absent"), 0o600);

    let logged = captured.logged();
    assert!(
        logged.contains("failed to stat") && logged.contains("absent"),
        "the failure is warned about by path: {logged:?}"
    );
}

/// The store root is created at 0700.
///
/// This is the only thing that runs on a delete-only path, and it runs before
/// [`crate::fs::write_file_atomic`] on every write path, so a `create_dir_all` taking the
/// umask left `<config>/skills` at 0755 permanently on a fresh install -- and a store's entry
/// names are exactly what it should not be publishing to every local user.
#[cfg(unix)]
#[test]
fn a_store_root_is_private() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("store");
    let guard = lock_store(&root).expect("lock a store that does not exist yet");

    let mode = |path: &std::path::Path| {
        std::fs::metadata(path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(&root), 0o700, "store root created world-listable");
    drop(guard);

    // Idempotent: locking an existing root neither fails nor loosens it.
    drop(lock_store(&root).expect("lock again"));
    assert_eq!(mode(&root), 0o700);
}
/// Claiming a store must not put anything inside it. Users keep skill stores in a git
/// repository, and a lock file there is a working-tree change Meka had no reason to make.
#[cfg(unix)]
#[test]
fn locking_a_store_leaves_nothing_behind_in_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("store");
    let guard = lock_store(&root).expect("lock");

    let entries: Vec<_> = std::fs::read_dir(&root)
        .expect("read store root")
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    assert!(
        entries.is_empty(),
        "locking the store created {entries:?} inside it"
    );
    drop(guard);
}
/// The claim is real, not merely file-free: a second acquisition waits for the first.
#[test]
fn a_store_lock_excludes_a_second_holder() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("store");
    let guard = lock_store(&root).expect("lock");

    let contender = {
        std::thread::spawn(move || {
            let taken = lock_store(&root).expect("second lock");
            drop(taken);
        })
    };

    // The contender cannot finish while the first lock is held.
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(
        !contender.is_finished(),
        "a second holder took the store lock while it was held"
    );
    drop(guard);
    contender.join().expect("contender");
}
#[test]
fn write_file_atomic_writes_content_and_no_tmp_left() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sub").join("config.toml");
    write_file_atomic(&path, "[x]\nk = 1\n").expect("atomic write");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read back"),
        "[x]\nk = 1\n"
    );
    // The temporary file must not be left behind after a successful write.
    let tmp = dir.path().join("sub").join("config.toml.tmp");
    assert!(!tmp.exists(), "temp file should not remain: {tmp:?}");
}
#[test]
fn write_file_atomic_overwrites_existing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "old contents that are LONGER than the new ones").expect("seed file");
    write_file_atomic(&path, "new\n").expect("atomic overwrite");
    assert_eq!(std::fs::read_to_string(&path).expect("read back"), "new\n");
}
/// A waiter must end up on whatever the path names when it wakes, not on what it queued on.
///
/// Replacing the target while a waiter is blocked on it leaves that waiter holding an unlinked
/// inode, free for the next arrival to lock the live one and enter alongside it. The identity
/// re-check in [`lock_path`] is what closes that window.
///
/// Pinned from the outside: while the woken waiter holds the lock, a third acquisition must
/// block. It does not if the waiter is holding the dead inode. The waiter also has to have
/// *waited*, or it reached `open` after the rename and never took the retake path at all.
#[test]
fn a_waiter_ends_up_holding_whatever_replaced_what_it_waited_for() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    fn open(path: &Path) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("target");
    std::fs::write(&path, b"first").expect("seed");

    let first = lock_path(&path, open).expect("first");

    // Queues on the inode that is about to be replaced.
    let waiter_holds = Arc::new(AtomicBool::new(false));
    let waiter_may_release = Arc::new(AtomicBool::new(false));
    let waiter = std::thread::spawn({
        let (path, holds, may_release) = (
            path.clone(),
            waiter_holds.clone(),
            waiter_may_release.clone(),
        );
        move || {
            let queued_at = std::time::Instant::now();
            let held = lock_path(&path, open).expect("waiter");
            let waited = queued_at.elapsed();
            holds.store(true, Ordering::SeqCst);
            while !may_release.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            drop(held);
            waited
        }
    });

    // Let it block, then publish a new inode over the one it is waiting on and release.
    std::thread::sleep(std::time::Duration::from_millis(150));
    let replacement = dir.path().join("replacement");
    std::fs::write(&replacement, b"second").expect("replacement");
    std::fs::rename(&replacement, &path).expect("publish a new inode");
    drop(first);

    while !waiter_holds.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // The waiter now holds what it believes is the lock. Prove it is the live one.
    let contender = std::thread::spawn(move || drop(lock_path(&path, open).expect("contender")));
    std::thread::sleep(std::time::Duration::from_millis(250));
    let contender_got_in = contender.is_finished();

    waiter_may_release.store(true, Ordering::SeqCst);
    let waited = waiter.join().expect("waiter");
    contender.join().expect("contender");

    // Without this the test can pass for the wrong reason: a waiter slow enough to reach `open`
    // after the rename locks the live inode first time and never exercises the retake at all.
    assert!(
        waited >= std::time::Duration::from_millis(100),
        "the waiter took {waited:?}, so it never queued on the inode that was replaced"
    );
    assert!(
        !contender_got_in,
        "a third acquisition took the lock while the waiter held it, so the waiter is holding \
             an inode that is no longer at the path"
    );
}
/// Concurrent writers of one path must not splice their contents together.
///
/// A fixed `<file>.tmp` is shared by every writer: both `open(O_TRUNC)` the same inode, both
/// write from offset zero, and whoever renames last publishes a mixture of the two as a
/// success. Reproduced before the fix at 4 MiB against 64 KiB; the sizes here are the same
/// shape, small enough to stay quick.
#[test]
fn write_file_atomic_never_publishes_two_writers_spliced_together() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("contended.txt");
    let long = "A".repeat(512 * 1024);
    let short = "B".repeat(4 * 1024);

    for _ in 0..40 {
        std::thread::scope(|scope| {
            for content in [&long, &short] {
                let path = &path;
                scope.spawn(move || {
                    write_file_atomic(path, content).expect("write");
                });
            }
        });
        let published = std::fs::read_to_string(&path).expect("read back");
        assert!(
            published == long || published == short,
            "published a splice: {} bytes, {} A and {} B",
            published.len(),
            published.matches('A').count(),
            published.matches('B').count(),
        );
    }
    // And no temp files are left behind by a run that succeeded.
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
}
/// An existing file's mode is preserved, but never left looser than 0600.
///
/// Two failures meet here. Handing the target the temp's fresh 0600 unconditionally re-modes a
/// file Meka did not create. Carrying the existing mode across verbatim is worse: it leaves a
/// hand-written `Authorization` header in a world-readable `config.toml` after any ordinary
/// `meka mcp` edit, because the write follows a dotfile manager's symlink out of Meka's 0700
/// directory and the group and other bits came with it. Narrowing keeps a deliberately tighter
/// mode and refuses a looser one.
#[cfg(unix)]
#[test]
fn write_file_atomic_never_leaves_a_rewritten_file_looser_than_0600() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    for (seeded, expected) in [
        (0o644, 0o600),
        (0o400, 0o400),
        (0o600, 0o600),
        (0o660, 0o600),
    ] {
        let path = dir.path().join(format!("f{seeded:o}.toml"));
        std::fs::write(&path, "old\n").expect("seed");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(seeded)).expect("chmod");

        write_file_atomic(&path, "new\n").expect("rewrite");

        assert_eq!(
            std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777,
            expected,
            "seeded {seeded:o}"
        );
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "new\n");
    }

    // A file Meka creates still gets the restrictive mode.
    let fresh = dir.path().join("fresh.toml");
    write_file_atomic(&fresh, "new\n").expect("create");
    assert_eq!(
        std::fs::metadata(&fresh)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}
/// Following a link out of Meka's tree must not re-mode the directory it lands in.
///
/// One `meka mcp disable` against a `config.toml` symlinked into `~/dotfiles` set that whole
/// directory to 0700, hiding every unrelated file in it. Observed.
#[cfg(unix)]
#[test]
fn write_file_atomic_does_not_tighten_a_directory_it_was_redirected_into() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let dotfiles = dir.path().join("dotfiles");
    std::fs::create_dir_all(&dotfiles).expect("dotfiles");
    std::fs::set_permissions(&dotfiles, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let target = dotfiles.join("config.toml");
    std::fs::write(&target, "old\n").expect("seed");
    let link = dir.path().join("config.toml");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");

    write_file_atomic(&link, "new\n").expect("write through the link");

    assert_eq!(
        std::fs::read_to_string(&target).expect("read"),
        "new\n",
        "the write must still land on the target"
    );
    assert_eq!(
        std::fs::metadata(&dotfiles)
            .expect("stat")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "a directory Meka was redirected into is not one it owns"
    );
}
// Unix-only: the body calls `std::os::unix::fs::symlink`, so without this the file does not
// compile on Windows at all -- taking out the `lint` and `test` jobs that CI now runs on the
// three-OS matrix, which is exactly the platform-only break that matrix was added to catch and
// which cannot be reproduced from a Linux workstation.
#[cfg(unix)]
#[test]
fn write_file_atomic_writes_through_a_symlink_instead_of_replacing_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("tracked.toml");
    let link = dir.path().join("config.toml");
    std::fs::write(&target, "old\n").expect("seed target");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");

    write_file_atomic(&link, "new\n").expect("atomic write through link");

    assert!(
        std::fs::symlink_metadata(&link)
            .expect("stat link")
            .file_type()
            .is_symlink(),
        "the link itself must survive the write"
    );
    assert_eq!(
        std::fs::read_to_string(&target).expect("read target"),
        "new\n",
        "the tracked file is what should have changed"
    );
}
/// A chain still resolves to the real file, and a cycle must not spin.
#[cfg(unix)]
#[test]
fn write_file_atomic_follows_a_symlink_chain_and_survives_a_cycle() {
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("real.toml");
    let middle = dir.path().join("middle.toml");
    let entry = dir.path().join("entry.toml");
    std::fs::write(&target, "old\n").expect("seed");
    std::os::unix::fs::symlink(&target, &middle).expect("link 1");
    std::os::unix::fs::symlink(&middle, &entry).expect("link 2");

    write_file_atomic(&entry, "new\n").expect("write through chain");
    assert_eq!(std::fs::read_to_string(&target).expect("read"), "new\n");

    // `a -> b -> a`: resolution gives up and the call still returns rather than hanging.
    let loop_a = dir.path().join("a.toml");
    let loop_b = dir.path().join("b.toml");
    std::os::unix::fs::symlink(&loop_b, &loop_a).expect("cycle a");
    std::os::unix::fs::symlink(&loop_a, &loop_b).expect("cycle b");
    let _ = write_file_atomic(&loop_a, "whatever\n");
}
#[cfg(unix)]
#[test]
fn write_file_atomic_sets_unix_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let parent = dir.path().join("meka");
    let path = parent.join("config.toml");
    write_file_atomic(&path, "x = 1\n").expect("atomic write");

    let file_mode = std::fs::metadata(&path)
        .expect("stat file")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        file_mode, 0o600,
        "config file should be 0600, got {file_mode:o}"
    );

    let dir_mode = std::fs::metadata(&parent)
        .expect("stat dir")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        dir_mode, 0o700,
        "config dir should be 0700, got {dir_mode:o}"
    );
}

/// A lock let go is free for whoever asks next, while other threads start processes: a child
/// holds a copy of every open descriptor from its fork until its `exec`, so a lock released only
/// by closing its file would stay held through that copy, and the next taker would be refused a
/// lock nobody holds. Paced on the spawning threads: the lock is taken and let go for as long as
/// they run.
#[cfg(unix)]
#[test]
fn a_file_lock_let_go_is_free_at_once_while_processes_are_spawned() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("session.lock");
    let spawners: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..64 {
                    let status = std::process::Command::new("/bin/sh")
                        .args(["-c", ":"])
                        .status()
                        .expect("spawn a shell");
                    assert!(status.success(), "{status}");
                }
            })
        })
        .collect();

    let mut taken = 0_u64;
    while spawners.iter().any(|spawner| !spawner.is_finished()) {
        let lock = try_lock_file(&path).expect("ask for the lock");
        assert!(
            lock.is_some(),
            "refused a lock nobody holds, after it was taken and let go {taken} times"
        );
        taken += 1;
    }
    for spawner in spawners {
        spawner.join().expect("the spawning thread ends");
    }
}
