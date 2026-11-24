use super::*;

/// A name already taken is stepped over rather than reused, so an earlier backup survives a
/// second attempt.
#[test]
fn a_backup_name_already_in_use_is_not_reused() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    assert_eq!(
        free_backup_path(&database_path, 1).expect("a free name"),
        temp_dir.path().join("meka.db.v1.bak"),
        "the unsuffixed name when nothing is there"
    );

    std::fs::write(
        temp_dir.path().join("meka.db.v1.bak"),
        b"an earlier attempt",
    )
    .expect("plant");
    assert_eq!(
        free_backup_path(&database_path, 1).expect("a free name"),
        temp_dir.path().join("meka.db.v1.bak.1")
    );
    std::fs::write(temp_dir.path().join("meka.db.v1.bak.1"), b"and another").expect("plant");
    assert_eq!(
        free_backup_path(&database_path, 1).expect("a free name"),
        temp_dir.path().join("meka.db.v1.bak.2")
    );
}

/// `Path::exists` follows symlinks and so reports `false` for a dangling one, which would hand
/// back a name that is really a redirection out of the data directory. The whole credential
/// store went with it when this was measured.
#[cfg(unix)]
#[test]
fn a_dangling_symlink_does_not_count_as_a_free_backup_name() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    let taken = temp_dir.path().join("meka.db.v1.bak");
    std::os::unix::fs::symlink(temp_dir.path().join("nowhere"), &taken).expect("symlink");
    assert!(
        !taken.exists(),
        "the premise: the link dangles, so `exists` says no"
    );

    assert_eq!(
        free_backup_path(&database_path, 1).expect("a free name"),
        temp_dir.path().join("meka.db.v1.bak.1"),
        "a dangling symlink occupies the name as surely as a file does"
    );
}

/// Debris from an interrupted upgrade must not wedge the next one.
///
/// The copy is staged at `<name>.partial`, so a crash between creating it and renaming it into
/// place leaves that file behind. Checking only the target name then reused it, `create_new`
/// failed `EEXIST`, and *every* later start refused with the store still unmigrated: one Ctrl-C
/// during an upgrade would brick Meka permanently.
#[test]
fn a_staging_file_left_by_a_crash_does_not_block_the_next_attempt() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    std::fs::write(
        temp_dir.path().join("meka.db.v1.bak.partial"),
        b"an interrupted copy",
    )
    .expect("plant the debris");

    assert_eq!(
        free_backup_path(&database_path, 1).expect("a usable name is still found"),
        temp_dir.path().join("meka.db.v1.bak.1"),
        "the pair is taken, so the next pair is used rather than failing forever"
    );
}

/// Running out of names is an error, not a fallback to the occupied one.
///
/// Returning the base name would be safe only if the write still went through `VACUUM INTO`,
/// which refuses a non-empty target. Staging moved the write to `.partial` and the final step
/// to `std::fs::rename`, which refuses nothing, so a fallthrough to the base name would
/// silently overwrite the *oldest* backup: the one most likely to be the one that mattered.
#[test]
fn running_out_of_backup_names_refuses_rather_than_overwriting_the_oldest() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    std::fs::write(
        temp_dir.path().join("meka.db.v1.bak"),
        b"the irreplaceable one",
    )
    .expect("plant");
    for suffix in 1..1000 {
        std::fs::write(
            temp_dir.path().join(format!("meka.db.v1.bak.{suffix}")),
            b"x",
        )
        .expect("plant");
    }

    let error = free_backup_path(&database_path, 1).expect_err("no name is available");
    assert!(
        error.to_string().contains("Nothing has been changed"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(temp_dir.path().join("meka.db.v1.bak")).expect("still there"),
        b"the irreplaceable one",
        "the oldest copy must survive"
    );
}

