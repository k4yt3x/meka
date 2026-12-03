//! The per-session workspace: where relative paths resolve from, and which roots a search sweeps.
//!
//! Its own module rather than a corner of `agent.rs` because every file-touching tool needs it and
//! nothing here needs an `Agent`: in `agent.rs` it would make `tools` depend on `agent` for a path
//! join, a cycle between the two largest modules in the tree.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

use crate::{paths::Directories, permission::Permission};

/// Per-session working directory, shared by reference between the agent, every file-touching tool,
/// the screen prompt, the `/cd` slash command, and the per-turn environment-context block.
/// `std::sync::RwLock` (rather than `tokio::sync::RwLock`) so the synchronous screen prompt can
/// read it without entering an async context; reads/writes are microseconds (a `PathBuf` clone or
/// replace), never held across `.await`. Poisoning is recovered through [`crate::sync`]: Meka never
/// panics with this lock held, so a poisoned lock is a separate bug that already fired, and serving
/// the stored path beats failing every later tool call.
#[derive(Clone)]
pub struct SharedCwd(Arc<RwLock<PathBuf>>);

impl SharedCwd {
    pub fn new(path: PathBuf) -> Self {
        Self(Arc::new(RwLock::new(path)))
    }

    pub fn get(&self) -> PathBuf {
        crate::sync::read(&self.0).clone()
    }

    pub fn set(&self, path: PathBuf) {
        *crate::sync::write(&self.0) = path;
    }
}

/// Resolve a tool-input path against the per-session [`SharedCwd`]. Absolute paths pass through
/// unchanged; relative paths are joined to the current cwd value. Tools use this at the top of
/// their `execute` methods to decouple from process `cwd`.
pub fn resolve_against_cwd(cwd: &SharedCwd, input: impl AsRef<std::path::Path>) -> PathBuf {
    let input = input.as_ref();
    if input.is_absolute() {
        input.to_path_buf()
    } else {
        cwd.get().join(input)
    }
}

/// Workspace roots beyond [`SharedCwd`]: an ACP client's `additionalDirectories`, and each
/// `--additional-workspace-directory` on the command line.
///
/// A separate handle rather than a field on `SharedCwd` because only the search tools, the
/// environment-context block and the write boundary care: widening [`resolve_against_cwd`] would
/// touch every file tool's constructor to serve them. `cwd` remains the base for relative paths,
/// per the ACP spec.
///
/// These expand discovery scope **and**, at [`crate::permission::Permission::Workspace`], the set
/// of roots a write may land under ([`writable_roots`]). A client that hands Meka a folder is
/// naming part of the workspace rather than somewhere to search, and a level that could read those
/// folders but never write them would impose a boundary the client never asked for.
///
/// Empty unless one of those named a root, which is the common case for the HTTP API and for an ACP
/// client that sends none. Locked and recovered like [`SharedCwd`], for the same reasons.
#[derive(Clone, Default)]
pub struct SharedRoots(Arc<RwLock<Vec<PathBuf>>>);

impl SharedRoots {
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self(Arc::new(RwLock::new(roots)))
    }

    pub fn get(&self) -> Vec<PathBuf> {
        crate::sync::read(&self.0).clone()
    }
}

/// The ordered set of roots a **recursive** search should sweep when the caller named no explicit
/// path: `cwd` first, then each additional root, with anything already covered by another root
/// dropped.
///
/// Only correct for a walker that descends, which today means `file_search`. A tool that
/// anchors a pattern at each root instead wants [`glob_roots`]; dropping a contained root would
/// drop the files under it.
///
/// A root is dropped when some other root *contains* it, which subsumes exact duplicates. Both
/// shapes are things a client legitimately sends: Zed may repeat `cwd` inside
/// `additionalDirectories`, and nothing stops a client naming a folder nested inside another. Left
/// in, the overlapping tree is walked twice, so every file under it is reported twice, consumes two
/// slots of the result cap, and spends the shared walk budget twice.
///
/// Containment is checked in both directions, so a root that is an *ancestor* of `cwd` wins and
/// `cwd` drops out of the search set. A descending walk from the ancestor still reaches everything
/// under `cwd`, and this does not affect `cwd`'s real job: it remains the base for relative paths
/// and the shell's working directory regardless of what this returns.
///
/// Paths are compared as given. A symlink pointing at another root, or a path containing `..`, is
/// not detected; canonicalizing to catch those would resolve symlinked roots to targets the client
/// never named, which is a worse trade than an occasional duplicate.
pub fn search_roots(cwd: &SharedCwd, roots: &SharedRoots) -> Vec<PathBuf> {
    retain_broadest(std::iter::once(cwd.get()).chain(roots.get()))
}

/// Keep only the broadest roots, in first-seen order: a path contained by one already kept is
/// dropped, and a path that *contains* ones already kept replaces them.
///
/// Shared by [`search_roots`] and [`writable_roots`] because both answer questions where a
/// contained root is genuinely redundant. A descending walk from the ancestor reaches everything
/// beneath it, and a write permitted under the ancestor is permitted under its children, so in both
/// cases keeping the narrower path would only duplicate work. [`glob_roots`] deliberately does not
/// use this; see its doc comment for the failure that would cause.
fn retain_broadest(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut kept: Vec<PathBuf> = Vec::new();
    for path in paths {
        if kept.iter().any(|existing| path.starts_with(existing)) {
            continue;
        }
        // This root is broader than ones already kept, so those become redundant.
        kept.retain(|existing| !existing.starts_with(&path));
        kept.push(path);
    }
    kept
}

/// The roots a write may land under at [`crate::permission::Permission::Workspace`]: the working
/// directory plus [`SharedRoots`].
///
/// All three sources the user can name feed [`SharedRoots`] rather than traveling separately: an
/// ACP client's `additionalDirectories`, and each `--additional-workspace-directory` on the command
/// line. They mean the same thing (this folder is part of my workspace) and get the same treatment,
/// searchable and writable, so there is no second list to keep in step with this one.
///
/// **This is the one definition of the boundary.** The in-process fence on `file_write` /
/// `file_edit` / `scratchpad_save_file` and every sandbox dialect (Landlock, Bubblewrap, Seatbelt,
/// the Windows restricted token) derive their allow-list from here and nowhere else, so the file
/// tools and the shell cannot disagree about where a write may land.
///
/// Roots come back **canonical**, with symlinks resolved, which is what makes the containment check
/// meaningful: the target of a write is canonicalized too, so a symlink planted inside the
/// workspace and pointing out of it (`<root>/escape -> /etc`) resolves to `/etc/...` and fails the
/// prefix test. It also states the boundary in the filesystem's own terms, which is what the kernel
/// backends match on.
///
/// Roots are **pinned**: each is held in the canonical spelling it was accepted in, and a root
/// whose spelling no longer resolves to itself is dropped with a warning ([`pinned_root`]), never
/// followed. A root can lie inside another, where a confined command may write, so a link made at
/// it or above it would otherwise move the boundary to wherever the link leads.
///
/// A root that does not resolve is **dropped**, not passed through. A path that cannot be
/// canonicalized does not exist yet, and a boundary naming a directory that is not there should
/// permit nothing rather than permit a name that something could later be created at.
///
/// Empty is a meaningful answer and means "no write may land anywhere", which is what every caller
/// must do with it. It happens when the cwd has been deleted out from under a running session.
///
/// Synchronous because both kinds of caller need it: the async fence and the `pre_exec` sandbox
/// setup, where an `.await` is not available. The cost is a handful of `stat` calls per write.
pub(crate) fn writable_roots(
    cwd: &SharedCwd,
    roots: &SharedRoots,
    directories: &Directories,
) -> Vec<PathBuf> {
    usable_roots(std::iter::once(cwd.get()).chain(roots.get()), directories)
}

/// The boundary [`writable_roots`] would compute from an already-taken snapshot of the same paths.
///
/// Exists so the `[Environment context]` block can name the roots that will actually hold, rather
/// than the roots the session was *asked* for. The two differ: a root that no longer resolves or
/// resolves elsewhere than it was named, one that is a file, one that is a masked system
/// directory, and one already contained by another are each dropped here. Listing the request
/// would tell the model it could write to paths where the very next write would be refused, and
/// hide the merge when two roots collapse into one.
pub(crate) fn usable_roots(
    paths: impl IntoIterator<Item = PathBuf>,
    directories: &Directories,
) -> Vec<PathBuf> {
    retain_broadest(
        paths
            .into_iter()
            .filter_map(|path| pinned_root(&path))
            .filter(|path| is_usable_root(path, directories)),
    )
}

/// The directory a root held as `held` stands for: `held` itself while it is there and still
/// resolves to itself, and nothing otherwise. Every door holds a root in the spelling it was
/// accepted in, canonical ([`accept_cwd`], [`accept_root`], [`accept_worker_scope`],
/// [`pin_root`]), so one that resolves elsewhere now has a link at it or above it, which is
/// refused with a warning rather than followed. One that does not resolve is not there (yet),
/// and drops out silently.
fn pinned_root(held: &Path) -> Option<PathBuf> {
    match resolves_to_itself(held)? {
        Ok(canonical) => Some(canonical),
        Err(ResolvesElsewhere { held, resolved }) => {
            tracing::warn!(
                "workspace directory '{held}' resolves to '{canonical}' since it was named; \
                 ignoring it until it is named again",
                held = held.display(),
                canonical = resolved.display()
            );
            None
        }
    }
}

/// A directory held in the spelling it was accepted in that resolves elsewhere now: a link stands
/// at it or above it. Both spellings are without Windows' verbatim prefix.
struct ResolvesElsewhere {
    held: PathBuf,
    resolved: PathBuf,
}

/// Whether a directory held as `held`, the canonical spelling it was accepted in, still resolves
/// to itself: its spelling when it does, where it leads when it does not, and `None` when it does
/// not resolve at all. The one definition of the comparison, which [`pinned_root`] asks of a
/// root and [`accept_recorded_worker_scope`] of a directory a sub-agent's spawn recorded.
fn resolves_to_itself(held: &Path) -> Option<Result<PathBuf, ResolvesElsewhere>> {
    let resolved = std::fs::canonicalize(held).ok().map(strip_verbatim)?;
    let held = strip_verbatim(held.to_path_buf());
    Some(if resolved == held {
        Ok(resolved)
    } else {
        Err(ResolvesElsewhere { held, resolved })
    })
}

/// A directory named before it is accepted anywhere else (an `--additional-workspace-directory`
/// or an `--additional-readable-directory`), pinned as it is named: against the process's
/// directory where it is relative, with every component that exists resolved and the rest as
/// spelled ([`resolve_existing_prefix`]). One that does not exist yet joins the workspace when a
/// directory is made at exactly that path, and never through a link made there ([`pinned_root`]).
/// Kept as given when the process's directory cannot be read, which nothing then resolves to.
pub fn pin_root(path: &Path) -> PathBuf {
    match std::path::absolute(path) {
        Ok(absolute) => resolve_existing_prefix(&absolute),
        Err(error) => {
            tracing::warn!(
                "failed to resolve '{path}' against the process directory: {error}",
                path = path.display()
            );
            path.to_path_buf()
        }
    }
}

/// Whether a canonical path can serve as a workspace root at all.
///
/// Two refusals, each because a backend cannot express the boundary otherwise.
///
/// **Not a directory.** Landlock's `PATH_BENEATH` rule is rejected with `EINVAL` when the parent is
/// a regular file and the rule carries directory-class rights, which Meka's full handled-access
/// mask does. `apply_landlock` then fails inside `pre_exec`, so every shell command in the
/// session dies with `Invalid argument`, not just a write to that root. The other three backends
/// accept a file root and quietly do something different with it.
///
/// **A system directory that Bubblewrap masks.** The bwrap backend binds each root after its tmpfs
/// masks so a root under `/tmp` survives, and later mounts win, so a root at or above a masked path
/// un-masks it. Those masks exist to put the D-Bus and systemd-user sockets out of reach:
/// `--additional-workspace-directory /run/user/1000` would hand back the session bus, and a root of
/// `/` would un-mask `/proc` and `/dev`, defeating the PID namespace. None of these are workspaces,
/// and every backend is degraded by them, so they are refused rather than special-cased per
/// backend.
fn is_usable_root(path: &Path, directories: &Directories) -> bool {
    let displayed = path.display();
    if !path.is_dir() {
        tracing::warn!("workspace directory '{displayed}' is not a directory; ignoring it");
        return false;
    }
    if is_system_root(path, directories) {
        tracing::warn!(
            "refusing workspace directory '{displayed}': the sandbox masks system directories; \
             name a project directory instead"
        );
        return false;
    }
    true
}

/// Paths that must never become workspace roots. Compared against the canonical form.
///
/// A root is refused when it *is* one of these, and when it is an **ancestor** of one. Both
/// directions un-mask: bwrap binds each root after its tmpfs masks and the later mount wins, so
/// `--additional-workspace-directory /var` restores the host's world-writable `/var/tmp` inside the
/// sandbox just as surely as `--additional-workspace-directory /var/tmp` would. The ancestor case
/// is the one that bites in practice, because `$XDG_RUNTIME_DIR` lives under `$HOME` on WSL, on
/// minimal window managers, and wherever someone set `XDG_RUNTIME_DIR=$HOME/.xdg`; a root at
/// `$HOME` then hands the session bus socket back to a confined shell, which is exactly what the
/// masks exist to prevent.
///
/// A root under a masked path is fine and is deliberately allowed (the bind restores only that
/// subdirectory, not the masked directory itself), except for the two socket trees below, which
/// are refused as whole subtrees because everything in them is the kind of socket being hidden.
///
/// The list below is the authority. `/tmp` and `/var/tmp` are in it: "they hold no IPC socket
/// Meka's masks care about" is false on any ordinary desktop.
pub(crate) fn is_system_root(path: &Path, directories: &Directories) -> bool {
    is_masked_root(path, &private_directories(directories))
}

