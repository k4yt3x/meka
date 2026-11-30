//! Filesystem helpers with a security property: private directories born at the right mode,
//! files replaced atomically, file identity for lock retakes, and the file locks the config
//! directory, the skill store and each session hold.
//!
//! Three lock shapes live here side by side because three callers grew them separately; they are
//! one primitive with different waiting policies.

use std::{
    fs::{File, OpenOptions},
    path::Path,
};

use crate::error::{MekaError, Result};

/// Resolve `path` through a final-component symlink, leaving anything else untouched.
///
/// Returns `path` unchanged when it is not a link, when the link cannot be read, or when the target
/// is itself a link that leads nowhere useful: every failure mode falls back to writing where the
/// caller asked. A relative link target is joined onto the link's own directory, as the OS
/// resolves it.
///
/// Chains are followed to a small depth so a link-to-a-link still lands on the real file, with the
/// bound there to stop a cycle (`a -> b -> a`) spinning.
pub(crate) fn resolve_symlink_target(path: &Path) -> std::path::PathBuf {
    const MAX_LINK_DEPTH: usize = 8;

    let mut current = path.to_path_buf();
    for _ in 0..MAX_LINK_DEPTH {
        let is_link = std::fs::symlink_metadata(&current)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false);
        if !is_link {
            return current;
        }
        let Ok(target) = std::fs::read_link(&current) else {
            return current;
        };
        current = if target.is_absolute() {
            target
        } else {
            match current.parent() {
                Some(parent) => parent.join(target),
                None => return current,
            }
        };
    }
    tracing::warn!(
        "'{path}' is a symlink chain deeper than {MAX_LINK_DEPTH} links; writing to the link itself",
        path = path.display()
    );
    path.to_path_buf()
}
/// `(device, inode)` on Unix, `(volume serial, file index)` on Windows: what makes "the thing I
/// locked" and "the thing at this path" the same question.
pub(crate) type FileIdentity = (u64, u64);
/// Read the identity of an already-open file, from the descriptor rather than the path.
///
/// A platform that is neither Unix nor Windows gets a compile error here rather than a lock nothing
/// revalidates.
#[cfg(unix)]
pub(crate) fn file_identity(file: &std::fs::File) -> std::io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;

    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}
#[cfg(windows)]
pub(crate) fn file_identity(file: &std::fs::File) -> std::io::Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is plain data with no niche, so an all-zero value is a
    // valid one to hand out for filling.
    let mut information: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the handle is borrowed from a live `File` for the duration of the call, and the
    // pointer is to a stack local of exactly the type the call expects.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut information) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((
        u64::from(information.dwVolumeSerialNumber),
        (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow),
    ))
}
/// How many times [`lock_path`] will re-take a lock whose resource was replaced underneath it.
///
/// A retake costs one extra wait, and each one needs the resource to have been replaced while this
/// process was blocked on the previous inode. Bounded so a caller cannot wait forever on something
/// replacing the resource in a loop.
pub(crate) const MAX_LOCK_RETAKES: usize = 32;
/// An exclusive `flock` keyed to the inode currently at a path, so a lock can be taken on the
/// resource itself rather than on a file beside it.
///
/// Holding the open file is holding the lock: closing the descriptor releases it, on drop or when
/// the kernel reaps the process.
pub struct PathLock {
    _file: std::fs::File,
}
/// Take [`PathLock`] on `path`, opened by `open`, and prove afterwards that it is still the live
/// resource.
///
/// A waiter blocks on the inode it opened, and that inode can be removed and something else
/// recreated under the same name before it wakes. Re-reading the identity is what stops it holding
/// an unlinked inode nobody else can reach while the next arrival locks the replacement, each blind
/// to the other.
///
/// The window this closes is the wait, not the whole critical section: a replacement landing after
/// the check leaves the holder on the old inode with no way to notice, exactly as it would have
/// left a lock file that the same `rm -rf` deleted. Nothing here defends against that.
///
/// Each iteration blocks in the kernel rather than polling, and only repeats when the check fails.
pub(crate) fn lock_path(
    path: &Path,
    open: fn(&Path) -> std::io::Result<std::fs::File>,
) -> std::io::Result<PathLock> {
    for _ in 0..MAX_LOCK_RETAKES {
        let file = open(path)?;
        let held = file_identity(&file)?;
        file.lock()?;

        let live = open(path).and_then(|current| file_identity(&current));
        match live {
            Ok(live) if live == held => return Ok(PathLock { _file: file }),
            _ => drop(file),
        }
    }
    // Not `WouldBlock`, which promises the caller that nothing was attempted and a retry may work.
    // This call did block, repeatedly, and gave up.
    Err(std::io::Error::other(format!(
        "gave up locking '{}' after {} retakes; something is replacing it continuously",
        path.display(),
        MAX_LOCK_RETAKES
    )))
}
/// Open whichever inode carries the config lock.
///
/// The directory, not `config.toml`. Editors publish the file by `rename`, so a lock on the file
/// stops excluding anyone the moment its holder writes: the holder is left on an unlinked inode
/// while an arrival locks the replacement and enters a section the holder has not left.
/// `cli::mcp`'s `purge_server` would notice, revoking a credential over the network after
/// its write. A directory's inode survives every write beneath it, and locking one adds no file to
/// a tree people keep under version control.
#[cfg(unix)]
pub(crate) fn open_config_lock_target(directory: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(directory)
}
/// A file, because Windows locks are mandatory rather than advisory and `File::lock` takes the
/// whole byte range, so a lock on `config.toml` makes it unreadable to the read-modify-write
/// holding it (`ERROR_LOCK_VIOLATION` from `read_to_string` on the owning thread). `LockFileEx`
/// also rejects a directory handle with `ERROR_INVALID_PARAMETER`, leaving nowhere else to put it.
#[cfg(windows)]
pub(crate) fn open_config_lock_target(directory: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(directory.join(".config.toml.lock"))
}
/// Remove the temporary file a failed atomic write left behind; the write's own error is the one
/// the caller sees, so a failure here is only logged.
fn remove_temporary(temporary_path: &Path) {
    if let Err(error) = std::fs::remove_file(temporary_path) {
        tracing::debug!(
            "failed to remove the temporary file {temporary_path}: {error}",
            temporary_path = temporary_path.display()
        );
    }
}

