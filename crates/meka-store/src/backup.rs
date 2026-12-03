//! The copy taken before a migration, and the pruning of older copies.

use super::*;

/// Copy the store aside before [`migrations::apply`] touches it, returning where it went.
///
/// `VACUUM INTO` rather than a file copy: it is atomic against concurrent writers, produces a
/// defragmented image rather than one that may span a live WAL, and carries `user_version` across,
/// so restoring the copy yields a store that identifies itself as the version it was and migrates
/// once when next opened. Lives here rather than in [`migrations`] because it is a question about
/// the store *file* (a path, a mode) and because that module is deliberately kept clear of Meka's
/// own code.
///
/// Kept rather than cleaned up on success. It is the user's undo, and deleting it the moment the
/// migration works removes the safety net exactly when they might still want it.
///
/// Written to a staging name and renamed into place, so the name the docs tell people to restore
/// either does not exist or is a complete copy. `VACUUM INTO` does not unlink its output when a
/// write fails partway, and the file it leaves (a zeroed page-1 header) opens cleanly as an
/// *empty database* that passes `integrity_check`; a retry would step past it to `.bak.1` and
/// leave the empty one wearing the documented name. Staging plus rename removes that whole class
/// rather than special-casing it.
pub(super) fn back_up_before_migrating(
    connection: &rusqlite::Connection,
    database_path: &Path,
    from: u32,
) -> Result<Option<PathBuf>> {
    // Nothing to preserve: an in-memory store is created empty by this very process.
    if database_path == Path::new(":memory:") {
        return Ok(None);
    }
    let target = free_backup_path(database_path, from)?;
    let staging = staging_path(&target);
    // `create_new` rather than `create`: it fails rather than following a symlink or truncating
    // something already there, and it is what makes the mode below a guarantee instead of a hope.
    // The mode matters because this file holds every credential and every conversation the store
    // does, and SQLite would otherwise create it at `0644 & ~umask` and leave it that way for as
    // long as the copy takes. `Store::open` pre-touches the main database at `0600` for
    // exactly this reason; the backup gets the same treatment.
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&staging).map_err(|error| {
        MekaError::Database(format!(
            "failed to create the pre-migration backup at '{}': {}. Nothing has been changed",
            staging.display(),
            error
        ))
    })?;

    // Bound rather than interpolated, so a data directory containing a quote is not a broken
    // statement. `VACUUM INTO` accepts a parameter here, and writes into the empty file just made.
    let Some(staging_text) = staging.to_str() else {
        remove_partial_backup(&staging);
        return Err(MekaError::Database(format!(
            "cannot write the pre-migration backup to '{}': the path is not valid UTF-8. Nothing \
             has been changed. Set `MEKA_DATA_DIR` to a path that is",
            staging.display()
        )));
    };
    if let Err(error) = connection.execute("VACUUM INTO ?1", rusqlite::params![staging_text]) {
        remove_partial_backup(&staging);
        return Err(MekaError::Database(format!(
            "failed to back the store up to '{}' before migrating: {}. Nothing has been changed",
            target.display(),
            error
        )));
    }
    // For platforms where the mode above is a no-op, and against a umask that somehow widened it.
    restrict_permissions(&staging, 0o600);
    // `VACUUM INTO` writes through the page cache and syncs nothing, and the rename below is what
    // makes the older copy prunable: a power loss between the two would leave the documented name
    // on a copy the disk never finished, with the one good copy already gone. The file first, then
    // the directory entry the rename made.
    if let Err(error) = sync_file(&staging) {
        remove_partial_backup(&staging);
        return Err(MekaError::Database(format!(
            "failed to sync the pre-migration backup at '{}': {error}. Nothing has been changed",
            staging.display()
        )));
    }
    std::fs::rename(&staging, &target).map_err(|error| {
        remove_partial_backup(&staging);
        MekaError::Database(format!(
            "failed to move the pre-migration backup into place at '{target}': {error}. Nothing \
             has been changed",
            target = target.display(),
        ))
    })?;
    if let Some(directory) = target.parent()
        && let Err(error) = sync_directory(directory)
    {
        // Not known to be on disk under its name, so no backup to keep, and the store is
        // unchanged: left in place, a directory that keeps refusing the sync would gain one more
        // whole copy on every start.
        remove_partial_backup(&target);
        return Err(MekaError::Database(format!(
            "failed to sync the directory of the pre-migration backup '{}': {error}. Nothing has \
             been changed",
            target.display()
        )));
    }
    Ok(Some(target))
}

/// Flush `path`'s bytes to the disk. Opened for writing, because Windows flushes only a handle
/// that may write; a read-only one is refused with access denied.
fn sync_file(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()
}

/// Flush the directory entries of `directory` to the disk, which is what makes a rename durable.
/// Windows has no directory sync and does not need one for a `MoveFileEx`.
fn sync_directory(directory: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(directory)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
        Ok(())
    }
}