/// Meka's own directories: the config directory and the data directory holding the credential
/// store.
///
/// Every sandbox dialect that can hides these from a confined shell, and the write fence refuses a
/// target under them whatever roots the session holds. The shell's environment is already scrubbed
/// because a leaked secret plus the open network is a live exfiltration vector under prompt
/// injection; the same secrets sit in `meka.db` at a path any shell can guess, so leaving the disk
/// door open while guarding the environment one guards nothing. Canonicalized where they exist, so
/// a symlinked home matches the path the kernel reports; deduplicated because an override can point
/// both at one place. Each comes with every other path the system gives it ([`other_paths_to`]),
/// since a mask and a policy's rule hide a path, not a directory. Resolved on every call, never
/// kept: the data directory may not exist when the process starts and exist a moment later, and a
/// filesystem can be mounted a second time while it runs.
pub fn private_directories(directories: &Directories) -> Vec<PathBuf> {
    let candidates = [directories.config_dir(), directories.data_dir()];
    private_directories_among(candidates.into_iter().flatten().map(Path::to_path_buf))
}

/// [`private_directories`]'s rule over the given candidates, which [`readable_within_private`]
/// applies to the skills store alone.
fn private_directories_among(candidates: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut directories: Vec<PathBuf> = Vec::new();
    for directory in candidates {
        // Only a directory that exists: bubblewrap mounts its mask over a path in the bound root,
        // and there is nothing to hide where nothing is. And never one that is a system mask or
        // holds one, which an override pointed at `/tmp` itself would produce: taking `/tmp` as
        // private would make every working directory under it read as masked, and a `read`-level
        // session there would lose sight of its own files. One merely under a mask, as an
        // ephemeral install's under the runtime directory is, stays private: the masks hide it
        // from the shell alone, and the in-process readers know it by this list.
        let Ok(directory) = std::fs::canonicalize(&directory).map(strip_verbatim) else {
            continue;
        };
        if !directory.is_dir() || is_or_holds_a_mask(&directory) {
            continue;
        }
        // With every other path to it: a sandbox's mask and a policy's rule name a path, so one
        // that names the directory's own path alone leaves each of the others open.
        let others = other_paths_to(&directory);
        for path in std::iter::once(directory).chain(others) {
            if !directories.contains(&path) {
                directories.push(path);
            }
        }
    }
    directories
}

/// A path the mount table says reaches a directory or a part of it, and the path it stands for.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
struct ThroughAnotherMount {
    path: PathBuf,
    same_as: PathBuf,
}

/// Every other path to `directory` in this mount namespace, as the mount table tells it: the
/// directory under another mount of its filesystem (a bind mount, a filesystem mounted twice, a
/// Btrfs top level mounted beside the subvolume that holds it), and the mount point of a part of
/// it mounted elsewhere. Each is asked of the filesystem before it is listed ([`DirectoryId`]): a
/// mount point buried under a later mount leads somewhere else.
#[cfg(target_os = "linux")]
fn other_paths_to(directory: &Path) -> Vec<PathBuf> {
    let mount_table = match std::fs::read("/proc/self/mountinfo") {
        Ok(mount_table) => mount_table,
        Err(error) => {
            tracing::debug!("failed to read the mount table: {error}");
            return Vec::new();
        }
    };
    paths_through_other_mounts(directory, &mount_table)
        .into_iter()
        .filter(|other| {
            DirectoryId::of(&other.path)
                .is_some_and(|there| Some(there) == DirectoryId::of(&other.same_as))
        })
        .map(|other| other.path)
        .collect()
}

/// Every other path to `directory`: on macOS the data volume has a path of its own to each
/// directory firmlinked into the system volume's tree, `/System/Volumes/Data/Users/...` beside
/// `/Users/...`, listed where the filesystem says the two are one directory ([`DirectoryId`]).
#[cfg(target_os = "macos")]
fn other_paths_to(directory: &Path) -> Vec<PathBuf> {
    const DATA_VOLUME: &str = "/System/Volumes/Data";
    let other = match directory.strip_prefix(DATA_VOLUME) {
        Ok(firmlinked) => Path::new("/").join(firmlinked),
        Err(_) => Path::new(DATA_VOLUME).join(directory.strip_prefix("/").unwrap_or(directory)),
    };
    let is_the_directory = other != directory
        && DirectoryId::of(&other).is_some_and(|there| Some(there) == DirectoryId::of(directory));
    if is_the_directory {
        vec![other]
    } else {
        Vec::new()
    }
}

/// Every other path to `directory`: none to list on Windows, where the AppContainer's deny is the
/// directory's by whatever path names it (the drive, verbatim, volume and device spellings are
/// refused alike and a share is not reached, measured on build 26300), and the restricted token
/// hides nothing by any path.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn other_paths_to(_directory: &Path) -> Vec<PathBuf> {
    Vec::new()
}

/// A path as the mount table writes it, where a name's space, tab, newline and backslash are
/// `\040`, `\011`, `\012` and `\134`. Read as bytes, since a mount point's name need not be text.
#[cfg(target_os = "linux")]
fn mount_table_path(field: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;

    let mut bytes = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&byte, after)) = rest.split_first() {
        let octal = after
            .get(..3)
            .filter(|_| byte == b'\\')
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match octal {
            Some(escaped) => {
                bytes.push(escaped);
                rest = after.get(3..).unwrap_or_default();
            }
            None => {
                bytes.push(byte);
                rest = after;
            }
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

/// The paths `mount_table`, the text of `/proc/self/mountinfo`, says reach `directory` or a part of
/// it through a mount other than the one its own path goes through. Read as bytes, since a mount
/// point's name need not be text.
#[cfg(target_os = "linux")]
fn paths_through_other_mounts(directory: &Path, mount_table: &[u8]) -> Vec<ThroughAnotherMount> {
    /// One mount: its filesystem, the directory of that filesystem it shows, and where.
    struct Mount<'a> {
        filesystem: &'a [u8],
        root: PathBuf,
        point: PathBuf,
    }
    // `36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext3 /dev/root rw`: the third field is the
    // filesystem's device, the fourth the directory of it the mount shows, the fifth where.
    let mounts: Vec<Mount<'_>> = mount_table
        .split(|&byte| byte == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|&byte| byte == b' ');
            let filesystem = fields.nth(2)?;
            let root = mount_table_path(fields.next()?);
            let point = mount_table_path(fields.next()?);
            Some(Mount {
                filesystem,
                root,
                point,
            })
        })
        .collect();
    // The mount the directory's own path goes through: the deepest mount point above it, and of
    // several at one point the last, which lies on top.
    let Some(through) = mounts
        .iter()
        .filter(|mount| directory.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.components().count())
    else {
        return Vec::new();
    };
    let Ok(below_the_point) = directory.strip_prefix(&through.point) else {
        return Vec::new();
    };
    // Joined only with a path that has a component, so no path gains a trailing separator.
    let joined = |base: &Path, rest: &Path| {
        if rest.as_os_str().is_empty() {
            base.to_path_buf()
        } else {
            base.join(rest)
        }
    };
    let in_the_filesystem = joined(&through.root, below_the_point);
    let mut others: Vec<ThroughAnotherMount> = Vec::new();
    for mount in &mounts {
        if mount.filesystem != through.filesystem {
            continue;
        }
        let other = if let Ok(below_the_root) = in_the_filesystem.strip_prefix(&mount.root) {
            ThroughAnotherMount {
                path: joined(&mount.point, below_the_root),
                same_as: directory.to_path_buf(),
            }
        } else if let Ok(part) = mount.root.strip_prefix(&in_the_filesystem) {
            ThroughAnotherMount {
                path: mount.point.clone(),
                same_as: joined(directory, part),
            }
        } else {
            continue;
        };
        // What lies under the directory's own path is hidden with it.
        if !other.path.starts_with(directory) && !others.contains(&other) {
            others.push(other);
        }
    }
    others
}

/// The part of the private directories that stays readable below `unrestricted`: Meka's own
/// skills store, less its dot-entries ([`is_dot_entry_under`]). A skill's bundled files are what
/// its body tells the model to read, and the store sits under the config directory only because
/// that is where Meka keeps what the user authored; nothing secret lives there. The shell sandbox
/// still masks it, so the header a skill is served with says to read them with `file_read`.
fn readable_within_private(directories: &Directories) -> Vec<PathBuf> {
    private_directories_among(directories.skills_dir())
}

/// What the filesystem says a directory is, whatever path leads to it.
#[derive(Debug, PartialEq, Eq)]
struct DirectoryId {
    /// The device on Unix, the volume's serial number on Windows.
    volume: u64,
    /// The inode on Unix, the file's index on its volume on Windows.
    file: u64,
}

impl DirectoryId {
    /// The identity of the directory at `path`: none for what is not a directory, is not there,
    /// or cannot be asked.
    #[cfg(unix)]
    fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        let metadata = std::fs::metadata(path).ok()?;
        metadata.is_dir().then(|| Self {
            volume: metadata.dev(),
            file: metadata.ino(),
        })
    }

    /// See the Unix definition. The handle asks for no access, which is all the identity needs,
    /// and carries the backup flag, without which a directory does not open. None too for a file
    /// index of zero, which is how a filesystem that numbers nothing answers: an identity the
    /// filesystem cannot vouch for is no identity, or every directory of such a volume would read
    /// as the one among them that is Meka's own.
    #[cfg(windows)]
    fn of(path: &Path) -> Option<Self> {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS,
            GetFileInformationByHandle,
        };

        let directory = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .ok()?;
        // SAFETY: the handle is open for the whole call, and the structure is the one the call
        // fills, zeroed, which is a valid value of it.
        let information = unsafe {
            let mut information = std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>();
            (GetFileInformationByHandle(directory.as_raw_handle(), &mut information) != 0)
                .then_some(information)
        }?;
        let file =
            (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow);
        (file != 0 && information.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0).then(|| Self {
            volume: u64::from(information.dwVolumeSerialNumber),
            file,
        })
    }
}

/// Meka's own directories as one rule asks about them: whether a path lies in one. Every door
/// that keeps them apart asks here: the read fence, the write fence and the judge of a workspace
/// root.
///
/// A path is held by its spelling, or, where the spelling does not say so, by what the filesystem
/// says the directories on the way to it are. One directory can have more than one path that
/// canonicalization keeps apart: a second mount of it, the data volume's own path to a firmlinked
/// directory on macOS (`/System/Volumes/Data/Users/...` beside `/Users/...`), a share's path on
/// Windows. A rule that knows the directory by one spelling is open at each of the others, and
/// which paths lead to a directory is the filesystem's to say.
#[derive(Default)]
struct PrivateDirectories {
    paths: Vec<PathBuf>,
    /// The identity of each of `paths`, in their order; none for one that is not on disk.
    identities: Vec<Option<DirectoryId>>,
    /// The directories judged by identity so far, each with the index of the private directory
    /// that holds it: a walk asks about every entry of a directory, and their ancestors are the
    /// same.
    judged: Mutex<HashMap<PathBuf, Option<usize>>>,
}

impl PrivateDirectories {
    /// The rule over `paths`, each as [`private_directories`] resolves it.
    fn among(paths: Vec<PathBuf>) -> Self {
        Self {
            identities: paths.iter().map(|path| DirectoryId::of(path)).collect(),
            paths,
            judged: Mutex::default(),
        }
    }

    /// The private directory `path` is or lies in, or none. `path` is judged as its caller
    /// resolved it; a tail of it that does not exist is judged by the directories that do.
    fn holding(&self, path: &Path) -> Option<&Path> {
        if let Some(directory) = self
            .paths
            .iter()
            .find(|directory| path.starts_with(directory))
        {
            return Some(directory);
        }
        if self.identities.iter().all(Option::is_none) {
            return None;
        }
        let held_by = {
            let mut judged = crate::sync::lock(&self.judged);
            let mut walked = Vec::new();
            let mut held_by = None;
            for ancestor in path.ancestors() {
                if let Some(known) = judged.get(ancestor) {
                    held_by = *known;
                    break;
                }
                // The path itself where it is a file, or a tail that is not there yet.
                let Some(identity) = DirectoryId::of(ancestor) else {
                    continue;
                };
                walked.push(ancestor);
                held_by = self
                    .identities
                    .iter()
                    .position(|private| private.as_ref() == Some(&identity));
                if held_by.is_some() {
                    break;
                }
            }
            // Everything walked lies under where the walk stopped, so it is held as that is.
            for directory in walked {
                judged.insert(directory.to_path_buf(), held_by);
            }
            held_by
        };
        held_by
            .and_then(|index| self.paths.get(index))
            .map(PathBuf::as_path)
    }
}

/// Whether `path`'s first component below `directory` begins with a dot: the VCS metadata and
/// editor state skill discovery skips at the store's top level, which stay hidden with the rest
/// of the private directory, so the readable part is exactly what discovery reads. A dot-entry
/// inside a skill's own directory is the skill's and stays readable.
fn is_dot_entry_under(directory: &Path, path: &Path) -> bool {
    path.strip_prefix(directory)
        .ok()
        .and_then(|rest| rest.components().next())
        .is_some_and(|component| component.as_os_str().to_string_lossy().starts_with('.'))
}