/// Write `content` to `path` atomically: serialize to a `<name>.<pid>.<seq>.tmp` beside it,
/// `sync_all` the fd, then `rename` over the target. Also creates the parent directory (0700 on
/// Unix, unless a symlink redirected the write out of Meka's own tree) and holds the final file to
/// at most 0600 on Unix. Meka's own secrets live in the database, but an MCP server's `headers` and
/// `env` are the user's to fill and may hold one verbatim, so the file is kept off-limits to group
/// and other regardless of the user's umask or of what mode the target already had.
///
/// Not config-specific despite living here: the same durability and permission guarantees are what
/// the skill store under the config dir wants, so `meka skill` bodies go through it too.
///
/// A symlinked target is followed (see [`resolve_symlink_target`]), so writing through a
/// dotfile-manager link updates the tracked file instead of replacing the link.
///
/// For a directory in Meka's own tree, whose existing mode is tightened to 0700 on Unix; a path a
/// person chose goes through [`write_chosen_file`].
pub fn write_file_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    write_atomic(path, content, Directory::Mekas)
}

/// Write `content` to `path`, a place a person chose, as [`write_file_atomic`] writes: atomically,
/// through a symlinked target, the file at most 0600 on Unix and a missing directory created at
/// 0700, but an existing directory left at the mode it has. The directory is theirs: an export
/// into a shared project directory would otherwise take it from everyone the mode let in.
pub fn write_chosen_file(path: &Path, content: &str) -> std::io::Result<()> {
    write_atomic(path, content, Directory::Chosen)
}

/// Whose directory an atomic write lands in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Directory {
    /// Meka's own tree, which the write keeps at 0700 on Unix.
    Mekas,
    /// A place a person chose, whose mode is theirs.
    Chosen,
}