/// Best-effort, and both halves matter: it clears a copy that never finished, and it stays
/// quiet when there is nothing to clear, because the caller is already returning the error
/// that stopped the migration.
#[test]
fn an_incomplete_backup_is_cleared_and_a_missing_one_is_not_an_error() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let staging = temp_dir.path().join("meka.db.v1.bak.partial");
    std::fs::write(&staging, b"half a copy").expect("plant");
    remove_partial_backup(&staging);
    assert!(!staging.exists(), "the incomplete copy is gone");
    remove_partial_backup(&staging);
}

/// When no backup can be taken, the migration refuses and the store is left where it was.
///
/// Reached here by exhausting every name, which is the one way to make the copy impossible that
/// a test can force deterministically. A read-only data directory does not work, because
/// `Store::open` calls `restrict_permissions(parent, 0o700)` on the way in and widens
/// it back. Occupying the staging name with a directory does not work either, because
/// `free_backup_path` treats a taken `.partial` as a taken pair and steps past it.
#[tokio::test]
async fn a_migration_that_cannot_be_backed_up_refuses_and_changes_nothing() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    {
        let connection = rusqlite::Connection::open(&database_path).expect("open");
        connection
            .execute_batch(crate::store::migrations::baseline_for_test())
            .expect("a store with work pending");
    }
    std::fs::write(temp_dir.path().join("meka.db.v1.bak"), b"the oldest copy").expect("plant");
    for suffix in 1..1000 {
        std::fs::write(
            temp_dir.path().join(format!("meka.db.v1.bak.{suffix}")),
            b"x",
        )
        .expect("plant");
    }

    let error = Store::open(
        &database_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .err()
    .expect("the migration refuses rather than proceeding without a backup");
    assert!(
        error.to_string().contains("Nothing has been changed"),
        "{error}"
    );

    let connection = rusqlite::Connection::open(&database_path).expect("reopen");
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    assert_eq!(version, 0, "no migration ran");
    let old_column: i64 = connection
        .query_row(
            "SELECT count(*) FROM pragma_table_info('scheduled_jobs') WHERE name = 'gate_command'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(old_column, 1, "the conversion did not start");
    assert_eq!(
        std::fs::read(temp_dir.path().join("meka.db.v1.bak")).expect("still there"),
        b"the oldest copy",
        "and the existing copies are untouched"
    );
}

/// A store carried forward keeps a copy of what it was, without the user having asked.
///
/// The instruction the retired script's documentation had to give ("take a backup first") is
/// the one a user skips, and it is only needed on the one run that might go wrong. Doing it
/// here means it happened.
#[tokio::test]
async fn an_upgraded_store_leaves_a_copy_of_what_it_was() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    {
        // A store as an older Meka left one: the baseline shape, and nothing in `user_version`.
        let connection = rusqlite::Connection::open(&database_path).expect("open");
        connection
            .execute_batch(crate::store::migrations::baseline_for_test())
            .expect("the baseline builds");
    }

    let store = Store::open(
        &database_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("the store migrates on open");
    drop(store);

    let backup = temp_dir.path().join("meka.db.v1.bak");
    assert!(
        backup.exists(),
        "the pre-migration copy should be beside the store"
    );
    let copy = rusqlite::Connection::open(&backup).expect("the copy opens");
    let version: i64 = copy
        .query_row("SELECT * FROM pragma_user_version", [], |row| row.get(0))
        .expect("the copy has a version");
    assert_eq!(
        version, 0,
        "the copy must identify itself as what it was, so restoring it migrates once rather \
             than being mistaken for a current store"
    );
}

/// [`parse_number`]'s own contract, which its callers only partly exercise.
///
/// Both call sites reject zero themselves, so nothing downstream can tell `Some(0)` from `None`
/// here, and a mutation sweep found exactly that: widening the leading-zero guard's
/// `digits.len() > 1` to `>= 1`, which makes a bare `0` a non-match, survived the entire suite.
/// It is worth pinning anyway, because this function's job is to read back what `Display` wrote
/// and `Display` writes zero as `0`. A guard that is only correct because of who happens to
/// call it is the kind that drifts.
#[test]
fn a_number_is_parsed_exactly_as_display_would_have_written_it() {
    assert_eq!(parse_number(b"0"), Some(0), "`Display` writes zero as `0`");
    assert_eq!(parse_number(b"1"), Some(1));
    assert_eq!(parse_number(b"999"), Some(999));
    assert_eq!(
        parse_number(u32::MAX.to_string().as_bytes()),
        Some(u32::MAX)
    );
    assert_eq!(parse_number(b""), None, "no digits at all is not a number");
    assert_eq!(parse_number(b"01"), None, "`Display` never pads");
    assert_eq!(parse_number(b"007"), None);
    assert_eq!(
        parse_number(b"4294967296"),
        None,
        "one past `u32::MAX` is a non-match rather than a wrap"
    );
    assert_eq!(parse_number(b"99999999999999999999"), None);
}

/// Exactly which names this module will delete, stated as a table.
///
/// The cheapest guard on the whole change, and the one that matters most: everything else
/// decides *when* to prune, and this decides *what*. A match that is too generous deletes a
/// file Meka did not write, which is the one outcome the feature must never have.
///
/// `meka.db.vault.bak` earns its row. It is the near-miss the digit requirement exists for:
/// drop that requirement and `.v` followed by anything at all becomes a backup.
#[test]
fn only_names_this_module_writes_are_recognized_as_backups() {
    let store = std::ffi::OsStr::new("meka.db");
    let matches = |name: &str| is_backup_name(store, std::ffi::OsStr::new(name));

    for name in ["meka.db.v1.bak", "meka.db.v42.bak", "meka.db.v1.bak.7"] {
        assert!(matches(name), "{name} is a name free_backup_path builds");
    }
    for name in [
        "meka.db",
        "meka.db-wal",
        "meka.db-shm",
        "meka.db.mine.bak",
        // `.v` then a word, not a version.
        "meka.db.vault.bak",
        // Staging is deliberately spared: `free_backup_path` reads it to step past a name.
        "meka.db.v1.bak.partial",
        // A version or suffix has to be digits, and the suffix has to end the name.
        "meka.db.v.bak",
        "meka.db.v1.bak.",
        "meka.db.v1.bak.x",
        "meka.db.v1.bak.1.2",
        // Digits are not enough: these are shapes `free_backup_path` cannot emit, so a file
        // wearing one belongs to whoever made it. `.bak.0` is the near-miss that matters,
        // being how a person numbering their own archive from zero would name it.
        "meka.db.v1.bak.0",
        "meka.db.v0.bak",
        "meka.db.v01.bak",
        "meka.db.v1.bak.01",
        "meka.db.v1.bak.1000",
        "meka.db.v99999999999999999999.bak",
        // Another store's backup in a shared directory.
        "other.db.v1.bak",
        "notes.txt",
    ] {
        assert!(!matches(name), "{name} is not Meka's to delete");
    }
}

/// One copy survives an upgrade, not one per release.
///
/// The planted names are what a store carried through two earlier releases looks like, and they
/// also force the interesting interaction: `free_backup_path` steps past both to `.bak.2`, so
/// the copy being kept is *not* the name the older ones wear. A prune keyed to the name rather
/// than to the path would take the wrong file.
#[tokio::test]
async fn only_the_newest_pre_migration_copy_survives() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    {
        let connection = rusqlite::Connection::open(&database_path).expect("open");
        connection
            .execute_batch(crate::store::migrations::baseline_for_test())
            .expect("a store with work pending");
    }
    std::fs::write(temp_dir.path().join("meka.db.v1.bak"), b"older").expect("plant");
    std::fs::write(temp_dir.path().join("meka.db.v1.bak.1"), b"less old").expect("plant");

    drop(
        Store::open(
            &database_path,
            &Default::default(),
            meka_base::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open"),
    );

    let kept = temp_dir.path().join("meka.db.v1.bak.2");
    assert!(kept.exists(), "the copy just taken is the one that stays");
    assert!(
        !temp_dir.path().join("meka.db.v1.bak").exists()
            && !temp_dir.path().join("meka.db.v1.bak.1").exists(),
        "and the copies it supersedes are gone"
    );
    let copy = rusqlite::Connection::open(&kept).expect("the survivor opens");
    let version: i64 = copy
        .query_row("SELECT * FROM pragma_user_version", [], |row| row.get(0))
        .expect("the copy has a version");
    assert_eq!(version, 0, "and it is the real copy, not a planted file");
}

/// Everything else beside the store is left exactly as it was.
///
/// A data directory is the user's, and a migration that tidies it is a migration that deletes
/// something one day. The `.partial` is here because sparing it is load-bearing rather than
/// incidental: `free_backup_path` treats a taken staging name as a taken pair, which is what
/// makes it step to `.bak.1` below.
#[tokio::test]
async fn a_file_meka_did_not_write_is_left_alone() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    {
        let connection = rusqlite::Connection::open(&database_path).expect("open");
        connection
            .execute_batch(crate::store::migrations::baseline_for_test())
            .expect("a store with work pending");
    }
    let bystanders = [
        "meka.db.mine.bak",
        // `.v` with no version at all: the near-miss that a match without the digit
        // requirement swallows, which is why it is here and not only in the table test.
        "meka.db.v.bak",
        "meka.db.vault.bak",
        "other.db.v1.bak",
        "notes.txt",
        "meka.db.v1.bak.partial",
    ];
    for name in bystanders {
        std::fs::write(temp_dir.path().join(name), name.as_bytes()).expect("plant");
    }

    drop(
        Store::open(
            &database_path,
            &Default::default(),
            meka_base::clock::Clock::system(),
        )
        .await
        .expect("the store migrates on open"),
    );

    for name in bystanders {
        let path = temp_dir.path().join(name);
        assert_eq!(
            std::fs::read(&path).expect("still there").as_slice(),
            name.as_bytes(),
            "{name} is not Meka's to delete"
        );
    }
    assert!(
        temp_dir.path().join("meka.db.v1.bak.1").exists(),
        "and the copy stepped past the occupied staging name, as it always did"
    );
}