/// What becomes of the copy [`back_up_before_migrating`] took for a migration that then failed.
///
/// Removed when the migration rolled back: the store is still what the copy holds, so the copy is a
/// second one of every conversation and credential, and each retry of a refusing step would leave
/// another beside it. Kept when the migration committed before failing, since it is then the only
/// way back. Either way the copies older than it stay, as a failed migration supersedes nothing.
pub(super) fn settle_copy_of_failed_migration(failure: &migrations::ApplyError, copy: &Path) {
    if let migrations::ApplyError::Committed(_) = failure {
        return;
    }
    if let Err(error) = std::fs::remove_file(copy) {
        tracing::warn!(
            "failed to remove the pre-migration backup '{copy}' of a migration that changed \
             nothing: {error}",
            copy = copy.display()
        );
    }
}

/// Remove the copies an earlier migration left, now that a fresher one is in place.
///
/// **Production reaches this only with a path [`back_up_before_migrating`] returned**, after the
/// rename has put a complete copy at that name; pruning before the copy landed would leave no
/// backup at all when the copy then fails (a path that is not valid UTF-8 is refused at
/// `staging.to_str()`).
///
/// One backup rather than one per release: the store holds every conversation and every memory, so
/// a copy per schema-changing upgrade is a full duplicate accumulating forever in a directory
/// nobody opens. The cost is that the copy kept is of the store *after* the migration before this
/// one, so a step that silently mis-converts and is followed by another schema-changing upgrade
/// takes the only pre-conversion copy with it. `upgrading.md` says the same to users.
///
/// Only names this module could have produced are touched; see [`is_backup_name`], which matches
/// what [`free_backup_path`] emits rather than "some digits". A `meka.db.mine.bak` someone parked
/// beside the store is not Meka's to delete. Names are compared through
/// [`std::ffi::OsStr::as_encoded_bytes`] rather than `to_string_lossy`, because lossy conversion
/// maps distinct names onto one string; every byte tested is ASCII, which cannot occur inside a
/// multi-byte sequence, so splitting on it is sound on both platforms.
///
/// Every failure is a `warn!` and nothing more, so a filesystem that will not let a file go cannot
/// turn a migration that worked into a refusal to start.
pub(super) fn prune_older_backups(database_path: &Path, keep: &Path) {
    let (Some(directory), Some(store_name), Some(keep_name)) = (
        database_path.parent(),
        database_path.file_name(),
        keep.file_name(),
    ) else {
        return;
    };
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            tracing::warn!(
                "failed to list '{directory}' to remove older pre-migration backups: {error}",
                directory = directory.display()
            );
            return;
        }
    };
    for entry in entries {
        // Not `.flatten()`. An entry that cannot be read is a question this cannot answer, and
        // skipping it is right, but silently is not, because the answer it stands in for is
        // "there may be a superseded copy still on disk".
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(
                    "failed to read an entry of '{directory}' while removing older pre-migration backups: \
                     {error}",
                    directory = directory.display()
                );
                continue;
            }
        };
        let name = entry.file_name();
        if name == keep_name || !is_backup_name(store_name, &name) {
            continue;
        }
        let path = entry.path();
        match std::fs::remove_file(&path) {
            Ok(()) => tracing::info!(
                "removed the superseded pre-migration backup '{path}'",
                path = path.display()
            ),
            Err(error) => tracing::warn!(
                "failed to remove the superseded pre-migration backup '{path}': {error}",
                path = path.display()
            ),
        }
    }
}
/// Whether `candidate` is a name [`free_backup_path`] could have produced for `store_name`.
///
/// `<store>.v<version>.bak`, optionally then `.<suffix>`. Both numbers are matched against what
/// that function can actually emit rather than against "some digits", because the two differ and
/// the difference is deletions: a `version` it renders through `Display` from a `u32` it is only
/// ever called with above zero, and a `suffix` from `1..1000`. So `.v0.`, `.v01.`, `.bak.0` and
/// `.bak.1000` are all shapes Meka cannot write, and a `meka.db.v1.bak.0` is somebody's own
/// zero-indexed archive rather than a copy this module left.
///
/// **One shape, tracking the writer.** If [`free_backup_path`] ever names copies differently, this
/// follows it and matches only the new name. Keeping the old one alongside would be a reader
/// tolerating what an older Meka wrote, which is the arrangement `migrations` exists to make
/// unnecessary, and there is no ledger for files sitting beside the store to convert them with. The
/// honest price of such a rename is that copies already on disk stop being recognized and are left
/// where they are, which errs toward keeping a file rather than deleting one.
///
/// A `.partial` is deliberately not a match. It is litter as well, but [`free_backup_path`] reads
/// its presence to step past a name it would otherwise reuse, and removing completed copies is the
/// whole of what this is for.
pub(super) fn is_backup_name(store_name: &std::ffi::OsStr, candidate: &std::ffi::OsStr) -> bool {
    let store = store_name.as_encoded_bytes();
    let candidate = candidate.as_encoded_bytes();
    let Some(rest) = candidate.strip_prefix(store) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix(b".v") else {
        return false;
    };
    let (version, rest) = split_digits(rest);
    // `from > 0` is guarded at the one call site, and `Display` never pads, so a leading zero and a
    // bare `0` are both names this module cannot have written.
    if !matches!(parse_number(version), Some(1..=u32::MAX)) {
        return false;
    }
    let Some(rest) = rest.strip_prefix(b".bak") else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let Some(rest) = rest.strip_prefix(b".") else {
        return false;
    };
    let (suffix, tail) = split_digits(rest);
    tail.is_empty() && matches!(parse_number(suffix), Some(1..MAX_BACKUP_SUFFIX))
}
/// The exclusive end of [`free_backup_path`]'s suffix range, named so the loop there and the match
/// in [`is_backup_name`] cannot drift apart.
pub(super) const MAX_BACKUP_SUFFIX: u32 = 1000;
/// Parse a run of ASCII digits exactly as `free_backup_path` rendered one, or `None`.
///
/// Rejects what `Display` cannot produce (nothing at all, a leading zero) and what a `u32` cannot
/// hold, so an absurdly long run of digits is a non-match rather than a wrap or a panic.
pub(super) fn parse_number(digits: &[u8]) -> Option<u32> {
    if digits.is_empty() || (digits.len() > 1 && digits.first() == Some(&b'0')) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}