/// The refusal for reading a canonical `target` at `permission` when it lies inside Meka's own
/// directories, with the private and readable directories taken as parameters: the rule
/// [`ReadFence`] applies, exposed so the tests can state it over directories that are not on disk,
/// which [`private_directories`] leaves out.
#[cfg(test)]
fn private_read_refusal_with(
    permission: crate::permission::Permission,
    target: &Path,
    private: &[PathBuf],
    readable: &[PathBuf],
) -> Option<String> {
    ReadFence {
        level: permission,
        private: PrivateDirectories::among(private.to_vec()),
        procfs: ProcMounts::of_this_process(),
        readable: readable.to_vec(),
        confined: None,
        named: Vec::new(),
    }
    .refusal_shown(target, target)
}

/// Where procfs shows in this mount namespace: every mount of it, at its point, with the directory
/// of procfs the mount shows (`/` for a whole procfs, `/<pid>` for a process's directory bound
/// elsewhere). Asked of the mount table rather than known by the spelling `/proc`: what a path
/// names is the filesystem's to say, and a second mount of procfs (a build root's, a container
/// tool's) shows every process's `environ` as `/proc` does.
struct ProcMounts(Vec<ProcMount>);

/// One mount of procfs: where, and the directory of procfs it shows.
#[derive(Debug, PartialEq, Eq)]
struct ProcMount {
    point: PathBuf,
    root: PathBuf,
}

impl ProcMounts {
    /// The mounts of procfs in this process's mount namespace; `/proc` alone where there is no
    /// mount table to ask, as on every platform but Linux.
    fn of_this_process() -> Self {
        #[cfg(target_os = "linux")]
        {
            match std::fs::read("/proc/self/mountinfo") {
                Ok(mount_table) => return Self(procfs_mounts_in(&mount_table)),
                Err(error) => tracing::debug!("failed to read the mount table: {error}"),
            }
        }
        Self(vec![ProcMount {
            point: PathBuf::from("/proc"),
            root: PathBuf::from("/"),
        }])
    }

    /// `target` as procfs names it from its own root: under the deepest mount of procfs `target`
    /// lies in, the directory that mount shows joined with the rest. None for a path on no mount
    /// of it.
    fn inside(&self, target: &Path) -> Option<PathBuf> {
        let mount = self
            .0
            .iter()
            .filter(|mount| target.starts_with(&mount.point))
            .max_by_key(|mount| mount.point.components().count())?;
        let rest = target.strip_prefix(&mount.point).ok()?;
        Some(mount.root.join(rest))
    }
}

/// Each mount of procfs `mount_table`, the text of `/proc/self/mountinfo`, lists.
#[cfg(target_os = "linux")]
fn procfs_mounts_in(mount_table: &[u8]) -> Vec<ProcMount> {
    // `36 35 98:0 / /proc rw,nosuid shared:13 - proc proc rw`: the fourth field is the directory
    // of the filesystem the mount shows, the fifth where, and the filesystem's type is the first
    // field past the lone `-` that ends the optional ones.
    mount_table
        .split(|&byte| byte == b'\n')
        .filter_map(|line| {
            let mut fields = line.split(|&byte| byte == b' ');
            let root = mount_table_path(fields.nth(3)?);
            let point = mount_table_path(fields.next()?);
            let filesystem = fields.skip_while(|field| *field != b"-").nth(1)?;
            (filesystem == b"proc").then_some(ProcMount { point, root })
        })
        .collect()
}

/// Whether `target` lies under a process's own directory in procfs, wherever procfs is mounted
/// ([`ProcMounts`]): `<pid>`, or `self` and `thread-self`, which canonicalization has usually
/// already turned into a pid.
///
/// The system-wide files stay readable, since they carry no secret: `meminfo` and `cpuinfo`, and
/// `mounts` and `net/*`, which are links to the reading process's own `mounts` and `net`, so those
/// two are let through in this process's directory and in no other. Every entry that does carry one
/// is per process: `environ` holds what a process was given, which for an MCP server Meka spawned
/// is its credential and for Meka itself every `${VAR}` `config.toml` names; `cmdline`, `fd`,
/// `maps` and `mem` (readable for a child under the default ptrace scope) hold the rest.
///
/// A confined command is held by its sandbox instead, and not to the same line everywhere. Under
/// Bubblewrap it sees no other process through its own `/proc`; a second mount of procfs on the
/// host, where it lies within what the command reads, shows it the host's processes, each one's
/// `cmdline` and never its `environ`. Under Landlock alone it sees them all, and Landlock's
/// ptrace scoping keeps `environ`, `mem` and what each entry of `fd` leads to from it, but not
/// `cmdline`, `status` or `stat`.
fn is_process_proc_entry(target: &Path, procfs: &ProcMounts) -> bool {
    use std::path::Component;
    let Some(inside) = procfs.inside(target) else {
        return false;
    };
    let mut components = inside.components();
    if components.next() != Some(Component::RootDir) {
        return false;
    }
    let Some(Component::Normal(process)) = components.next() else {
        return false;
    };
    let Some(name) = process.to_str() else {
        return false;
    };
    let is_own = name == "self" || name == std::process::id().to_string();
    if !is_own && name != "thread-self" && !name.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let entry = match components.next() {
        Some(Component::Normal(entry)) => entry.to_str(),
        _ => None,
    };
    !(is_own && matches!(entry, Some("mounts" | "net")))
}

/// Whether `target` names one of this process's own descriptors as macOS spells them: the
/// directory `/dev/fd`, an entry in it, or `/dev/stdin`, `/dev/stdout` or `/dev/stderr`, the links
/// to its first three.
///
/// Opening an entry there duplicates the descriptor, whatever it is open on: a read of one takes
/// the bytes off a stream Meka itself is reading, an editor's requests to `meka acp` or an MCP
/// server's answers, and reaches a file Meka holds open past every rule on the file's own path.
/// Linux spells the same thing as links into `/proc/<pid>/fd`, which [`is_process_proc_entry`]
/// refuses, so only macOS asks this.
#[cfg(any(target_os = "macos", test))]
fn is_own_descriptor_entry(target: &Path) -> bool {
    target.starts_with("/dev/fd")
        || ["/dev/stdin", "/dev/stdout", "/dev/stderr"]
            .iter()
            .any(|link| target == Path::new(link))
}

/// What a read below `unrestricted` may not reach: Meka's own directories, less the part of them
/// that stays readable, a process's own `/proc` entries, on macOS this process's own descriptors
/// by their `/dev/fd` names, and, when reads are confined, anything outside the readable
/// directories; and of what it may reach, the contents of a device or a socket
/// ([`Self::refusal_of_contents`]). None of it at `unrestricted`, so a walk there resolves
/// nothing.
///
/// Built once per tool call by [`ReadScope::fence`] and asked once per path, so the roots are
/// resolved once rather than per directory entry.
pub struct ReadFence {
    /// The level the fence was built at; at `unrestricted` it refuses nothing.
    level: crate::permission::Permission,
    private: PrivateDirectories,
    /// Where procfs shows, whose process directories no read below `unrestricted` reaches.
    procfs: ProcMounts,
    readable: Vec<PathBuf>,
    /// The roots a read must stay under, or `None` when reads reach everywhere.
    confined: Option<Vec<PathBuf>>,
    /// The session's own roots among them, which a refusal names; the system directories are
    /// named in a word, since listing them would bury the one the model has to keep to.
    named: Vec<PathBuf>,
}

impl ReadFence {
    /// The fence at `permission` with reads unconfined: Meka's own directories and the processes'
    /// `/proc` entries alone.
    pub fn at(permission: crate::permission::Permission, directories: &Directories) -> Self {
        if permission == crate::permission::Permission::Unrestricted {
            return Self {
                level: permission,
                private: PrivateDirectories::default(),
                procfs: ProcMounts(Vec::new()),
                readable: Vec::new(),
                confined: None,
                named: Vec::new(),
            };
        }
        Self {
            level: permission,
            private: PrivateDirectories::among(private_directories(directories)),
            procfs: ProcMounts::of_this_process(),
            readable: readable_within_private(directories),
            confined: None,
            named: Vec::new(),
        }
    }

    /// Whether `path` is one this fence refuses; see [`Self::refusal`].
    pub fn hides(&self, path: &Path) -> bool {
        self.refusal(path).is_some()
    }

    /// Why `path` may not be read, or `None` when it may: it lies inside a private directory and
    /// outside the readable part of it, it is a process's own `/proc` entry or, on macOS, one of
    /// this process's own descriptors, or reads are confined and it lies outside the readable
    /// directories. The path is judged with every component that exists
    /// resolved and the rest as spelled ([`resolve_existing_prefix`]), so one outside the roots is
    /// refused the same way whether or not it exists, and the refusal names the path as spelled
    /// rather than where a link leads: the boundary keeps names as well as contents. A path that
    /// does not exist inside the roots is admitted, and the read of it fails on its own. The fence
    /// at `unrestricted` refuses nothing and costs no resolution at all.
    pub fn refusal(&self, path: &Path) -> Option<String> {
        if self.level == crate::permission::Permission::Unrestricted {
            return None;
        }
        self.refusal_shown(path, &resolve_existing_prefix(path))
    }

    /// [`Self::refusal`] for a path the caller has already resolved to `judged`, worded with
    /// `shown`, the spelling the caller used.
    pub fn refusal_shown(&self, shown: &Path, judged: &Path) -> Option<String> {
        if self.level == crate::permission::Permission::Unrestricted {
            return None;
        }
        if self.readable.iter().any(|directory| {
            judged.starts_with(directory) && !is_dot_entry_under(directory, judged)
        }) {
            return None;
        }
        if is_process_proc_entry(judged, &self.procfs) {
            return Some(format!(
                "'{}' is a process's `/proc` entry, which only `unrestricted` reads: `environ`, \
                 `cmdline`, `fd` and `mem` carry what the process was given.",
                shown.display()
            ));
        }
        #[cfg(target_os = "macos")]
        if is_own_descriptor_entry(judged) {
            return Some(format!(
                "'{}' names one of Meka's own descriptors, which only `unrestricted` reads.",
                shown.display()
            ));
        }
        if let Some(directory) = self.private.holding(judged) {
            return Some(format!(
                "'{}' is inside Meka's own directory {}, which only `unrestricted` reads.",
                shown.display(),
                directory.display()
            ));
        }
        let roots = self.confined.as_deref()?;
        if is_within_roots(judged, roots) {
            return None;
        }
        // Names the roots, as the write fence does: the model cannot see the boundary from the
        // tool schema, and without them its next attempt is a guess.
        let where_to = if self.named.is_empty() {
            "no readable directory currently resolves, and reads reach only the system \
             directories"
                .to_string()
        } else {
            format!(
                "reads stay under {} and the system directories",
                self.named
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        Some(format!(
            "'{}' resolves outside the readable directories: below `unrestricted` {where_to}. Ask \
             for the directory if the task needs it.",
            shown.display()
        ))
    }

    /// Why the contents of `judged`, the resolved path of what the caller spelled `shown`, may
    /// not be read, or `None` when they may: below `unrestricted` a reader takes the bytes of a
    /// regular file or of a pipe, and of no device and no socket. Opening a device is not a read
    /// of anything stored: another terminal's pty hands over what is typed there, which every
    /// sandbox keeps from a confined command. A socket holds nothing an open reads. A pipe is
    /// let through because a confined command reads one wherever its reads reach, so refusing it
    /// here would keep nothing from the model.
    ///
    /// A directory, and a path that is not there or cannot be asked, are let through to the
    /// read's own error. Apart from [`Self::refusal_shown`], which a walk asks of every entry it
    /// lists: a device's name stays listed, and only a reader of contents asks this.
    pub fn refusal_of_contents(&self, shown: &Path, judged: &Path) -> Option<String> {
        if self.level == crate::permission::Permission::Unrestricted {
            return None;
        }
        let kind = std::fs::metadata(judged).ok()?.file_type();
        if kind.is_file() || kind.is_dir() {
            return None;
        }
        #[cfg(unix)]
        let what = {
            use std::os::unix::fs::FileTypeExt;
            if kind.is_fifo() {
                return None;
            }
            if kind.is_socket() {
                "a socket"
            } else {
                "a device"
            }
        };
        #[cfg(not(unix))]
        let what = "a special file";
        Some(format!(
            "'{}' is {what}, which only `unrestricted` reads.",
            shown.display()
        ))
    }
}

/// The directories every confined command may read whatever roots the session holds: where the
/// platform keeps the programs, libraries and configuration a command needs to run at all.
/// System-level paths only, so the list widens nothing of the user's; the home directory is the
/// point of the boundary and is deliberately absent. Each is taken only where it exists.
///
/// The Linux list is the one Codex's restricted-read sandbox binds, plus `/proc` and `/dev`,
/// which Bubblewrap mounts on its own and Landlock alone has to be told about. The macOS list is
/// Codex's `:minimal` seatbelt defaults widened to the two package prefixes whole and to Apple's
/// developer tools, since nearly every command a developer runs comes from one of them and the
/// boundary exists to stop reads of the user's data, not the system's programs. On Windows the
/// list is [`system_read_paths`]'s four directories, which the environment locates.
#[cfg(target_os = "linux")]
pub const SYSTEM_READ_PATHS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr",
    "/lib",
    "/lib32",
    "/lib64",
    "/etc",
    "/proc",
    "/dev",
    "/nix/store",
    "/run/current-system/sw",
];
#[cfg(target_os = "macos")]
pub const SYSTEM_READ_PATHS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr",
    "/etc",
    "/private/etc",
    "/System",
    "/Library/Apple",
    "/Library/Preferences",
    "/Library/Filesystems/NetFSPlugins",
    "/var/db",
    "/private/var/db",
    "/opt/homebrew",
    "/Library/Developer",
    "/dev",
];
#[cfg(windows)]
pub const SYSTEM_READ_PATHS: &[&str] = &[];