/// A prune that cannot delete is a warning, not a failed upgrade.
///
/// Driven directly rather than through `Store::open`, because open widens the data
/// directory back to `0700` on its way in (`restrict_permissions`), so a read-only parent
/// cannot be staged through it. The property under test belongs to the helper anyway: it must
/// return, having done what it could, whatever the filesystem says.
#[cfg(unix)]
#[test]
fn a_prune_that_cannot_delete_still_returns() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let directory = temp_dir.path().join("data");
    std::fs::create_dir(&directory).expect("create");
    let database_path = directory.join("meka.db");
    std::fs::write(&database_path, b"store").expect("plant");
    let keep = directory.join("meka.db.v2.bak");
    std::fs::write(&keep, b"newest").expect("plant");
    let doomed = directory.join("meka.db.v1.bak");
    std::fs::write(&doomed, b"older").expect("plant");

    let original = std::fs::metadata(&directory).expect("stat").permissions();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500))
        .expect("make it read-only");
    prune_older_backups(&database_path, &keep);
    std::fs::set_permissions(&directory, original).expect("restore so the tempdir can go");

    assert!(
        doomed.exists(),
        "it failed to delete, which is the point: it must not have panicked or unwound either"
    );
}

/// Nothing is pruned unless a fresh copy actually landed.
///
/// The failure this needs is a narrow one: it has to happen *after* `free_backup_path` has
/// chosen a name and *before* the rename, since anything earlier or later cannot tell a
/// prune-then-copy ordering from the copy-then-prune one. A store path that is not valid UTF-8
/// is exactly that: `back_up_before_migrating` gets as far as `staging.to_str()` and refuses
/// there, with a name already picked and no copy written.
///
/// Control flow is what enforces the ordering; this is what notices a rearrangement of it.
///
/// Linux, not `unix`: macOS validates filenames as UTF-8 in the kernel and answers `EILSEQ` to
/// a `create` for this name, so the store path this needs cannot be built there. The ordering
/// is still guarded on every platform by
/// [`a_failed_migration_keeps_the_copy_it_would_have_superseded`], which reaches the same
/// refusal through an unreadable config.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn nothing_is_pruned_when_no_fresh_copy_landed() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    let temp_dir = tempfile::tempdir().expect("tempdir");
    // A directory whose name is not valid UTF-8, so every path under it is not either.
    let mut name = OsString::from_vec(b"not-utf8-\xff".to_vec());
    name.push("");
    let directory = temp_dir.path().join(name);
    std::fs::create_dir(&directory).expect("create");
    let database_path = directory.join("meka.db");
    {
        let connection = rusqlite::Connection::open(&database_path).expect("open");
        connection
            .execute_batch(crate::store::migrations::baseline_for_test())
            .expect("a store with work pending");
    }
    let planted = directory.join("meka.db.v1.bak");
    std::fs::write(&planted, b"the only copy").expect("plant");

    let error = Store::open(
        &database_path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .err()
    .expect("a backup that cannot be written refuses the migration");
    assert!(
        error.to_string().contains("not valid UTF-8"),
        "the refusal should be the one this test aims at, not some other: {error}"
    );
    assert_eq!(
        std::fs::read(&planted).expect("still there"),
        b"the only copy",
        "a prune that ran before the copy landed would have left the user with none"
    );
}