/// Split a leading run of ASCII digits from the rest, for [`is_backup_name`]. Either half may be
/// empty; the caller decides which of those are acceptable.
pub(super) fn split_digits(bytes: &[u8]) -> (&[u8], &[u8]) {
    let end = bytes
        .iter()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(bytes.len());
    bytes.split_at(end)
}
/// Clear away a backup that never finished. Best-effort by design: the caller is already returning
/// an error that stops the migration, and failing to tidy up must not replace that error with a
/// less useful one. Leaving it behind is safe either way, because only a completed copy is ever
/// renamed onto the name the docs name.
pub(super) fn remove_partial_backup(staging: &Path) {
    if let Err(error) = std::fs::remove_file(staging) {
        tracing::debug!(
            "failed to remove the incomplete backup '{staging}': {error}",
            staging = staging.display()
        );
    }
}
/// `<store>.v<from>.bak`, or the first numbered variant whose name *and staging sibling* are both
/// unused.
///
/// Built through `OsString` rather than `format!` on a `String`, so a data directory whose name is
/// not valid UTF-8 still produces a path that names the file the user actually has.
///
/// Never reuses a name that exists. An earlier backup is the record of an earlier attempt, and a
/// migration that replaced it would destroy the copy taken before whatever failure made a second
/// attempt necessary.
///
/// **Both halves of the pair have to be free.** The copy is staged at `<name>.partial` and renamed
/// into place, so an abnormal exit between the two leaves a `.partial` behind. Checking only the
/// target then chooses that same name again, and `create_new` fails `EEXIST` on every subsequent
/// start: one interrupted upgrade wedges Meka permanently, which is the opposite of what staging
/// is for.
///
/// Exhaustion is an error rather than a fallback to the unsuffixed name. Returning the occupied
/// base is not safe here: the write is staged to `.partial` and finished with `std::fs::rename`,
/// which refuses nothing, where `VACUUM INTO` would refuse a non-empty target. A fallback would
/// silently overwrite the *oldest* backup, the one most likely to matter.
pub(super) fn free_backup_path(database_path: &Path, from: u32) -> Result<PathBuf> {
    let base = {
        let mut name = database_path.as_os_str().to_os_string();
        name.push(format!(".v{from}.bak"));
        PathBuf::from(name)
    };
    if is_free_pair(&base) {
        return Ok(base);
    }
    for suffix in 1..MAX_BACKUP_SUFFIX {
        let mut name = base.as_os_str().to_os_string();
        name.push(format!(".{suffix}"));
        let candidate = PathBuf::from(name);
        if is_free_pair(&candidate) {
            return Ok(candidate);
        }
    }
    Err(MekaError::Database(format!(
        "cannot name a pre-migration backup: '{}' and its {} numbered variants are all taken. \
         Nothing has been changed. Remove the old copies beside the store",
        base.display(),
        MAX_BACKUP_SUFFIX - 1
    )))
}
/// Whether both the backup name and the staging name it implies are unused.
pub(super) fn is_free_pair(target: &Path) -> bool {
    let staging = staging_path(target);
    is_free(target) && is_free(&staging)
}
/// Where a copy is written before it is renamed onto `target`.
///
/// One function so the caller and [`is_free_pair`] cannot disagree about the name, which is exactly
/// how the wedge above happens: the check looks at one path and the create at another.
pub(super) fn staging_path(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_os_string();
    name.push(".partial");
    PathBuf::from(name)
}
/// Whether nothing at all sits at this path, symlinks included.
///
/// `Path::exists` is the wrong question here: it follows symlinks, so it answers `false` for a
/// *dangling* one and this would hand back a name that is really a redirection.
/// `symlink_metadata` asks about the link rather than through it.
///
/// Staging already keeps `VACUUM INTO` off any such link, since it only ever touches `.partial` and
/// `rename` replaces a symlink rather than following it. This check is for the name: one occupied
/// by a link is still occupied, and handing it back would mean the log naming a file that is not
/// the one written.
pub(super) fn is_free(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err()
}

#[cfg(test)]
mod tests;