/// The environment variables that locate the Windows system directories: the Windows directory,
/// the two Program Files trees and ProgramData, which is what Codex's mxc-based sandbox reads too.
/// Located by the environment rather than spelled out, since a system may keep them off `C:`.
#[cfg(any(windows, test))]
const WINDOWS_SYSTEM_DIRECTORY_VARIABLES: [&str; 4] = [
    "SystemRoot",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramData",
];

/// [`SYSTEM_READ_PATHS`] as paths, plus on Windows the directories the environment locates, so
/// one call answers on every platform.
pub(crate) fn system_read_paths() -> Vec<PathBuf> {
    #[cfg(windows)]
    let located = windows_system_directories_from(|name| std::env::var_os(name));
    #[cfg(not(windows))]
    let located: Vec<PathBuf> = Vec::new();
    SYSTEM_READ_PATHS
        .iter()
        .map(PathBuf::from)
        .chain(located)
        .collect()
}

/// The Windows system directories as `lookup` locates them, each once and only where set.
#[cfg(any(windows, test))]
fn windows_system_directories_from(
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for name in WINDOWS_SYSTEM_DIRECTORY_VARIABLES {
        if let Some(value) = lookup(name).filter(|value| !value.is_empty()) {
            let path = PathBuf::from(value);
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

/// Where macOS records the active developer directory: a symlink `xcode-select` maintains,
/// pointing at the Command Line Tools or at an Xcode's `Contents/Developer`. The developer
/// commands in `/usr/bin` are stubs that exec the real binary from wherever it points, so its
/// target is readable whatever it is; asked of the system rather than guessed, since only
/// `xcode-select` knows which.
#[cfg(target_os = "macos")]
const DEVELOPER_DIRECTORY_LINK: &str = "/var/db/xcode_select_link";

/// What `[permissions].confine_reads`, `[shell].additional_readable_directories` and
/// `[skills].additional_directories` resolve
/// to for a process: the value every root session's [`ReadScope`] is built from, and the one a
/// sub-agent's is derived from.
#[derive(Debug, Clone)]
pub struct ReadBoundary {
    /// Whether reads below `unrestricted` are confined at all.
    pub confined: bool,
    /// The paths every confined read may reach beyond the session's roots: the system directories,
    /// the configured extras and the skill roots, only where they exist, each as written and in
    /// canonical form. Both spellings because the consumers differ: a bind mount wants the name,
    /// since `/lib64` is a symlink on a merged-`/usr` system and the interpreter path every
    /// binary hardcodes runs through it, so a sandbox holding only `/usr/lib` can start nothing;
    /// the fence and a Landlock rule judge the resolved path, which is the target. Resolved
    /// whether or not `confined` is set, so a sub-agent whose spawn turns confinement on has the
    /// platform's paths to run with.
    pub base: Vec<PathBuf>,
    /// The installation whose own directories no read below `unrestricted` reaches.
    pub directories: Directories,
}

impl ReadBoundary {
    /// The boundary the configuration asks for; see [`Self::new`].
    pub fn from_config(config: &crate::config::ResolvedConfig) -> Self {
        Self::new(
            config.confine_reads,
            &config.shell_additional_readable_directories,
            &config.skills_additional_directories,
            &config.directories,
        )
    }

    /// The boundary over the platform's paths, `additional_readable_directories` and `skill_roots`,
    /// for the installation `directories` names.
    ///
    /// An `additional_readable_directories` entry is dropped with a warning when it is relative,
    /// since a relative
    /// spelling would be bound and granted against whatever directory the child is in; when it
    /// does not resolve, as a workspace root is, since a boundary naming a directory that is not
    /// there should permit nothing rather than a name something could later be created at; and
    /// when it is a directory the sandbox masks or one of Meka's own ([`is_system_root`]), since
    /// Bubblewrap binds the readable paths after its masks and a later mount wins, so `/run`
    /// named here would hand the session bus back to a confined shell through a read-only bind.
    /// A skill root is judged the same way, silently when absent, since a configured root that is
    /// not there is already promised to leave no trace: a skill's bundled files are what its body
    /// tells the model to read, which is why Meka's own skills store stays readable too.
    pub fn new(
        confined: bool,
        additional_readable_directories: &[PathBuf],
        skill_roots: &[PathBuf],
        directories: &Directories,
    ) -> Self {
        let mut base: Vec<PathBuf> = Vec::new();
        // `key` names the configuration key a dropped entry is reported under, `None` for the
        // system directories, which are never reported and never judged against the masks,
        // since `/proc` and `/dev` are among them for Landlock's sake. `report_absent` is off for
        // a skill root, whose absence is promised to leave no trace.
        let mut take = |path: PathBuf, key: Option<&str>, report_absent: bool| {
            let displayed = path.display().to_string();
            if !path.is_absolute() {
                if let Some(key) = key
                    && report_absent
                {
                    tracing::warn!(
                        "`{key}` entry '{displayed}' is not an absolute path; ignoring it"
                    );
                }
                return;
            }
            let Ok(canonical) = std::fs::canonicalize(&path).map(strip_verbatim) else {
                if let Some(key) = key
                    && report_absent
                {
                    tracing::warn!("`{key}` entry '{displayed}' does not resolve; ignoring it");
                }
                return;
            };
            if let Some(key) = key
                && is_system_root(&canonical, directories)
            {
                tracing::warn!(
                    "`{key}` entry '{displayed}' is a directory the sandbox masks; ignoring it"
                );
                return;
            }
            for spelling in [strip_verbatim(path), canonical] {
                if !base.contains(&spelling) {
                    base.push(spelling);
                }
            }
        };
        for path in system_read_paths() {
            take(path, None, false);
        }
        #[cfg(target_os = "macos")]
        if let Ok(target) = std::fs::canonicalize(DEVELOPER_DIRECTORY_LINK) {
            take(target, None, false);
        }
        for path in additional_readable_directories {
            take(
                path.clone(),
                Some("[shell].additional_readable_directories"),
                true,
            );
        }
        for path in skill_roots {
            take(path.clone(), Some("[skills].additional_directories"), false);
        }
        Self {
            confined,
            base,
            directories: directories.clone(),
        }
    }

    /// No boundary: reads reach everywhere but Meka's own directories.
    pub fn unconfined(directories: &Directories) -> Self {
        Self {
            confined: false,
            base: Vec::new(),
            directories: directories.clone(),
        }
    }

    /// The boundary a sub-agent holds under this one: this one for a bare worker, and confined
    /// for a worker whose spawn `stated` a scope. One rule for both doors a worker comes through,
    /// so a spawn turns confinement on and never off: a parent whose reads are confined cannot
    /// spawn a reader that is not.
    pub fn for_worker(&self, stated: bool) -> Self {
        Self {
            confined: self.confined || stated,
            base: self.base.clone(),
            directories: self.directories.clone(),
        }
    }
}

/// The roots a confined read may land under: a session's own usable roots (its working directory,
/// its workspace roots and its read-only roots, as [`ReadScope`] resolves them) and the base set,
/// with anything already covered by another dropped. Writable roots are readable by definition,
/// so the one list [`writable_roots`] computes is the first part of this one, and the two cannot
/// disagree about a root.
///
/// A directory under `/dev`, a session's root or one the base set names, stays, behind the `/dev`
/// that covers it. Bubblewrap mounts a `/dev` of its own and binds every other path of this list,
/// so a directory folded into `/dev` would be one the file tools read and no command sees.
pub(crate) fn readable_roots(session: &[PathBuf], base: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = retain_broadest(session.iter().chain(base).cloned());
    let devices = Path::new("/dev");
    let beneath_devices = session
        .iter()
        .chain(base)
        .filter(|root| root.as_path() != devices && root.starts_with(devices));
    for root in retain_broadest(beneath_devices.cloned()) {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

/// The usable directories of a workspace beyond its working directory: what the scope lines name
/// as the additional workspace directories. Computed by the same rule as the write boundary, so
/// the model is never told of a directory where the next write would be refused: one that does
/// not resolve, is a file or is masked is absent, and one inside the working directory has
/// collapsed into it. One that contains the working directory stays, since it is the broader
/// place.
pub(crate) fn additional_workspace_directories(
    cwd: &Path,
    roots: &[PathBuf],
    directories: &Directories,
) -> Vec<PathBuf> {
    let workspace = usable_roots(
        std::iter::once(cwd.to_path_buf()).chain(roots.iter().cloned()),
        directories,
    );
    let cwd = strip_verbatim(cwd.to_path_buf());
    workspace
        .into_iter()
        .filter(|directory| *directory != cwd)
        .collect()
}

/// The directories a session reads beyond its workspace at `level`, or `None` when its reads
/// reach everywhere: with `confined` off, and at `unrestricted`, the one level that disclaims
/// every boundary. What the scope lines name as the additional readable directories, for a root
/// session through its [`ReadScope`] and for a worker from the cells its door built. The
/// workspace is readable already, so a read-only directory inside it is not named twice.
pub fn additional_readable_directories(
    confined: bool,
    level: crate::permission::Permission,
    cwd: &SharedCwd,
    roots: &SharedRoots,
    read_only_roots: &SharedRoots,
    directories: &Directories,
) -> Option<Vec<PathBuf>> {
    if !confined || level == crate::permission::Permission::Unrestricted {
        return None;
    }
    let workspace = writable_roots(cwd, roots, directories);
    Some(
        usable_roots(read_only_roots.get(), directories)
            .into_iter()
            .filter(|directory| !is_within_roots(directory, &workspace))
            .collect(),
    )
}

/// What the scope lines describe: a session's or a worker's directories at its level, the values
/// every door holds in its cells.
pub struct ScopeLines<'a> {
    pub permission: Permission,
    pub cwd: &'a std::path::Path,
    /// The additional workspace directories as held; the lines name the usable ones.
    pub roots: &'a [std::path::PathBuf],
    /// The additional readable directories, or `None` when reads reach everywhere.
    pub readable: Option<&'a [std::path::PathBuf]>,
    /// What `web_fetch` may reach: the configured setting, held in-process.
    pub network: crate::config::Network,
    /// What the shell holds, which its backend may narrow from `network`
    /// (`sandbox::held_network`); stated beside it where the two differ.
    pub shell_network: crate::config::Network,
    /// The installation whose own directories no workspace holds.
    pub directories: &'a Directories,
}

/// The lines that state a scope, in the environment block's own form: a capitalized key with its
/// value on the line, and a list introduced by a sentence ending in a colon with one entry per
/// line indented two spaces. One formatter for the block and for the spawn and follow-up result,
/// so a parent reads its worker's scope in the words it reads its own.
///
/// Each heading is true at every level, which is what lets the form be one: the workspace is
/// writable at `workspace`, read-only at `read` and searched at every level, and the readable
/// directories are read at every level that confines reads. The workspace line is omitted when
/// there is nothing beyond the working directory, since the model acts on nothing there, while
/// the readable line says `none`, which tells it reads are confined and reach nothing beyond the
/// workspace. The readable line is omitted at `unrestricted`, where nothing confines reads, and
/// nothing is stated at `none`, where nothing reads. The system directories are stated nowhere
/// here: they are the same on every turn, and the directories listed are what the model has to keep
/// to. The network is stated only where something is cut off, since the host's network is what
/// every session has unless told otherwise; at `unrestricted` the cut holds `web_fetch` alone,
/// since nothing sandboxes the shell there, and the line says so. Where the shell's backend holds
/// the setting as another value, the line names each tool's own, so the model is not told the
/// shell reaches what it does not.
pub fn render_scope_lines(scope: &ScopeLines<'_>) -> String {
    if scope.permission == Permission::None {
        return String::new();
    }
    let mut lines = format!("Working directory: {}\n", scope.cwd.display());
    let workspace = crate::workspace::additional_workspace_directories(
        scope.cwd,
        scope.roots,
        scope.directories,
    );
    if !workspace.is_empty() {
        push_directory_list(&mut lines, "Additional workspace directories", &workspace);
    }
    if scope.permission != Permission::Unrestricted {
        match scope.readable {
            Some(readable) => {
                push_directory_list(&mut lines, "Additional readable directories", readable);
            }
            None => lines.push_str("Additional readable directories: anywhere\n"),
        }
    }
    let host = crate::config::Network::Host;
    let (network, shell) = (scope.network, scope.shell_network);
    if scope.permission == Permission::Unrestricted {
        if network != host {
            lines.push_str(&format!("Network: {network} (web_fetch)\n"));
        }
    } else if shell == network {
        if network != host {
            lines.push_str(&format!("Network: {network} (shell and web_fetch)\n"));
        }
    } else {
        let mut parts = Vec::new();
        if network != host {
            parts.push(format!("{network} (web_fetch)"));
        }
        if shell != host {
            parts.push(format!("{shell} (shell)"));
        }
        lines.push_str(&format!("Network: {}\n", parts.join(", ")));
    }
    lines
}

/// `heading: none` on one line, or the heading as a sentence over the entries.
fn push_directory_list(lines: &mut String, heading: &str, directories: &[std::path::PathBuf]) {
    if directories.is_empty() {
        lines.push_str(&format!("{heading}: none\n"));
        return;
    }
    lines.push_str(&format!("{heading}:\n"));
    for directory in directories {
        lines.push_str(&format!("  {}\n", directory.display()));
    }
}

/// The read boundary of a session, the counterpart of [`WriteScope`]: the one definition of where
/// a read may land below `unrestricted`, for the in-process read tools and for every sandbox
/// dialect alike.
#[derive(Clone)]
pub struct ReadScope {
    permission: crate::permission::SharedPermission,
    roots: SharedRoots,
    read_only_roots: SharedRoots,
    boundary: ReadBoundary,
    /// The scope of the session that spawned this one, and that session's working directory:
    /// every read this one admits lands within that one's reach too, judged at that session's
    /// level as it stands, as [`WriteScope`]'s writes are.
    outer: Option<Arc<(ReadScope, SharedCwd)>>,
}

impl ReadScope {
    pub fn new(
        permission: crate::permission::SharedPermission,
        roots: SharedRoots,
        read_only_roots: SharedRoots,
        boundary: ReadBoundary,
    ) -> Self {
        Self {
            permission,
            roots,
            read_only_roots,
            boundary,
            outer: None,
        }
    }

    /// This scope, held within `parent`'s, the scope of the session that spawned this one, whose
    /// working directory is `parent_cwd`.
    #[must_use]
    pub fn within(mut self, parent: Self, parent_cwd: SharedCwd) -> Self {
        self.outer = Some(Arc::new((parent, parent_cwd)));
        self
    }

    /// The roots a read must land under at `level`, or `None` when reads reach everywhere: with
    /// the boundary off, and at `unrestricted`, the one level that disclaims every boundary. Like
    /// [`WriteScope::confined_to_at`], the level is the caller's, read once at its enforcement
    /// site, and the roots are held within the parent's at its level as it stands.
    pub(crate) fn confined_to_at(
        &self,
        level: crate::permission::Permission,
        cwd: &SharedCwd,
    ) -> Option<Vec<PathBuf>> {
        self.reach_at(level, cwd).map(|(reach, _session)| reach)
    }

    /// The roots a read must land under at `level`, the system directories among them, and the
    /// session's own roots among those, each held within the parent's reach at the parent's level
    /// as it stands ([`Self::within`]), of two nested roots the inner one; `None` when neither
    /// confines reads. The parent's level is read off its handle here, since it is another
    /// session's, which a call of this one does not read.
    fn reach_at(
        &self,
        level: crate::permission::Permission,
        cwd: &SharedCwd,
    ) -> Option<(Vec<PathBuf>, Vec<PathBuf>)> {
        let own = self
            .session_roots_at(level, cwd)
            .map(|session| (readable_roots(&session, &self.boundary.base), session));
        let Some((parent, parent_cwd)) = self.outer.as_deref() else {
            return own;
        };
        match (own, parent.reach_at(parent.permission.get(), parent_cwd)) {
            (own, None) => own,
            (None, bound) => bound,
            (Some((reach, session)), Some((bound, _))) => Some((
                reached_by_both(&reach, &bound),
                reached_by_both(&session, &bound),
            )),
        }
    }

    /// The session's own readable roots at `level`, without the system directories, or `None`
    /// when reads reach everywhere: what the environment block names, since the system directories
    /// are the same on every turn and are stated in a word.
    pub(crate) fn session_roots_at(
        &self,
        level: crate::permission::Permission,
        cwd: &SharedCwd,
    ) -> Option<Vec<PathBuf>> {
        if !self.boundary.confined || level == crate::permission::Permission::Unrestricted {
            return None;
        }
        Some(usable_roots(
            std::iter::once(cwd.get())
                .chain(self.roots.get())
                .chain(self.read_only_roots.get()),
            &self.boundary.directories,
        ))
    }

    /// [`additional_readable_directories`] over this scope at `level`.
    pub fn additional_readable_at(
        &self,
        level: crate::permission::Permission,
        cwd: &SharedCwd,
    ) -> Option<Vec<PathBuf>> {
        additional_readable_directories(
            self.boundary.confined,
            level,
            cwd,
            &self.roots,
            &self.read_only_roots,
            &self.boundary.directories,
        )
    }

    /// The fence for one tool call at the level the call was admitted at.
    pub(crate) fn fence_at(
        &self,
        level: crate::permission::Permission,
        cwd: &SharedCwd,
    ) -> ReadFence {
        let mut fence = ReadFence::at(level, &self.boundary.directories);
        // The session's roots resolved once, then the whole set over them, so a refusal can name
        // the former without resolving them a second time.
        if let Some((reach, session)) = self.reach_at(level, cwd) {
            fence.confined = Some(reach);
            fence.named = session;
        }
        fence
    }

    /// [`Self::fence_at`] at the level the handle reads now.
    pub fn fence(&self, cwd: &SharedCwd) -> ReadFence {
        self.fence_at(self.permission.get(), cwd)
    }

    /// Judge a directory a sub-agent would hold against this scope's reach at `level`: inside
    /// the readable roots when reads are confined, anywhere when they are not. The one rule for a
    /// worker's directory, whichever door hands it over, so a sub-agent's reach never exceeds its
    /// parent's. `directory` is judged with every component that exists resolved and the rest as
    /// spelled, so one outside the reach is refused the same way whether or not it exists, and the
    /// refusal names `shown`, the spelling the caller used, rather than where a link leads.
    pub(crate) fn admit_within_reach(
        &self,
        level: crate::permission::Permission,
        cwd: &SharedCwd,
        shown: &Path,
        directory: &Path,
    ) -> Result<(), String> {
        let Some(reach) = self.confined_to_at(level, cwd) else {
            return Ok(());
        };
        if is_within_roots(&resolve_existing_prefix(directory), &reach) {
            return Ok(());
        }
        let where_to = if reach.is_empty() {
            "no readable directory of this session currently resolves".to_string()
        } else {
            format!(
                "this session's reads stay under {}",
                reach
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        Err(format!(
            "'{}' resolves outside what this session reads: {where_to}, and a sub-agent's reach \
             cannot exceed its parent's",
            shown.display()
        ))
    }

    /// Judge one read of `path`, as [`ReadFence::refusal`] judges it, returning the refusal
    /// sentence when it is refused. The tools ask the fence directly; this is the tests' shorthand.
    #[cfg(test)]
    pub(crate) fn admit(&self, cwd: &SharedCwd, path: &Path) -> Result<(), String> {
        match self.fence(cwd).refusal(path) {
            Some(refusal) => Err(refusal),
            None => Ok(()),
        }
    }

    /// A scope with no boundary and no installation, for tools under test that are exercising
    /// neither.
    #[cfg(test)]
    pub(crate) fn unconfined(permission: crate::permission::SharedPermission) -> Self {
        Self::new(
            permission,
            SharedRoots::default(),
            SharedRoots::default(),
            ReadBoundary::unconfined(&Directories::new(None, None)),
        )
    }

    /// A scope confined to `roots` plus `base`, for tests that *are* exercising the boundary.
    #[cfg(test)]
    pub(crate) fn confined(
        permission: crate::permission::SharedPermission,
        roots: Vec<PathBuf>,
        base: Vec<PathBuf>,
    ) -> Self {
        Self::new(
            permission,
            SharedRoots::new(roots),
            SharedRoots::default(),
            ReadBoundary {
                confined: true,
                base,
                directories: Directories::new(None, None),
            },
        )
    }
}

/// The directories strictly between a writable root and a private directory it contains,
/// shallowest first. The sandboxes that hide a private directory by its path hold each of these in
/// place, since a command that could rename one would move the private directory out from under
/// the path every later command's mask names. A private directory outside every writable root
/// needs none: nothing on its path is writable.
pub fn pinned_ancestors(writable: &[PathBuf], private: &[PathBuf]) -> Vec<PathBuf> {
    let mut pinned: Vec<PathBuf> = Vec::new();
    for directory in private {
        for root in writable {
            if directory == root || !directory.starts_with(root) {
                continue;
            }
            for ancestor in directory.ancestors().skip(1) {
                if ancestor == root.as_path() || !ancestor.starts_with(root) {
                    break;
                }
                if !pinned.iter().any(|known| known == ancestor) {
                    pinned.push(ancestor.to_path_buf());
                }
            }
        }
    }
    pinned.sort_by_key(|path| path.components().count());
    pinned
}

/// [`is_system_root`] with Meka's private directories taken as already resolved, so the shell
/// sandbox judges its working directory by the list it masks, and a test can state the list.
///
/// A private directory refuses a root **at or under** it, not an ancestor of it. The system masks
/// refuse ancestors because a bind over one un-masks it; the private masks are applied after every
/// bind, and every directory between the root and a private directory is held in place
/// ([`pinned_ancestors`]), so a workspace root at `$HOME` still cannot reach `~/.config/meka` and
/// need not be refused for containing it.
pub fn is_masked_root(path: &Path, private: &[PathBuf]) -> bool {
    if PrivateDirectories::among(private.to_vec())
        .holding(path)
        .is_some()
    {
        return true;
    }
    if is_or_holds_a_mask(path) {
        return true;
    }
    // The session's socket trees, refused as *subtrees* because everything in them is the kind of
    // socket the masks exist to hide; [`is_or_holds_a_mask`] refuses their ancestors.
    #[cfg(unix)]
    if path.starts_with("/run/user")
        || runtime_directory().is_some_and(|runtime| path.starts_with(runtime))
    {
        return true;
    }
    false
}

/// The session's runtime directory, `$XDG_RUNTIME_DIR` canonical, where it is set and resolves.
#[cfg(unix)]
fn runtime_directory() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|runtime| !runtime.is_empty())?;
    std::fs::canonicalize(runtime).ok()
}

/// Whether `path` is a directory the sandbox masks, or an ancestor of one: what [`is_masked_root`]
/// refuses beyond Meka's own directories and a path under the two socket trees. A directory under
/// a mask is no mask, so [`private_directories`] leaves a directory to the masks by this rule.
fn is_or_holds_a_mask(path: &Path) -> bool {
    if path.parent().is_none() {
        // The filesystem root itself, and on Windows a bare drive prefix.
        return true;
    }
    #[cfg(unix)]
    {
        // A root **at** one of these is refused; a root **under** one is fine, and the difference
        // is the whole point.
        //
        // Bubblewrap masks each of these with a tmpfs and then binds the workspace back afterwards,
        // last-mount-wins. Binding `/tmp/work` restores exactly the workspace. Binding `/tmp`
        // restores the entire host `/tmp`, including every X11, D-Bus and tmux socket living there,
        // which is a hole straight back out of the sandbox: measured, by reaching a tmux server
        // over a socket under `/tmp` from inside a confined shell and having it create a file in
        // `$HOME`, outside every workspace root. `/tmp` and `/var/tmp` are not admitted: "they hold
        // no IPC socket Meka's masks care about" is false on any ordinary desktop.
        //
        // Refusing `/tmp` costs a session started with `cd /tmp` its write boundary, which is the
        // safe direction: the alternative is a boundary that reports itself as holding while the
        // shell can reach the session bus.
        const MASKED: &[&str] = &[
            "/proc",
            "/dev",
            "/sys",
            "/run",
            "/tmp",
            "/var/tmp",
            // The same two directories as macOS canonicalizes them. `/tmp` and `/var` are symlinks
            // into `/private` there, and a root is canonicalized before it reaches here, so the
            // literals above are matched against a path that never has that spelling. Harmless on
            // Linux, where nothing resolves to either.
            "/private/tmp",
            "/private/var/tmp",
        ];
        // Equal to a masked path, or an ancestor of one. The equality test alone would leave the
        // ancestor case open: `--additional-workspace-directory /var` would be accepted and then
        // un-mask `/var/tmp` inside the sandbox, measured by writing a file there from a confined
        // shell and finding it on the host. `starts_with` is component-wise, so `/vary` is
        // not an ancestor of `/var/tmp`.
        if MASKED
            .iter()
            .map(Path::new)
            .any(|masked| path == masked || masked.starts_with(path))
        {
            return true;
        }
        // The session's socket tree, whose subtree [`is_masked_root`] refuses too. Checked by path
        // as well as by variable so an unset or stale `XDG_RUNTIME_DIR` does not open it.
        if Path::new("/run/user").starts_with(path) {
            return true;
        }
        // The ancestor half is the one that matters: this directory is often under `$HOME`, so a
        // root at `$HOME` (or the far more ordinary `cd ~`) would put the session bus back within
        // reach of a confined shell.
        if runtime_directory().is_some_and(|runtime| runtime.starts_with(path)) {
            return true;
        }
    }
    false
}

/// Serializes the tests that point `XDG_RUNTIME_DIR` at a directory of their own.
///
/// The variable is process-global, `cargo test` runs these in parallel, and [`is_system_root`]
/// reads it.
#[cfg(all(test, unix))]
pub(crate) static RUNTIME_DIR_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Drop Windows' `\\?\` verbatim prefix, which only `canonicalize` speaks.
///
/// Invisible on Unix and load-bearing on Windows. `canonicalize` returns `\\?\C:\ws` while a cwd
/// from `current_dir` and a path the model wrote are both spelled `C:\ws`, and the former never
/// prefix-matches the latter, so without this the fence would refuse every write inside the
/// workspace while still refusing the ones outside it.
///
/// A share's verbatim path, `\\?\UNC\server\share\ws`, becomes `\\server\share\ws` for that reason
/// and for what runs in the directory: PowerShell resolves no relative path against a verbatim
/// location, and a glob matches nothing beneath one, so a session held at the verbatim spelling
/// would read and search an empty directory. A mapped drive canonicalizes to its share, so it is
/// held the same way.
///
/// `pub(crate)` because the tools canonicalize too, for the file they are about to open. This is
/// the tree's one answer to what shape a path is in, so everything that produces one goes through
/// it; [`accept_cwd`] is where a working directory does.
pub fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = path.components();
        // Rebuilt from the remaining components rather than by trimming the rendered string. A
        // path is a sequence of `OsStr`s, not text: `to_string_lossy` would replace any unpaired
        // surrogate in a Windows filename with U+FFFD, and comparing a boundary against a path
        // that has silently changed is exactly the class of bug this function exists to fix.
        let designator = match components.next() {
            Some(Component::Prefix(prefix)) => match prefix.kind() {
                // An ASCII drive letter by construction, so this part can be built as text.
                Prefix::VerbatimDisk(letter) => {
                    Some(std::ffi::OsString::from(format!("{}:", letter as char)))
                }
                Prefix::VerbatimUNC(server, share) => {
                    let mut designator = std::ffi::OsString::from(r"\\");
                    designator.push(server);
                    designator.push(r"\");
                    designator.push(share);
                    Some(designator)
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(designator) = designator {
            let mut rebuilt = PathBuf::from(designator);
            rebuilt.extend(components);
            return rebuilt;
        }
    }
    path
}

/// Whether a directory's path is valid Unicode, which a working directory's has to be. The session
/// row, the prompt and every client carry a directory as text, so one whose path is not text would
/// be recorded, and told to the model, as a different directory that is not there.
pub fn is_unicode(path: &Path) -> bool {
    path.to_str().is_some()
}

/// Why a directory [`is_unicode`] does not hold for is refused, worded to follow the path as
/// [`judge_directory`]'s other reasons are.
const NOT_UNICODE: &str = "resolves to a path that is not valid Unicode";

/// Admit a working directory named from outside the process: an HTTP `working_directory`, an ACP
/// `cwd`, a `/cd` argument. Returns the canonical spelling, which is what the session row records
/// and what the write fence, the prompt and every relative tool path are then derived from.
///
/// One definition because the working directory is the writable boundary at `workspace` and the
/// directory a scheduled gate is re-checked in, and a door judging it with its own subset of these
/// checks would record its own spelling.
pub fn accept_cwd(path: &Path) -> crate::error::Result<PathBuf> {
    judge_directory(path).map_err(|reason| {
        crate::error::MekaError::Usage(format!("working directory '{}' {reason}", path.display()))
    })
}

/// Whether `path` names a directory that is there and that [`is_unicode`] holds for, and its
/// canonical spelling when it does; the failure is the reason, worded to follow the path, so each
/// door prefixes its own noun.
///
/// What [`accept_cwd`] asks of a working directory, [`accept_worker_scope`] of every directory a
/// sub-agent holds and an import of every directory an archive names, so a list entry is judged
/// in the words a working directory is.
pub fn judge_directory(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("is not an absolute path".to_string());
    }
    // The kernel reads a path up to its first NUL, so the directory the OS would open is not the
    // one the caller spelled.
    if path.as_os_str().to_string_lossy().contains('\0') {
        return Err("contains a NUL byte".to_string());
    }
    let canonical = match std::fs::canonicalize(path) {
        Ok(canonical) => strip_verbatim(canonical),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err("does not exist".to_string());
        }
        Err(error) => return Err(format!("cannot be resolved: {error}")),
    };
    if !canonical.is_dir() {
        return Err("is not a directory".to_string());
    }
    if !is_unicode(&canonical) {
        return Err(NOT_UNICODE.to_string());
    }
    Ok(canonical)
}

/// Whether `path` names a directory that can be a workspace root, and its canonical spelling when
/// it does; the failure is the reason, worded to follow the path as [`judge_directory`]'s are.
///
/// What an editor's `additionalDirectories` entry and a directory a confined sub-agent holds are
/// both asked, so a root is admitted by one rule whichever door names it: a directory
/// [`judge_directory`] holds for that [`refuse_masked_root`] does not refuse.
pub fn accept_root(path: &Path, directories: &Directories) -> Result<PathBuf, String> {
    let canonical = judge_directory(path)?;
    refuse_masked_root(&canonical, directories)?;
    Ok(canonical)
}

/// The refusal of a canonical directory the sandbox masks ([`is_system_root`]) as a workspace
/// root, worded to follow the path: a boundary holding a masked directory holds nothing, and
/// [`usable_roots`] drops it at every use.
fn refuse_masked_root(canonical: &Path, directories: &Directories) -> Result<(), String> {
    if is_system_root(canonical, directories) {
        return Err("is a system directory the sandbox masks".to_string());
    }
    Ok(())
}

/// The process's own directory, in its canonical spelling where it resolves, which is how a
/// session holds its working directory ([`pinned_root`]): what a door that names no directory
/// records, so the row it writes is one a later use still takes.
pub fn process_directory() -> std::io::Result<PathBuf> {
    let directory = std::env::current_dir()?;
    Ok(std::fs::canonicalize(&directory)
        .map(strip_verbatim)
        .unwrap_or(directory))
}

/// Where Meka was launched, which a new session of the screen or of a one-shot run opens in and a
/// bare `/cd` returns to: the process directory ([`process_directory`]); `.` with a warning when it
/// cannot be read. Refused when its path is not valid Unicode, as [`judge_directory`] refuses a
/// directory named from outside.
pub fn launch_directory() -> crate::error::Result<PathBuf> {
    let directory = process_directory().unwrap_or_else(|error| {
        tracing::warn!("failed to read the process working directory at startup: {error}");
        PathBuf::from(".")
    });
    if !is_unicode(&directory) {
        return Err(crate::error::MekaError::Usage(format!(
            "working directory '{}' {NOT_UNICODE}",
            directory.display()
        )));
    }
    Ok(directory)
}

/// The spelling to match a recorded working directory against when a listing is filtered by one:
/// the canonical spelling while the directory resolves, since that is what every door recorded, and
/// the given one otherwise, since a session whose directory has since been deleted still has a row
/// to find.
pub fn cwd_filter(path: &Path) -> PathBuf {
    accept_cwd(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The filesystem scope a spawn call states for a sub-agent, in the three fields the call names.
///
/// Two states share the type: the request as the parent spelled it, and the scope
/// [`accept_worker_scope`] settled from it, every directory canonical and the lists merged. The
/// spec records the settled one, and a follow-up hands it back through the same acceptor, so what
/// a worker holds on its second turn was judged by the rule its first was.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerScope {
    /// Where the worker works: its shell's directory and the base of its relative paths.
    pub working_directory: PathBuf,
    /// The rest of its workspace, with the working directory's rights.
    pub additional_workspace_directories: Vec<PathBuf>,
    /// What it reads beyond its workspace.
    pub additional_readable_directories: Vec<PathBuf>,
}

/// A directory list stated beside no working directory, which [`WorkerScope::from_fields`]
/// refuses; each door words the refusal for its own reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListWithoutWorkingDirectory;

impl WorkerScope {
    /// The scope three fields state, or `None` when they state nothing: the one rule for the
    /// spawn call and for the spec, which record the same three fields. A list beside no working
    /// directory is refused, never read as bare: bare is the wider reading, the parent's whole
    /// scope, and a list is a shaped scope that says where the worker works.
    pub fn from_fields(
        working_directory: Option<PathBuf>,
        additional_workspace_directories: Vec<PathBuf>,
        additional_readable_directories: Vec<PathBuf>,
    ) -> Result<Option<Self>, ListWithoutWorkingDirectory> {
        match working_directory {
            Some(working_directory) => Ok(Some(Self {
                working_directory,
                additional_workspace_directories,
                additional_readable_directories,
            })),
            None if additional_workspace_directories.is_empty()
                && additional_readable_directories.is_empty() =>
            {
                Ok(None)
            }
            None => Err(ListWithoutWorkingDirectory),
        }
    }

    /// Whether either list names anything: what makes a scope confine, as opposed to a bare
    /// working directory that only places the worker.
    pub(crate) fn has_lists(&self) -> bool {
        !self.additional_workspace_directories.is_empty()
            || !self.additional_readable_directories.is_empty()
    }
}

/// A parent's reach, as a worker's scope is judged against it: the level the parent holds at the
/// door, and the cells its workspace and reads live in. One value rather than four arguments,
/// because the four describe one agent and a door that paired one agent's level with another's
/// directories would judge a reach nobody has.
pub struct ParentReach<'a> {
    pub level: crate::permission::Permission,
    pub cwd: &'a SharedCwd,
    pub roots: &'a SharedRoots,
    pub reads: &'a ReadScope,
}

/// Admit the scope a parent names for a sub-agent, at the level the sub-agent will run.
///
/// One definition for both doors a shaped worker comes through, `agent_spawn` and
/// `agent_followup`, so the scope a follow-up rebuilds is judged by the rule the spawn was. Every
/// refusal happens here, before either door has written anything, and the level rules come
/// before any path is touched: a list beside `unrestricted` confines nothing, and anything beside
/// `none` places nothing, since nothing reads there. Every entry is judged, and one refusal names
/// each that fails, so the parent fixes the call once rather than learning of one entry per spawn.
///
/// Each directory is resolved against the parent's working directory when relative and then
/// judged three times in one order: within the parent's reach with what exists resolved and the
/// rest as spelled, so one outside it is refused the same way whether or not it exists and the
/// refusal names the spelling rather than where a link leads; then as a directory that is there
/// ([`judge_directory`]), where a missing one inside the reach is told so, since the parent can
/// see that much itself; then within the reach once more, canonical, so a link swapped between
/// the two resolutions lands where it was judged. A directory the sandbox masks is refused below
/// `unrestricted` ([`refuse_masked_root`]), since a boundary holding it holds nothing; with
/// [`judge_directory`] that is the rule an editor's roots are admitted by ([`accept_root`]). The
/// working directory and the workspace list are judged by what the worker does
/// there, against the parent's writes when the worker writes and its reads otherwise; the
/// readable list against its reads alone.
///
/// Merged rather than refused: a repeat, a workspace entry inside the working directory or
/// another entry, a readable entry inside the workspace, and a directory named in both lists,
/// which the workspace keeps.
pub fn accept_worker_scope(
    parent: &ParentReach<'_>,
    worker_level: crate::permission::Permission,
    requested: &WorkerScope,
) -> crate::error::Result<WorkerScope> {
    use crate::{error::MekaError, permission::Permission};

    match worker_level {
        Permission::Unrestricted if requested.has_lists() => {
            return Err(MekaError::Usage(
                "`additional_workspace_directories` and `additional_readable_directories` confine \
                 a sub-agent, and one at `unrestricted` is confined by nothing; name a lower level"
                    .to_string(),
            ));
        }
        Permission::None => {
            return Err(MekaError::Usage(
                "a sub-agent at `none` reads nothing, so `working_directory` and the directory \
                 lists place nothing; name a higher level or leave them out"
                    .to_string(),
            ));
        }
        _ => {}
    }
    let writes = worker_level == Permission::Workspace;
    let masked = worker_level != Permission::Unrestricted;

    let admit = |field: &str, entry: &Path, writes: bool| -> Result<PathBuf, String> {
        let resolved = resolve_against_cwd(parent.cwd, entry);
        let within_reach = |directory: &Path| {
            admit_within_parent_reach(parent, writes, &resolved, directory)
                .map_err(|error| format!("`{field}`: {error}"))
        };
        let named = |reason: String| format!("`{field}`: '{}' {reason}", resolved.display());
        within_reach(&resolved)?;
        let canonical = judge_directory(&resolved).map_err(named)?;
        within_reach(&canonical)?;
        if masked {
            refuse_masked_root(&canonical, &parent.reads.boundary.directories).map_err(named)?;
        }
        Ok(canonical)
    };

    let working_directory = admit("working_directory", &requested.working_directory, writes);
    let workspace_entries: Vec<Result<PathBuf, String>> = requested
        .additional_workspace_directories
        .iter()
        .map(|entry| admit("additional_workspace_directories", entry, writes))
        .collect();
    let readable_entries: Vec<Result<PathBuf, String>> = requested
        .additional_readable_directories
        .iter()
        .map(|entry| admit("additional_readable_directories", entry, false))
        .collect();
    let refusals: Vec<String> = std::iter::once(&working_directory)
        .chain(&workspace_entries)
        .chain(&readable_entries)
        .filter_map(|entry| entry.as_ref().err().cloned())
        .collect();
    if !refusals.is_empty() {
        return Err(MekaError::Usage(refusals.join("\n")));
    }
    let working_directory = working_directory.map_err(MekaError::Usage)?;

    let workspace = retain_broadest(
        std::iter::once(working_directory.clone()).chain(workspace_entries.into_iter().flatten()),
    );
    let additional_workspace_directories: Vec<PathBuf> = workspace
        .iter()
        .filter(|directory| **directory != working_directory)
        .cloned()
        .collect();
    let readable: Vec<PathBuf> = readable_entries.into_iter().flatten().collect();
    let additional_readable_directories: Vec<PathBuf> =
        retain_broadest(workspace.iter().cloned().chain(readable))
            .into_iter()
            .filter(|directory| !workspace.contains(directory))
            .collect();

    Ok(WorkerScope {
        working_directory,
        additional_workspace_directories,
        additional_readable_directories,
    })
}

/// Admit the scope a sub-agent's spawn recorded, for a follow-up: [`accept_worker_scope`] at the
/// level the sub-agent runs at now, with every recorded directory held to itself.
///
/// A spec records the scope its spawn settled, every directory canonical, and the acceptor
/// resolves whatever it is handed. A worker that writes a directory above one it holds can put a
/// link where that one stood, and the acceptor alone would then hand it where the link leads: a
/// directory of its parent's that its spawn never named. So each recorded directory, the working
/// directory and both lists, must still resolve to itself, by the comparison a root is pinned by
/// ([`resolves_to_itself`]); one that resolves elsewhere is refused, naming its field and both
/// paths, every such entry in one refusal.
///
/// The acceptor judges first, and that order is the point. What it refuses (a directory outside
/// the parent's reach, one that is not there, one the sandbox masks) it refuses in words that say
/// neither where a link leads nor whether anything is there. What it admits lies within the
/// parent's reach in its canonical spelling, so naming where a recorded directory resolves now
/// tells the parent nothing it cannot read for itself.
pub fn accept_recorded_worker_scope(
    parent: &ParentReach<'_>,
    worker_level: crate::permission::Permission,
    recorded: &WorkerScope,
) -> crate::error::Result<WorkerScope> {
    let accepted = accept_worker_scope(parent, worker_level, recorded)?;
    let workspace = recorded
        .additional_workspace_directories
        .iter()
        .map(|directory| ("additional_workspace_directories", directory));
    let readable = recorded
        .additional_readable_directories
        .iter()
        .map(|directory| ("additional_readable_directories", directory));
    let refusals: Vec<String> = std::iter::once(("working_directory", &recorded.working_directory))
        .chain(workspace)
        .chain(readable)
        .filter_map(|(field, directory)| {
            let ResolvesElsewhere { held, resolved } =
                resolves_to_itself(&resolve_against_cwd(parent.cwd, directory))?.err()?;
            Some(format!(
                "`{field}`: '{}' resolves to '{}' since the sub-agent was spawned, and a \
                 follow-up holds a sub-agent to the directories its spawn named",
                held.display(),
                resolved.display()
            ))
        })
        .collect();
    if !refusals.is_empty() {
        return Err(crate::error::MekaError::Usage(refusals.join("\n")));
    }
    Ok(accepted)
}

/// Admit a directory a sub-agent holds against its parent's reach *now*.
///
/// One rule for what a parent's state means for a directory a worker holds, whichever door gave
/// it: every directory of a stated scope, judged by [`accept_worker_scope`] at spawn and again
/// on a follow-up, or the parent's own working directory at spawn, which a bare worker keeps
/// across a follow-up and which is judged here once the parent may have moved. Two doors deciding
/// this separately would let one of them resume a writer under a directory the other refused.
///
/// `writes` says what the worker does there. A directory it writes must lie within the parent's
/// [`writable_roots`] while the parent is at `workspace`, judged component-wise, so a sub-agent's
/// reach is never wider than its parent's; a parent at `unrestricted` writes everywhere and bounds
/// nothing, and one below `workspace` can spawn no writer, so there is nothing to compare. Every
/// directory, written or only read, must lie within the parent's reads when those are confined:
/// a worker reads what it holds, so one the parent can no longer read is a reader the parent
/// could not spawn today. The directory is judged with every component that exists resolved and
/// the rest as spelled ([`resolve_existing_prefix`]), so one outside the reach is refused the
/// same way whether or not it exists, and a refusal names `shown`, the spelling the caller used,
/// rather than where a link leads.
pub fn admit_within_parent_reach(
    parent: &ParentReach<'_>,
    writes: bool,
    shown: &Path,
    directory: &Path,
) -> Result<(), String> {
    if writes && parent.level == crate::permission::Permission::Workspace {
        let reach = writable_roots(parent.cwd, parent.roots, &parent.reads.boundary.directories);
        if !is_within_roots(&resolve_existing_prefix(directory), &reach) {
            let where_to = if reach.is_empty() {
                "no directory of this session's workspace currently resolves".to_string()
            } else {
                format!(
                    "this session's writes land under {}",
                    reach
                        .iter()
                        .map(|root| root.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            return Err(format!(
                "'{}' resolves outside this session's workspace: {where_to}, and a sub-agent's \
                 reach cannot exceed its parent's",
                shown.display()
            ));
        }
    }
    parent
        .reads
        .admit_within_reach(parent.level, parent.cwd, shown, directory)
}

/// The roots that lie within one of `own` and one of `bound` alike: of two nested roots the inner
/// one, and nothing of two apart.
fn reached_by_both(own: &[PathBuf], bound: &[PathBuf]) -> Vec<PathBuf> {
    let mut both: Vec<PathBuf> = Vec::new();
    for root in own {
        for outer in bound {
            let inner = if is_within_roots(root, std::slice::from_ref(outer)) {
                root
            } else if is_within_roots(outer, std::slice::from_ref(root)) {
                outer
            } else {
                continue;
            };
            if !both.contains(inner) {
                both.push(inner.clone());
            }
        }
    }
    both
}

/// Whether `path` lies within one of `roots`.
///
/// Split out so the fence and its tests agree on what containment means, and so a root that equals
/// the path is a hit: writing *to* a workspace root's own path is a write inside it.
///
/// Both sides are put in the same normal form here rather than at each call site. Callers arrive
/// from two directions, `canonicalize` (verbatim on Windows) and lexical normalization of a path
/// that does not exist yet (never verbatim), and a comparison that assumed either one would be
/// wrong half the time.
pub(crate) fn is_within_roots(path: &std::path::Path, roots: &[PathBuf]) -> bool {
    let path = strip_verbatim(path.to_path_buf());
    roots
        .iter()
        .any(|root| path.starts_with(strip_verbatim(root.clone())))
}

/// Resolve every component of `path` that already exists, leaving the rest as spelled.
///
/// This is what the kernel does when the path is finally opened, computed ahead of time so a
/// boundary check and the syscall agree about which file is meant. Walking forward rather than
/// canonicalizing the whole path matters because the target often does not exist, and
/// `canonicalize` fails outright on a missing tail. Every boundary judges a path through this, the
/// read fence and the spawn acceptors included, so a path outside a boundary is refused the same
/// way whether or not it exists: `canonicalize` alone answers "not found" for a missing one and
/// "outside" for one that is there, and a confined session could learn from the difference which
/// paths exist.
///
/// `..` pops the *resolved* accumulator, not the spelling, which is the whole point: `<root>/L/..`
/// where `L` is a symlink lands where the kernel lands, not where the text suggests. A link whose
/// target is missing is followed too, its target spliced into the walk, so a name behind it is
/// judged where the open would fail rather than at the link: left at the link, a dangling link
/// inside the roots would answer "not found" for a missing target and "outside" for one that is
/// there, and tell a confined session which paths outside exist.
///
/// What this closes is the deterministic escape: a symlink already planted on the path resolves
/// here and is caught by the boundary check that follows. What it does not close is the race, since
/// a component verified here can be swapped for a symlink before the open; closing that needs the
/// walk to hold a directory descriptor and write through `openat`/`renameat`. The sandbox is
/// documented as defense against an agent damaging user data by accident rather than as an
/// adversarial boundary, and winning this race requires a concurrent writer deliberately planting
/// the symlink mid-call, so the residual is accepted.
///
/// `path` is absolute, as every caller's is after [`resolve_against_cwd`]: `canonicalize` resolves
/// a relative one against the process's directory, which is not the session's.
pub fn resolve_existing_prefix(path: &Path) -> PathBuf {
    // A path that exists in full resolves in one call, and that is what a walk asks for every
    // entry it visits; the component walk below is for a path with a missing tail.
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return strip_verbatim(resolved);
    }
    // The components still to walk, front first; a link's target is spliced in ahead of the rest,
    // so the walk continues from where the link leads, as the kernel's would.
    let mut remaining: std::collections::VecDeque<std::ffi::OsString> = path
        .components()
        .map(|component| component.as_os_str().to_os_string())
        .collect();
    let mut out = PathBuf::new();
    let mut follows = 0;
    while let Some(part) = remaining.pop_front() {
        if part == "." {
            continue;
        }
        if part == ".." {
            out.pop();
            continue;
        }
        // Pushing a root or a prefix replaces the accumulator, which is what an absolute link
        // target spliced in asks for.
        out.push(&part);
        if let Ok(resolved) = std::fs::canonicalize(&out) {
            // Stripped, or the accumulator switches spelling mid-walk: the first existing
            // component turns `C:\ws` into `\\?\C:\ws` and every component after it is pushed
            // onto the verbatim form.
            out = strip_verbatim(resolved);
            continue;
        }
        // A component that does not exist cannot be a symlink, so the rest of the path is a
        // pure spelling; one that is there and still does not resolve is a link whose target is
        // missing. Past the kernel's own limit a chain of links is left as spelled, which keeps
        // it inside the roots, where the read fails on its own.
        if follows >= SYMLINK_FOLLOW_LIMIT {
            continue;
        }
        let Ok(target) = std::fs::read_link(&out) else {
            continue;
        };
        follows += 1;
        out.pop();
        for component in target.components().rev() {
            remaining.push_front(component.as_os_str().to_os_string());
        }
    }
    out
}

/// How many links one resolution follows before giving up on the chain: the kernel's own
/// `MAXSYMLINKS`, so a loop is judged where the open would fail.
const SYMLINK_FOLLOW_LIMIT: usize = 40;

/// Normalize `.` and `..` textually, without consulting the filesystem.
///
/// The filesystem cannot help for the case this exists for: a `file_write` naming a path that does
/// not exist yet, which is most of them. `canonicalize` fails on a missing path, so the only way to
/// judge `<root>/../../etc/passwd` *before* creating anything is to resolve the components as
/// text. It is not a substitute for canonicalization, which still runs afterwards to catch the
/// symlinked ancestor this pass cannot see.
fn normalize_lexically(path: &std::path::Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Per-path write locks, so two tool calls that mutate the same file cannot interleave.
///
/// One per host rather than one per registry, because the hazard belongs to the file, not to a
/// registry: a sub-agent and its parent hold different `ToolRegistry` instances but write the
/// same disk, and a per-registry lock would let exactly the pair that shares a workspace race.
/// The session materials carry the host's handle to every registry built for it. Keyed on the
/// canonicalized path so two spellings of one file take the same lock.
///
/// The map is a `std::sync::Mutex` holding only `Arc` clones (no `.await` happens inside it, so
/// it never blocks the runtime), while the per-path lock is a `tokio::sync::Mutex`, since it is
/// held across the read/modify/write awaits.
#[derive(Clone, Default)]
pub struct WriteLocks {
    by_path: Arc<std::sync::Mutex<std::collections::HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>>,
}

impl WriteLocks {
    /// Acquire the write lock for `canonical`, creating it on first use, or answer
    /// [`MekaError::Interrupted`](crate::error::MekaError::Interrupted) when `stop` fires first.
    ///
    /// The wait is raced against the waiting call's own stop because the holder can wait on
    /// something no one bounds (an editor answering `fs/write_text_file`): unraced, a stopped call
    /// would hang behind it, and its session's turn with it. A lock free at once is taken whether
    /// or not `stop` has fired, so a call that never waits behaves as it would without the race.
    ///
    /// Entries whose only remaining owner is the map are dropped on the way past, which keeps it
    /// bounded by the number of files being written *concurrently* rather than by every file the
    /// session has ever touched.
    pub(crate) async fn lock_path(
        &self,
        canonical: &Path,
        stop: &tokio_util::sync::CancellationToken,
    ) -> crate::error::Result<tokio::sync::OwnedMutexGuard<()>> {
        let lock = {
            let mut by_path = crate::sync::lock(&self.by_path);
            by_path.retain(|_, held| Arc::strong_count(held) > 1);
            Arc::clone(
                by_path
                    .entry(canonical.to_path_buf())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        tokio::select! {
            biased;
            guard = lock.lock_owned() => Ok(guard),
            () = stop.cancelled() => Err(crate::error::MekaError::Interrupted),
        }
    }
}

/// The write boundary as a tool sees it: whether one applies right now, and what it admits.
///
/// Carries the *live* permission handle rather than a snapshot, so a `/permission` change mid-turn
/// reaches the next write rather than the next session. Cheap to clone; every field is shared.
#[derive(Clone)]
pub struct WriteScope {
    permission: crate::permission::SharedPermission,
    roots: SharedRoots,
    locks: WriteLocks,
    /// Set only by [`WriteScope::deny_all`]. A separate flag rather than an empty root list,
    /// because an empty list does not mean "nothing": [`writable_roots`] always folds in the cwd,
    /// so as the closed fallback it would in fact be a cwd-wide grant. There has to be a state
    /// that means *no* root, and the root list cannot express it.
    denied: bool,
    /// The installation whose own directories no workspace root reaches.
    directories: Directories,
    /// The scope of the session that spawned this one, and that session's working directory:
    /// every write this one admits lands within that one's reach too, judged at that session's
    /// level as it stands. A sub-agent's level follows its parent's as it moves, and its reach
    /// does with it, so a parent lowered while the sub-agent runs narrows it at once rather than
    /// at its next follow-up.
    outer: Option<Arc<(WriteScope, SharedCwd)>>,
}

impl WriteScope {
    pub fn new(
        permission: crate::permission::SharedPermission,
        roots: SharedRoots,
        locks: WriteLocks,
        directories: &Directories,
    ) -> Self {
        Self {
            permission,
            roots,
            denied: false,
            locks,
            directories: directories.clone(),
            outer: None,
        }
    }

    /// This scope, held within `parent`'s, the scope of the session that spawned this one, whose
    /// working directory is `parent_cwd`.
    #[must_use]
    pub fn within(mut self, parent: Self, parent_cwd: SharedCwd) -> Self {
        self.outer = Some(Arc::new((parent, parent_cwd)));
        self
    }

    /// The installation whose own directories this boundary keeps out of every workspace, which
    /// the shell's sandbox masks too.
    pub fn directories(&self) -> &Directories {
        &self.directories
    }

    /// The write lock for `canonical`, from the map every scope built for this host shares, or
    /// `Interrupted` when the calling work's `stop` fires while it waits; see
    /// [`WriteLocks::lock_path`].
    pub async fn lock_path(
        &self,
        canonical: &Path,
        stop: &tokio_util::sync::CancellationToken,
    ) -> crate::error::Result<tokio::sync::OwnedMutexGuard<()>> {
        self.locks.lock_path(canonical, stop).await
    }

    /// The roots a write must land under at `level`, or `None` when that level imposes no
    /// boundary.
    ///
    /// Only `unrestricted` disclaims a boundary, by definition; an approved call runs at its own
    /// level and reaches no further. Every other level, `none` and `read` included, is confined
    /// here: a level that should never reach a write door must fail closed if one is ever wired to
    /// it. The level is the caller's, read once at its enforcement site, never re-read off the
    /// handle here: a door that judged the call at one level must not confine it at another.
    ///
    /// Held within the parent's scope when there is one ([`Self::within`]): the roots are those
    /// both reach, of two nested roots the inner one. The parent's level is read off its handle
    /// here, since it is another session's, which a call of this one does not read.
    pub(crate) fn confined_to_at(
        &self,
        level: crate::permission::Permission,
        cwd: &SharedCwd,
    ) -> Option<Vec<PathBuf>> {
        let own = self.own_confinement_at(level, cwd);
        let Some((parent, parent_cwd)) = self.outer.as_deref() else {
            return own;
        };
        match (
            own,
            parent.confined_to_at(parent.permission.get(), parent_cwd),
        ) {
            (own, None) => own,
            (None, bound) => bound,
            (Some(own), Some(bound)) => Some(reached_by_both(&own, &bound)),
        }
    }

    /// [`Self::confined_to_at`] for this scope's own roots alone.
    fn own_confinement_at(
        &self,
        level: crate::permission::Permission,
        cwd: &SharedCwd,
    ) -> Option<Vec<PathBuf>> {
        if self.denied {
            return Some(Vec::new());
        }
        match level {
            // Only the level that disclaims a boundary is exempt. Written as an allow-list rather
            // than `Workspace => Some(..), _ => None`, because that catch-all fails open: `none`
            // and `read` normally never reach a write door, but `[tools.tool_permissions]`
            // overrides a tool's required level with no floor, so `file_write = "read"` dispatches
            // the tool at `read` and the fence must still confine it.
            //
            // At `none` and `read` this yields the workspace roots rather than nothing, which is a
            // deliberate difference from `Confinement::resolve`, whose catch-all is `ReadOnly` and
            // grants no write at all. The two are *not* the same decision:
            //
            // - `Confinement::resolve` answers "what may a command Meka did not write do", and the
            //   honest answer at `read` is nothing.
            // - This answers "where may a tool the operator deliberately lowered write", and a
            //   `file_write = "read"` override is a statement that the tool should be usable at
            //   that level. Refusing it outright would make the override a no-op with no
            //   diagnostic; confining it to the workspace roots is the narrowest reading that still
            //   honors what was configured.
            //
            // So the override can only ever narrow *reach*: it never escapes the roots, and it
            // cannot touch `shell_execute`, which stays closed at `read` regardless.
            crate::permission::Permission::Unrestricted => None,
            _ => Some(writable_roots(cwd, &self.roots, &self.directories)),
        }
    }

    /// Judge one write target, returning the refusal sentence when it falls outside the boundary.
    ///
    /// `target` should be canonical where the caller can manage it and lexically normalized where
    /// it cannot (a path being created). Both are checked the same way; the difference is only in
    /// how much the caller has been able to resolve. The refusal names `target`; every door
    /// words it with the spelling its caller used through [`Self::admit_shown`], so this is the
    /// tests' shorthand.
    #[cfg(test)]
    pub(crate) fn admit(&self, cwd: &SharedCwd, target: &std::path::Path) -> Result<(), String> {
        self.admit_shown(cwd, target, target)
    }

    /// Judge one write target, worded with `shown`, the spelling the caller used, rather than
    /// with the resolved `target`: a refusal that named where a link leads would give away a name
    /// the boundary keeps.
    pub fn admit_shown(
        &self,
        cwd: &SharedCwd,
        shown: &std::path::Path,
        target: &std::path::Path,
    ) -> Result<(), String> {
        self.admit_shown_at(self.permission.get(), cwd, shown, target)
    }

    /// [`Self::admit_shown`] at a level the caller has already read. The approval door asks this
    /// with the level it admitted the call at, so the refusal it reports ahead of the prompt is
    /// the one the write would meet, not one read off the handle a moment later.
    pub fn admit_shown_at(
        &self,
        level: crate::permission::Permission,
        cwd: &SharedCwd,
        shown: &std::path::Path,
        target: &std::path::Path,
    ) -> Result<(), String> {
        self.admit_with_private(
            level,
            cwd,
            shown,
            target,
            &private_directories(&self.directories),
        )
    }

    /// [`Self::admit_shown_at`] with Meka's private directories taken as a parameter, so a test
    /// can tell a refusal that is theirs from one that is the roots'.
    fn admit_with_private(
        &self,
        level: crate::permission::Permission,
        cwd: &SharedCwd,
        shown: &std::path::Path,
        target: &std::path::Path,
        private: &[PathBuf],
    ) -> Result<(), String> {
        let Some(roots) = self.confined_to_at(level, cwd) else {
            return Ok(());
        };
        let candidate = normalize_lexically(target);
        // Meka's own store is never a workspace, whatever roots the session holds: a root at
        // `$HOME` contains `~/.config/meka`, and a confined agent that can rewrite `config.toml` or
        // `meka.db` has left every boundary that file describes. The sandbox masks the same
        // directories from the shell; this is the same rule at the in-process door.
        if let Some(directory) = PrivateDirectories::among(private.to_vec()).holding(&candidate) {
            return Err(format!(
                "'{}' is inside Meka's own directory {}, which no workspace root reaches. Only \
                 `unrestricted` writes there.",
                shown.display(),
                directory.display()
            ));
        }
        if is_within_roots(&candidate, &roots) {
            return Ok(());
        }
        // Names the roots rather than just refusing: the model cannot see the boundary from the
        // tool schema, and without them its next attempt is a guess. Empty is a real state (the
        // working directory was deleted), and saying so beats reporting an empty list.
        let where_to = if roots.is_empty() {
            "no workspace root currently resolves, so no write can land anywhere".to_string()
        } else {
            format!(
                "writes must land under {}",
                roots
                    .iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        Err(format!(
            "'{}' resolves outside the workspace: below `unrestricted` {}. Pick a path inside, or \
             ask for `unrestricted` if it genuinely belongs elsewhere.",
            shown.display(),
            where_to
        ))
    }

    /// A scope that admits nothing, for a registry that never registered the core tools and so
    /// holds no permission handle to judge against.
    ///
    /// Unreachable in production: both `build_default` and `build_for_subagent` call
    /// `register_core_tools` before the session-scoped pass. It exists so the fallback is
    /// *closed*. A registry that cannot tell whether a boundary applies must refuse rather than
    /// assume there is none, which is the direction a missing scope would otherwise fail in.
    pub fn deny_all(directories: &Directories) -> Self {
        Self {
            permission: crate::permission::SharedPermission::new(
                crate::permission::Permission::None,
                crate::permission::EnabledPermissions::DEFAULT,
            ),
            roots: SharedRoots::default(),
            locks: WriteLocks::default(),
            denied: true,
            directories: directories.clone(),
            outer: None,
        }
    }

    /// A scope that confines nothing, for tools under test that are not exercising the boundary.
    #[cfg(any(test, feature = "testing"))]
    pub fn unconfined() -> Self {
        Self::new(
            crate::permission::SharedPermission::new(
                crate::permission::Permission::Unrestricted,
                crate::permission::EnabledPermissions::ALL,
            ),
            roots_for_test(),
            WriteLocks::default(),
            &Directories::new(None, None),
        )
    }

    /// A scope confined to `roots`, for tests that *are* exercising the boundary.
    #[cfg(any(test, feature = "testing"))]
    pub fn confined(roots: Vec<PathBuf>) -> Self {
        Self::new(
            crate::permission::SharedPermission::new(
                crate::permission::Permission::Workspace,
                crate::permission::EnabledPermissions::ALL,
            ),
            SharedRoots::new(roots),
            WriteLocks::default(),
            &Directories::new(None, None),
        )
    }
}

/// The ordered set of roots to anchor a glob at when the caller named no explicit path: `cwd`
/// first, then each additional root, with only *exact* repeats dropped.
///
/// The counterpart to [`search_roots`] for a tool that builds one rooted pattern per root rather
/// than descending from it. Containment must not drop anything here: `file_find` turns each root
/// into `<root>/<pattern>`, and a glob's `*` does not cross `/`, so a workspace of `/work` plus
/// `cwd = /work/main` would answer `*.md` from `/work/*.md` alone and miss `/work/main/README.md`
/// entirely. That is the exact "the agent says a file you can see doesn't exist" failure multi-root
/// support exists to prevent, so nested roots are all kept and the caller deduplicates the
/// matches instead.
pub fn glob_roots(cwd: &SharedCwd, roots: &SharedRoots) -> Vec<PathBuf> {
    let mut kept: Vec<PathBuf> = Vec::new();
    for path in std::iter::once(cwd.get()).chain(roots.get()) {
        if !kept.contains(&path) {
            kept.push(path);
        }
    }
    kept
}

/// Mount `directory` a second time at `other` and run `child`, a test of the calling test binary,
/// where both mounts stand, with `base` in the environment variable `variable`; the child must
/// pass. The mount is made in a mount namespace of the fixture's own, where it needs no
/// privilege, and what asks is a child because a process with threads cannot enter a namespace.
/// Skipped, saying so, where the system gives no such namespace.
#[cfg(any(test, feature = "testing"))]
#[cfg(target_os = "linux")]
#[allow(
    clippy::expect_used,
    clippy::panic,
    reason = "a test fixture panics on failure by design"
)]
pub fn asked_where_mounted_twice_for_test(
    directory: &Path,
    other: &Path,
    child: &str,
    variable: &str,
    base: &Path,
) {
    let in_a_namespace = || {
        let mut unshare = std::process::Command::new("unshare");
        unshare.args(["--user", "--map-root-user", "--mount"]);
        unshare
    };
    match in_a_namespace().arg("true").output() {
        Ok(output) if output.status.success() => {}
        refused => {
            eprintln!("skipping: no mount namespace of its own on this system: {refused:?}");
            return;
        }
    }
    let ran = in_a_namespace()
        .args([
            "sh",
            "-c",
            r#"mount --bind "$1" "$2" && exec "$3" --exact "$4" --ignored --nocapture"#,
            "sh",
        ])
        .arg(directory)
        .arg(other)
        .arg(std::env::current_exe().expect("the test binary"))
        .arg(child)
        .env(variable, base)
        .output()
        .expect("the child runs");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    assert!(
        ran.status.success() && said.contains("1 passed"),
        "{child}, asked where {} is also mounted at {}: {said}",
        directory.display(),
        other.display()
    );
}

/// Canonicalize a path the way Meka does, for tests that compare against Meka's own output.
///
/// `std::fs::canonicalize` hands back a `\\?\`-prefixed path on Windows, and every production
/// caller runs the result through [`strip_verbatim`]. A test that skips that step asserts against
/// the one spelling Meka never produces, and passes everywhere `strip_verbatim` is the identity, so
/// the failure is Windows-only. A named helper rather than a `.map(strip_verbatim)` a test can
/// forget.
#[cfg(any(test, feature = "testing"))]
#[allow(clippy::panic, reason = "a test fixture panics on failure by design")]
pub fn canonical_for_test(path: impl AsRef<std::path::Path>) -> PathBuf {
    std::fs::canonicalize(path.as_ref())
        .map(strip_verbatim)
        .unwrap_or_else(|error| panic!("canonicalize {}: {error}", path.as_ref().display()))
}

/// Construct a fresh [`SharedCwd`] pointing at the process cwd, for use in tests that need to
/// instantiate a tool but don't exercise the per-session cwd resolution path. Tests using absolute
/// paths or `tempdir()` are unaffected by the value here.
#[cfg(any(test, feature = "testing"))]
pub fn cwd_for_test() -> SharedCwd {
    SharedCwd::new(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Construct an empty [`SharedRoots`], for tools under test that don't exercise multi-root search.
#[cfg(any(test, feature = "testing"))]
pub fn roots_for_test() -> SharedRoots {
    SharedRoots::default()
}

#[cfg(test)]
mod tests;