/// A migration that fails leaves the copy it was going to supersede where it is.
///
/// The sibling of [`nothing_is_pruned_when_no_fresh_copy_landed`], guarding the other end of
/// the same ordering. That one proves nothing is pruned before a copy lands; this one proves
/// nothing is pruned before the migration those copies exist to undo has actually committed.
///
/// The failure driven here is the one the 0.43-to-0.44 upgrade actually hits: a `config.toml`
/// that will not parse leaves `sessions_name_their_provider` with a carried-forward session it
/// cannot name a profile for, so it refuses and rolls back. `apply` restores the store, but a
/// deleted file is not part of that transaction, so a prune that ran first would already have
/// taken the copy `upgrading.md` tells the user to fall back on -- and a retry, which is what
/// the guide's own instructions produce, would take the next one.
#[tokio::test]
async fn a_failed_migration_keeps_the_copy_it_would_have_superseded() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    {
        let connection = rusqlite::Connection::open(&database_path).expect("open");
        connection
            .execute_batch(crate::store::migrations::baseline_for_test())
            .expect("a store with work pending");
        connection
            .execute(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'now', 'now')",
                [],
            )
            .expect("a session that has to be given a profile");
    }
    let planted = temp_dir.path().join("meka.db.v1.bak");
    std::fs::write(&planted, b"the only copy").expect("plant");

    let error = Store::open(
        &database_path,
        &crate::store::migrations::Context::on_unreadable_config(),
        meka_base::clock::Clock::system(),
    )
    .await
    .err()
    .expect("a session that cannot be given a profile refuses the migration");
    assert!(
        error.to_string().contains("carried-forward"),
        "the refusal should be the one this test aims at, not some other: {error}"
    );
    assert_eq!(
        std::fs::read(&planted).expect("still there"),
        b"the only copy",
        "a prune that ran before the migration committed would have destroyed the copy the \
             failed upgrade tells the user to fall back on"
    );
}