/// [`write_file_atomic`] and [`write_chosen_file`], for a directory owned as `directory` says.
fn write_atomic(
    path: &Path,
    content: &str,
    #[cfg_attr(
        not(unix),
        allow(unused_variables, reason = "only Unix has a mode to tighten")
    )]
    directory: Directory,
) -> std::io::Result<()> {
    use std::io::Write as _;

    // Follow a symlink to its target before choosing where to write.
    //
    // `rename(2)` replaces the directory entry, so renaming over a symlink destroys the link itself
    // rather than updating what it points at. Dotfile managers (stow, chezmoi, yadm) leave
    // `~/.config/meka/config.toml` as a link into a tracked repo, and one `meka mcp add` would
    // turn it into a plain file: the tracked copy goes stale, every later edit diverges from it,
    // and the next `stow --restow` silently reverts the lot. Resolving first keeps the write on
    // the file the user actually manages, and the atomicity below is unaffected because the temp
    // file is then created beside the *target*.
    //
    // Only the link itself is resolved, not the whole path: `canonicalize` would also resolve
    // symlinked parent directories, which changes where the temp file lands for no benefit here.
    let resolved = resolve_symlink_target(path);
    // Whether the write lands inside Meka's own tree, and is still landing there. The 0700
    // tightening below is a statement about a directory Meka owns, and following a link takes the
    // write somewhere it does not: with a dotfile manager's `~/dotfiles/config.toml`, one `meka mcp
    // disable` would re-mode the whole repository directory to 0700, leaving every unrelated file
    // in it newly hidden, a permission fact Meka never established and cannot restore. Consulted
    // only by the Unix mode-tightening branch below; there is no mode to tighten elsewhere, so
    // computing it on those targets is dead work the compiler rightly flags.
    #[cfg(unix)]
    let tightens = directory == Directory::Mekas && resolved.as_path() == path;
    let path = resolved.as_path();

    if let Some(parent) = path.parent() {
        // Create newly-missing parents already at 0700 to avoid the umask window left by
        // `create_dir_all` followed by `set_permissions`. `DirBuilderExt::mode` passes the mode
        // straight to `mkdir(2)`.
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(parent)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(parent)?;

        #[cfg(unix)]
        if tightens {
            use std::os::unix::fs::PermissionsExt;
            // Pre-existing dirs may have a different mode (e.g. user pre-created `~/.config` at
            // 0755). Best-effort tighten to 0700; failure here gets a warning rather than aborting
            // the write.
            if let Ok(metadata) = std::fs::metadata(parent) {
                let mut permissions = metadata.permissions();
                if permissions.mode() & 0o777 != 0o700 {
                    permissions.set_mode(0o700);
                    if let Err(error) = std::fs::set_permissions(parent, permissions) {
                        tracing::warn!(
                            "failed to tighten '{parent}' to 0700: {error}",
                            parent = parent.display()
                        );
                    }
                }
            }
        }
    }

    let file_name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name")
    })?;
    // Unique per writer, and created exclusively. A fixed `<file>.tmp` is shared by every writer of
    // the same path: both `open(O_TRUNC)` the same inode, both write from offset zero, and whoever
    // renames last publishes a byte-level splice of two documents as a success (4 MiB of one body
    // with 64 KiB of another laid over its front, renamed into place, `Ok(())` returned to both).
    // The pid separates processes and the counter separates threads within one; `create_new` is
    // what makes the pair a guarantee rather than a strong hope. `write_file_bytes` in
    // `meka_tools::file` carries the same pair for the same reason.
    static TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let (temporary_path, mut file) = loop {
        let mut tmp_name = file_name.to_os_string();
        tmp_name.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let candidate = path.with_file_name(tmp_name);
        match options.open(&candidate) {
            Ok(file) => break (candidate, file),
            // Only a name collision is worth retrying; anything else is the real error.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    // Every failure arm removes the temp file. A unique name means a leftover is never reused, so
    // without this each interrupted write leaves one behind for ever.
    let write = (|| -> std::io::Result<()> {
        file.write_all(content.as_bytes())?;
        file.sync_all()
    })();
    drop(file);
    if let Err(error) = write {
        remove_temporary(&temporary_path);
        return Err(error);
    }

    // An existing file keeps whatever mode it had, *narrowed* to at most 0600.
    //
    // Two failures meet here and only this rule avoids both. Handing the target the temp's fresh
    // 0600 unconditionally re-modes a file Meka did not create, which is wrong for a `config.toml`
    // a dotfile manager owns. But simply carrying the existing mode across is worse: it leaves a
    // hand-written `headers = { Authorization = "Bearer sk-..." }` sitting in a world-readable file
    // after any ordinary `meka mcp` edit, because the write follows the symlink out of Meka's 0700
    // directory and the group and other bits came along. Narrowing keeps a deliberately *tighter*
    // mode like 0400 and refuses to publish a looser one.
    //
    // Said out loud when it bites, because it is a change to something the user set.
    #[cfg(unix)]
    if let Ok(existing) = std::fs::metadata(path) {
        use std::os::unix::fs::PermissionsExt;
        let existing_mode = existing.permissions().mode() & 0o777;
        let narrowed = existing_mode & 0o600;
        if narrowed != existing_mode {
            tracing::warn!(
                "tightening '{path}' from {existing_mode:o} to {narrowed:o}; it may hold credentials",
                path = path.display()
            );
        }
        if let Err(error) =
            std::fs::set_permissions(&temporary_path, std::fs::Permissions::from_mode(narrowed))
        {
            tracing::warn!(
                "failed to set the mode of '{path}' on the replacement: {error}",
                path = path.display()
            );
        }
    }

    std::fs::rename(&temporary_path, path).inspect_err(|_| remove_temporary(&temporary_path))?;
    sync_parent_directory(path);
    Ok(())
}

/// Sync the directory that names `path`, after a rename installed it.
///
/// The data was synced before the rename; the directory entry that now names it was not, so a
/// power loss here could leave the name pointing at neither file. Best effort: the write itself is
/// done, and a directory that cannot be synced is not a reason to report it as failed. One
/// definition for both atomic writers, so neither is the one that forgets.
pub fn sync_parent_directory(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = directory_of(path)
        && let Err(error) = std::fs::File::open(parent).and_then(|directory| directory.sync_all())
    {
        let path = path.display();
        tracing::warn!("failed to sync the directory holding {path}: {error}");
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}
/// The directory that names `path`. A bare file name's parent is the empty path, which names the
/// current directory but cannot be opened as one.
#[cfg(unix)]
fn directory_of(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}
/// Create a directory (and any missing parents) born at mode 0700 on Unix. Avoids the umask window
/// that `create_dir_all` + later `set_permissions` would open: between `mkdir(2)` and `chmod(2)`,
/// the directory would be readable by other local users on a permissive umask.
/// `DirBuilderExt::mode` passes the mode straight to `mkdir`. Pre-existing directories keep their
/// mode; callers that need to tighten an already-existing dir should still follow up with
/// `restrict_permissions`.
#[cfg(unix)]
pub fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)
}
#[cfg(not(unix))]
pub fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}
/// Restrict a path's permissions on Unix. Best-effort: a failure is logged, because on some mounts
/// (`/tmp` under some overlay setups, NFS without proper support) `chmod` returns `EPERM` or
/// `EROFS`, and refusing to open the store is a strictly worse failure than leaving the file at
/// the umask-derived mode.
#[cfg(unix)]
pub fn restrict_permissions(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let mut permissions = metadata.permissions();
            permissions.set_mode(mode);
            if let Err(error) = std::fs::set_permissions(path, permissions) {
                tracing::warn!(
                    "failed to restrict '{path}' to mode {mode:o}: {error}",
                    path = path.display()
                );
            }
        }
        Err(error) => {
            tracing::warn!(
                "failed to stat '{path}' while restricting its permissions: {error}",
                path = path.display()
            );
        }
    }
}
#[cfg(not(unix))]
pub fn restrict_permissions(_path: &Path, _mode: u32) {
    // Windows ACLs inherit from the parent directory; leave alone.
}
/// Name of the sidecar lock file in a store root, which Windows needs because `LockFileEx` refuses
/// a directory handle. Ignored by discovery, which walks directories.
#[cfg(windows)]
pub(crate) const STORE_LOCK_FILE: &str = ".meka-store.lock";
/// An exclusive `flock` on one store root, held until dropped.
///
/// Taken on the root directory itself wherever the platform allows it, for the reason
/// `config::open_config_lock_target` gives; Windows alone still needs a file.
///
/// A skill write is read-modify-write: read `SKILL.md`, compose the new contents from what was
/// read, write it back. Nothing else serializes them across processes: `config.toml` has
/// [`crate::config::lock_config_file`] and sessions have `FileLock`, and without this two
/// `meka skill add` runs, or `meka serve` racing a CLI edit, each read the same file and the
/// loser's change vanishes with both reporting success. Memory needs none of this: its write is
/// one statement in one transaction, and SQLite serializes writers across processes.
///
/// Unique temp names in [`crate::fs::write_file_atomic`] stop the *splice*, where the published
/// file is a mixture of two documents. They cannot stop a lost update, because both writers are
/// behaving correctly at the file level and simply disagree about what was there.
pub(crate) struct StoreLock {
    _lock: crate::fs::PathLock,
}
/// Take [`StoreLock`] on `root`. Blocks until any other holder releases it.
///
/// Blocking rather than failing, for the reason [`crate::config::lock_config_file`] blocks: the
/// contended window is one small file write, and failing a `skill_write` because a `meka skill add`
/// happened to be in flight would trade a rare lost update for a common spurious error.
///
/// Must not nest. No path takes this twice, so there is no ordering to get wrong; a future caller
/// that wants to nest needs the depth counting [`crate::config::ConfigFileLock`] does.
pub(crate) fn lock_store(root: &std::path::Path) -> std::io::Result<StoreLock> {
    // 0700 straight from `mkdir(2)`, matching [`crate::fs::write_file_atomic`]. A plain
    // `create_dir_all` takes the umask, and this runs *before* that function on every write path
    // (and is the only thing that runs at all on a delete-only one, such as `skill_delete` or
    // `DELETE /v1/skills/{name}` against a store that does not exist yet), so a first-ever write
    // would leave `<config>/skills` at 0755 permanently, with the store's own entry names listable
    // to every local user.
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(root)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(root)?;

    // The root directory, for the reason `config::open_config_lock_target` gives: entries beneath
    // it are published by rename, so a lock on one stops excluding when its holder writes.
    #[cfg(unix)]
    let lock = crate::fs::lock_path(root, |path| std::fs::File::open(path))?;

    // `LockFileEx` rejects a directory handle with `ERROR_INVALID_PARAMETER` even when
    // `FILE_FLAG_BACKUP_SEMANTICS` opened it, so Windows locks a file inside the root instead.
    #[cfg(windows)]
    let lock = crate::fs::lock_path(&root.join(STORE_LOCK_FILE), |path| {
        std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
    })?;

    Ok(StoreLock { _lock: lock })
}
/// Refuse a store path that is a symlink, so a write stays inside the store it was aimed at.
///
/// [`crate::entry::validate_entry_name`] keeps a *name* from escaping the root, but it cannot see
/// what is already on disk under that name: a symlink planted at `<root>/<entry>` redirects the
/// write wherever it points, while the path Meka checked still looks local. Archives preserve
/// symlinks, so unpacking a downloaded skill bundle is enough to plant one, with no code execution
/// involved.
///
/// This matters because the skill store is writable at [`crate::permission::Permission::Read`],
/// whose whole contract is that nothing outside Meka's own directory changes. Following a symlink
/// out of the store breaks exactly that. Checked with `symlink_metadata`, which does not follow the
/// link.
pub(crate) fn reject_symlinked_path(path: &Path, noun: &str) -> std::result::Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            // Warned as well as returned. The error reaches the model, which will recover by
            // picking another name and say nothing more about it; but a symlink inside Meka's own
            // config directory is something the person running it should hear about once, since
            // they did not put it there by using Meka.
            tracing::warn!(
                "refusing to write through the symlinked {noun} path {path}",
                path = path.display()
            );
            Err(format!(
                "{} path {} is a symlink; refusing to write through it",
                noun,
                path.display()
            ))
        }
        // Absent is fine: the caller is about to create it. Any other stat error is left to the
        // write itself, which reports it with more context than a bare "could not stat".
        _ => Ok(()),
    }
}
/// RAII handle for an exclusive OS file lock in the store's lock directory. Holding this value
/// keeps the underlying descriptor open; dropping it unlocks the file and closes the FD, and the
/// kernel releases the `flock`/`LockFileEx` lock of a process that exits or panics. There is no
/// "stale lock" failure mode; even `SIGKILL` is safe.
///
/// Two things are locked this way: a session, so only one Meka is ever attached to a conversation,
/// and an account's credential, so only one Meka at a time is rotating its refresh token.
///
/// Holding the file is holding the claim, and the claim ends where the value is dropped.
pub struct FileLock {
    pub(super) file: File,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // Unlocked, not only closed: a child process holds a copy of the descriptor from its fork
        // until its `exec`, and a close releases the lock only once every copy is closed, so
        // whoever asks in that instant would be refused a lock nobody holds.
        if let Err(error) = self.file.unlock() {
            tracing::debug!("failed to unlock a lock file ahead of its close: {error}");
        }
    }
}
/// Open `path` (creating it) and take its exclusive `flock`.
///
/// `Ok(None)` means somebody else holds it; an `Err` means the question could not be asked at all
/// (an unwritable lock directory, descriptors exhausted), which is a different answer and callers
/// treat it differently.
///
/// A free function rather than a method because two stores need it: `meka_store::Store` locks
/// conversations, `meka_store::TokenStore` locks accounts, and both live in the same
/// directory.
pub fn try_lock_file(path: &std::path::Path) -> Result<Option<FileLock>> {
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|error| {
            MekaError::Database(format!(
                "failed to open lock file '{}': {}",
                path.display(),
                error
            ))
        })?;

    match file.try_lock() {
        Ok(()) => Ok(Some(FileLock { file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(MekaError::Database(format!(
            "failed to acquire lock '{}': {}",
            path.display(),
            error
        ))),
    }
}

#[cfg(test)]
mod tests;