/// A migration that rolls back leaves no copy of its own, since the store is still what that
/// copy holds, and the older copy stays: a step that refuses on every start would otherwise
/// leave a store-sized copy per start.
#[tokio::test]
async fn a_migration_that_rolls_back_leaves_no_copy_of_its_own() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    {
        let connection = rusqlite::Connection::open(&database_path).expect("open");
        connection
            .execute_batch(crate::store::migrations::baseline_for_test())
            .expect("a store with work pending");
        connection
            .execute(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES ('s', 'now', 'now')",
                [],
            )
            .expect("a session that has to be given a profile");
    }
    let planted = temp_dir.path().join("meka.db.v1.bak");
    std::fs::write(&planted, b"the earlier copy").expect("plant");

    for _ in 0..3 {
        let error = Store::open(
            &database_path,
            &crate::store::migrations::Context::on_unreadable_config(),
            meka_base::clock::Clock::system(),
        )
        .await
        .err()
        .expect("a session that cannot be given a profile refuses the migration");
        assert!(error.to_string().contains("carried-forward"), "{error}");
    }

    let mut copies: Vec<String> = std::fs::read_dir(temp_dir.path())
        .expect("readable")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.contains(".bak"))
        .collect();
    copies.sort();
    assert_eq!(copies, ["meka.db.v1.bak"]);
    assert_eq!(
        std::fs::read(&planted).expect("still there"),
        b"the earlier copy"
    );
}

/// A copy whose directory entry cannot be made durable is no backup, and the store is
/// unchanged, so the refusal takes the copy with it.
///
/// The directory may be written and searched but not read, so the copy, its sync and its
/// rename all succeed and only opening the directory to sync it is refused.
#[cfg(unix)]
#[test]
fn a_copy_whose_directory_sync_fails_goes_with_the_refusal() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let directory = temp_dir.path().join("data");
    std::fs::create_dir(&directory).expect("create");
    let database_path = directory.join("meka.db");
    let connection = rusqlite::Connection::open(&database_path).expect("open");
    connection
        .execute_batch("CREATE TABLE kept (value TEXT); INSERT INTO kept VALUES ('row');")
        .expect("a store with something to copy");

    let original = std::fs::metadata(&directory).expect("stat").permissions();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o300))
        .expect("make it unreadable");
    let outcome = back_up_before_migrating(&connection, &database_path, 1);
    std::fs::set_permissions(&directory, original).expect("restore so the tempdir can go");

    let error = outcome.expect_err("a directory that cannot be opened cannot be synced");
    assert!(
        error.to_string().contains("failed to sync the directory"),
        "the refusal should be the one this test aims at, not some other: {error}"
    );
    let copies: Vec<String> = std::fs::read_dir(&directory)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.contains(".bak"))
        .collect();
    assert!(copies.is_empty(), "{copies:?}");
}

/// The copy taken before a migration that committed and then failed stays, as the only way
/// back to the store it changed; the copy of a store a migration left unchanged goes.
#[test]
fn only_the_copy_of_an_unchanged_store_goes_with_its_failed_migration() {
    use crate::store::migrations::ApplyError;

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let copy = temp_dir.path().join("meka.db.v1.bak");
    std::fs::write(&copy, b"before").expect("plant");
    settle_copy_of_failed_migration(
        &ApplyError::Committed(MekaError::Database("committed".to_string())),
        &copy,
    );
    assert!(copy.exists(), "the copy of a changed store stays");
    settle_copy_of_failed_migration(
        &ApplyError::RolledBack(MekaError::Database("rolled back".to_string())),
        &copy,
    );
    assert!(!copy.exists(), "the copy of an unchanged store goes");
}

/// A directory that is not there at all is not an error, for the same reason.
#[test]
fn a_prune_with_nowhere_to_look_is_not_an_error() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let missing = temp_dir.path().join("gone").join("meka.db");
    prune_older_backups(
        &missing,
        &temp_dir.path().join("gone").join("meka.db.v1.bak"),
    );
}

/// A backup protects data that already exists, so neither a first run nor a subsequent one
/// leaves a copy: the first has nothing to lose, and the second has nothing to do. Copying on
/// every start would double the store on disk and make opening Meka cost more as the
/// conversation grows.
#[tokio::test]
async fn a_store_with_nothing_to_preserve_is_not_backed_up() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let database_path = temp_dir.path().join("meka.db");
    drop(
        Store::open(
            &database_path,
            &Default::default(),
            meka_base::clock::Clock::system(),
        )
        .await
        .expect("first open"),
    );
    drop(
        Store::open(
            &database_path,
            &Default::default(),
            meka_base::clock::Clock::system(),
        )
        .await
        .expect("second open"),
    );

    let copies: Vec<_> = std::fs::read_dir(temp_dir.path())
        .expect("readable")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".bak"))
        .collect();
    assert!(copies.is_empty(), "expected no backups, found {copies:?}");
}
