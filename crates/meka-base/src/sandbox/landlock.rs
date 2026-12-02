//! Landlock: the ABI probe, the ruleset Meka builds for a write scope, and the raw syscall bindings
//! it needs.

use std::path::{Path, PathBuf};

use super::*;

pub(super) fn probe_landlock() -> BackendProbe {
    landlock_probe_from_abi(landlock_abi_or_errno())
}
/// The [`MIN_LANDLOCK_ABI`] policy, split from the syscall so it can be exercised at ABI values
/// this host does not have. Kernels below v3 are the ones that matter and are exactly the ones a
/// developer machine running a current kernel cannot reproduce.
///
/// A kernel without Landlock answers the probe with `ENOSYS`; one that has it but left it out of
/// the boot-time `lsm=` list answers `EOPNOTSUPP`. The remedies differ, a newer kernel against a
/// boot parameter, so the two are told apart rather than folded into "not supported".
pub(super) fn landlock_probe_from_abi(abi: Result<i32, i32>) -> BackendProbe {
    match abi {
        Ok(abi_version) if abi_version >= MIN_LANDLOCK_ABI => {
            BackendProbe::Ok(SandboxCapability::Landlock { abi_version })
        }
        Ok(abi_version) => BackendProbe::Missing {
            reason: format!(
                "Landlock ABI v{abi_version} leaves Unix sockets reachable; v{MIN_LANDLOCK_ABI} \
                 (Linux 7.1+) is required",
            ),
        },
        Err(libc::EOPNOTSUPP) => BackendProbe::Missing {
            reason: "Landlock is built into this kernel but disabled at boot; add `landlock` to \
                     the kernel's `lsm=` list"
                .to_string(),
        },
        Err(_) => BackendProbe::Missing {
            reason: "Landlock LSM not supported by this kernel (needs Linux 5.13+)".to_string(),
        },
    }
}
/// Lowest Landlock ABI Meka will sandbox with on its own.
///
/// v9 (Linux 7.1) is where `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` arrives. Below it no right governs
/// `connect(2)` on a pathname Unix socket, so a "read-only" child can still reach the D-Bus buses
/// and `systemd-run --user`, and have a privileged daemon write on its behalf: not a gap in the
/// filesystem boundary but a way around the whole of it. Meka documents `read` as "this command
/// cannot change the machine", so accepting an older ABI would be promising a boundary the kernel
/// is not enforcing. The truncate right of v3 and the ioctl and scope rights of v5 and v6 come
/// with it.
///
/// Failing closed costs shell at `read` on kernels below 7.1 (Debian 13, RHEL 10, Ubuntu 24.04
/// and 26.04 LTS) that lack Bubblewrap. That is the intended trade: Bubblewrap is auto-preferred
/// whenever `bwrap` is on `PATH`, works on any kernel with user namespaces, and a refusal the user
/// can act on beats a guarantee that quietly does not hold.
pub(super) const MIN_LANDLOCK_ABI: i32 = 9;
/// Lowest Landlock ABI worth enacting inside a Bubblewrap sandbox.
///
/// Lower than [`MIN_LANDLOCK_ABI`] because the layer only ever adds restrictions to a boundary
/// bwrap already holds, so an incomplete one costs nothing. v6 (Linux 6.12) is where it first adds
/// anything the masks do not: the abstract socket namespace and signals to outside processes.
/// Below that the layer would only re-deny writes the read-only bind refuses, for the price of
/// an extra exec.
pub(super) const MIN_LAYER_LANDLOCK_ABI: i32 = 6;
const _: () = assert!(
    MIN_LAYER_LANDLOCK_ABI < MIN_LANDLOCK_ABI,
    "the layer only adds to a boundary bwrap holds, so its floor sits below the standalone one"
);
/// The kernel's Landlock ABI when it clears [`MIN_LAYER_LANDLOCK_ABI`]: what the layer inside
/// Bubblewrap runs at, read by the bwrap probe and by `meka confine` alike.
pub fn layer_landlock_abi() -> Option<i32> {
    landlock_abi_or_errno()
        .ok()
        .filter(|abi| *abi >= MIN_LAYER_LANDLOCK_ABI)
}
/// Raw kernel ABI probe. Reports what the kernel supports, not what Meka will accept: the
/// [`MIN_LANDLOCK_ABI`] policy lives in [`probe_landlock`] so the "too old" case can be reported
/// differently from "no Landlock at all". `Err` carries the `errno` the kernel answered with.
pub(super) fn landlock_abi_or_errno() -> Result<i32, i32> {
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if version >= 1 {
        Ok(version as i32)
    } else {
        Err(unsafe { *libc::__errno_location() })
    }
}
/// One rule of a ruleset: a path and the rights granted beneath it.
///
/// Planned in the parent by [`landlock_grants`], which may allocate, and applied by
/// [`apply_landlock`] after `fork`, which may not. The split is what lets the ruleset be computed
/// from the filesystem (walking siblings, telling files from directories) and still be applied in
/// a `pre_exec` closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandlockGrant {
    pub(crate) path: std::ffi::CString,
    pub(crate) allowed: u64,
}
/// Where the host's input arrives, which no confined command may read: the pseudo-terminals, the
/// input devices a keyboard is read from, raw or through the input layer, and the virtual
/// consoles, their terminals (`/dev/tty0` and on, not the serial ports or `/dev/tty`) and the
/// screens they echo to (`/dev/vcs*`). Each as it resolves, and only what exists.
fn host_input() -> Vec<PathBuf> {
    let mut input: Vec<PathBuf> = ["/dev/pts", "/dev/input"]
        .into_iter()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .collect();
    let numbered = |name: &str, prefix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.bytes().all(|byte| byte.is_ascii_digit()))
    };
    if let Ok(entries) = std::fs::read_dir("/dev") {
        input.extend(entries.flatten().map(|entry| entry.path()).filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    (name.len() > "tty".len() && numbered(name, "tty"))
                        || (name.len() > "hidraw".len() && numbered(name, "hidraw"))
                        || ["vcs", "vcsa", "vcsu"]
                            .iter()
                            .any(|prefix| numbered(name, prefix))
                })
        }));
    }
    input
}
/// The rights a rule on anything but a directory may carry. The kernel answers a rule whose parent
/// is a regular file and whose rights include a directory-class one with `EINVAL`, and a failed
/// `add_rule` takes the whole spawn down.
pub(super) const ACCESS_FILE: u64 = LANDLOCK_ACCESS_FS_EXECUTE
    | LANDLOCK_ACCESS_FS_WRITE_FILE
    | LANDLOCK_ACCESS_FS_READ_FILE
    | LANDLOCK_ACCESS_FS_TRUNCATE
    | LANDLOCK_ACCESS_FS_IOCTL_DEV
    | LANDLOCK_ACCESS_FS_RESOLVE_UNIX;
/// The rules for a confinement: read and execute everywhere, or beneath each readable path alone,
/// but never inside Meka's own directories; every handled right beneath each writable root, every
/// right but socket resolution beneath each scratch directory, and `/dev/null` writable in every
/// confinement.
///
/// `writable` holds the canonical workspace roots (empty for a read-only confinement), `readable`
/// the canonical paths reads are confined to when they are (the roots and the system directories
/// paths), `scratch` the throwaway space a command may fill (its temporary directory, or
/// Bubblewrap's masks), and `private` the canonical directories to hide. Scratch space gets no
/// `RESOLVE_UNIX`: a socket a command creates there is reachable by the domain rule regardless, so
/// the right would only ever reach a socket from outside that a bind put there, such as one in a
/// working directory under `/tmp` bound back through Bubblewrap's mask. Landlock rules only ever
/// add access, so a directory is hidden by never being covered by a rule: the read grant on `/`,
/// or on a readable path, keeps only listing and execution where a private directory lies
/// beneath it, and reading files is granted per sibling along the way down to each private
/// directory, on everything except the private directory and the directories leading to it. A
/// workspace root above a private directory is split the same way, or the root's own rule would
/// hand the store back; the cost is that a file can then be created directly in such a root only by
/// a rule on the root itself, which is the rule being withheld, so new files land in its
/// subdirectories while its existing files stay writable. The host's input ([`host_input`]) is
/// hidden with the private directories, from the read grants and from a root's rule alike, so a
/// workspace root at one of its directories gets no rule at all. Listing stays whole on the path
/// because `READ_DIR` on a directory covers everything beneath it, so granting it per sibling would
/// refuse `ls ~` at `read`; the store's file names and sizes are visible either way, since
/// `stat(2)` is unmediated, and its bytes are what the walk protects. With reads confined, nothing
/// outside the readable paths is covered at all, so a listing there is refused with its contents.
///
/// Each grant is a path rather than a descriptor because the roots can go away: a concurrent
/// `rm -rf` on one between planning and the spawn makes [`apply_landlock`] skip it, which is the
/// restrictive direction, where a descriptor would keep a deleted directory reachable.
pub fn landlock_grants(
    abi_version: i32,
    writable: &[PathBuf],
    readable: Option<&[PathBuf]>,
    scratch: &[PathBuf],
    private: &[PathBuf],
) -> Vec<LandlockGrant> {
    let handled = handled_access_for_abi(abi_version);
    let mut grants = Vec::new();
    for directory in scratch {
        push_grant(
            &mut grants,
            directory,
            handled & !LANDLOCK_ACCESS_FS_RESOLVE_UNIX,
        );
    }
    // `/dev/null` is writable in every confinement, including read-only, as it is under the macOS
    // profile and Bubblewrap's `--dev /dev`: `cmd 2>/dev/null` discards output rather than writing
    // to the machine, and refusing it confines nothing. Resolved first because the rule lands on
    // the inode the descriptor names, and `apply_landlock` opens without following a link: a
    // container that makes `/dev/null` a symlink would otherwise get a rule on the link itself.
    let dev_null = Path::new("/dev/null");
    push_grant(
        &mut grants,
        &std::fs::canonicalize(dev_null).unwrap_or_else(|_| dev_null.to_path_buf()),
        LANDLOCK_ACCESS_FS_WRITE_FILE | LANDLOCK_ACCESS_FS_READ_FILE,
    );
    // The host's input is hidden as Meka's own directories are: opening another terminal's pty, or
    // the keyboard's device, takes what is typed there, a password at a prompt included, from the
    // program it was typed to. A command Meka runs has no terminal of its own (it is started in a
    // session of its own with stdin closed), so nothing it needs is there.
    let mut hidden = private.to_vec();
    hidden.extend(host_input());
    match readable {
        None => read_grants(&mut grants, Path::new("/"), &hidden),
        Some(paths) => {
            for path in paths {
                read_grants(&mut grants, path, &hidden);
            }
        }
    }
    // Every right the ruleset handles beneath each root. "Writable" means the full set rather than
    // just `WRITE_FILE`: creating, removing, renaming and truncating are all separate rights, and
    // a shell that can write bytes but not create a file would fail on the first `>` redirect.
    //
    // A root's rule carries the read right with the rest, so what is hidden from the read grants
    // is hidden from it: a root above a hidden path is split around it, which leaves a root that
    // is one, a workspace at `/dev/pts`, with no rule.
    for root in writable {
        if hidden.iter().any(|path| path.starts_with(root)) {
            sibling_grants(&mut grants, root, &hidden, handled);
        } else {
            push_grant(&mut grants, root, handled);
        }
    }
    grants
}
/// Grant reading and execution beneath `top`: whole when no private directory lies under it, and
/// otherwise listing and execution on `top` with file reads granted per sibling on the way down
/// to each private directory, so the directory itself is never covered.
///
/// A symlink gets nothing, for the reason [`sibling_grants`] skips one: the rule would land on
/// the link's own inode, which carries no directory right, and the kernel refuses the rule with
/// `EINVAL`, taking the spawn down. The readable set carries each path's target beside its
/// name, so the target's own rule is what reads through the link. A regular file takes the
/// rights a file may carry, and a path that is gone grants nothing.
fn read_grants(grants: &mut Vec<LandlockGrant>, top: &Path, private: &[PathBuf]) {
    let Ok(metadata) = std::fs::symlink_metadata(top) else {
        return;
    };
    if metadata.file_type().is_symlink() {
        return;
    }
    if !metadata.is_dir() {
        push_grant(
            grants,
            top,
            (LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE) & ACCESS_FILE,
        );
        return;
    }
    if private.iter().any(|directory| directory.starts_with(top)) {
        push_grant(
            grants,
            top,
            LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_DIR,
        );
        sibling_grants(grants, top, private, LANDLOCK_ACCESS_FS_READ_FILE);
    } else {
        push_grant(
            grants,
            top,
            LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR,
        );
    }
}
/// Grant `rights` on every entry beneath `top` that is neither a private directory nor on the way
/// to one, walking only the directories on those ways. `top` itself gets no rule.
///
/// A symlink entry gets nothing: a rule lands on the inode the descriptor names, and following the
/// link would put the rule on its target, which may be the very directory being hidden. Reading
/// through the link still works wherever the target's own ancestors grant it.
fn sibling_grants(grants: &mut Vec<LandlockGrant>, top: &Path, private: &[PathBuf], rights: u64) {
    let mut excluded: Vec<&Path> = Vec::new();
    for directory in private
        .iter()
        .filter(|directory| directory.starts_with(top))
    {
        for ancestor in directory.ancestors() {
            if !ancestor.starts_with(top) {
                break;
            }
            if !excluded.contains(&ancestor) {
                excluded.push(ancestor);
            }
        }
    }
    for directory in &excluded {
        if private.iter().any(|hidden| hidden == directory) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if excluded.contains(&path.as_path()) {
                continue;
            }
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            let allowed = if metadata.is_dir() {
                rights
            } else {
                rights & ACCESS_FILE
            };
            push_grant(grants, &path, allowed);
        }
    }
}
/// A path whose bytes hold a NUL cannot be named to the kernel; it grants nothing, which is the
/// restrictive direction.
fn push_grant(grants: &mut Vec<LandlockGrant>, path: &Path, allowed: u64) {
    if let Ok(path) =
        std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))
    {
        grants.push(LandlockGrant { path, allowed });
    }
}
/// Apply Landlock restrictions to the current process: the ruleset for `abi_version`, with
/// `grants` as its rules.
///
/// The grants arrive planned, as [`std::ffi::CString`] paths, because this runs after `fork`:
/// planning them here would read the filesystem and allocate, which the safety contract below
/// forbids, so [`landlock_grants`] does that in the parent.
///
/// Landlock rules are additive grants with no deny form, so a writable root cannot have a subtree
/// carved back out of it; the planner expresses a hidden directory by never covering it.
///
/// # Safety
///
/// This function uses raw syscalls and must only be called where the process is single-threaded:
/// in a `pre_exec` context (after fork, before exec), or at the top of `main` before any thread
/// starts, as [`run_confined`] does. All operations are async-signal-safe (syscalls only, no heap
/// allocation).
pub unsafe fn apply_landlock(
    abi_version: i32,
    grants: &[LandlockGrant],
    network: crate::config::Network,
) -> Result<(), i32> {
    unsafe {
        // `PR_SET_NO_NEW_PRIVS` is required for unprivileged Landlock use.
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(*libc::__errno_location());
        }

        let attr = LandlockRulesetAttr {
            handled_access_fs: handled_access_for_abi(abi_version),
            handled_access_net: handled_network_for_abi(abi_version, network),
            scoped: scoped_for_abi(abi_version),
        };

        let ruleset_fd = libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const LandlockRulesetAttr,
            std::mem::size_of::<LandlockRulesetAttr>(),
            0u32,
        ) as i32;
        if ruleset_fd < 0 {
            return Err(*libc::__errno_location());
        }

        for grant in grants {
            // `O_NOFOLLOW`: the planner skipped symlink entries, and a path swapped for a link
            // since then must not put the rule on the link's target.
            let fd = libc::open(
                grant.path.as_ptr(),
                libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            );
            if fd < 0 {
                // A path that cannot be opened grants nothing. Skipping rather than failing keeps
                // a deleted root or a vanished sibling from turning every command into a spawn
                // error, and the effect is restrictive: the confinement stays as tight as it was.
                continue;
            }
            let path_beneath = LandlockPathBeneathAttr {
                allowed_access: grant.allowed,
                parent_fd: fd,
            };
            let ret = libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset_fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &path_beneath as *const LandlockPathBeneathAttr,
                0u32,
            );
            // `close(2)` is permitted to set `errno` even on success, so read the failure reason
            // before releasing the descriptor.
            let error = *libc::__errno_location();
            libc::close(fd);
            if ret < 0 {
                libc::close(ruleset_fd);
                return Err(error);
            }
        }

        let ret = libc::syscall(libc::SYS_landlock_restrict_self, ruleset_fd, 0u32);
        if ret < 0 {
            let error = *libc::__errno_location();
            libc::close(ruleset_fd);
            return Err(error);
        }
        libc::close(ruleset_fd);

        Ok(())
    }
}
/// The body of `meka confine`: enact the ruleset inside a Bubblewrap sandbox, then become the
/// command. Returns only on failure, with what went wrong; on success the process is replaced.
///
/// Bubblewrap has no Landlock support of its own, and a domain that handles any filesystem right
/// refuses `mount(2)`, so the ruleset cannot be applied ahead of bwrap's mounts. The one place left
/// is a program bwrap execs, and that program is Meka itself, reached through a descriptor the
/// spawn lets the sandbox inherit.
///
/// The ABI is probed here rather than passed in: it is the same kernel the parent probed, and
/// carrying the answer through argv would only be a second place for the floor to be decided. No
/// private directories either, since bwrap's masks already hide them and the walk would only find
/// empty masks.
pub fn run_confined(
    writable: &[PathBuf],
    readable: Option<&[PathBuf]>,
    scratch: &[PathBuf],
    command: &[std::ffi::OsString],
) -> std::io::Error {
    let Some(abi_version) = layer_landlock_abi() else {
        return std::io::Error::other(format!(
            "Landlock ABI v{MIN_LAYER_LANDLOCK_ABI} (Linux 6.12+) is needed inside Bubblewrap"
        ));
    };
    let Some((program, arguments)) = command.split_first() else {
        return std::io::Error::other("no command to run");
    };
    let grants = landlock_grants(abi_version, writable, readable, scratch, &[]);
    // The host's network: Bubblewrap unshared the namespace already when the session's setting is
    // `none`, so the layer has nothing to add.
    // SAFETY: called from the top of `main`, before tracing or the runtime has started a thread,
    // so the process is single-threaded; the no-allocation half of the contract exists for the
    // `pre_exec` caller and is not what this call site relies on.
    if let Err(errno) =
        unsafe { apply_landlock(abi_version, &grants, crate::config::Network::Host) }
    {
        return std::io::Error::from_raw_os_error(errno);
    }
    // Everything above stdio was inherited, the descriptor this image was exec'd from included,
    // and none of it is the command's: a descriptor reaches past every rule, since Landlock judges
    // opens rather than what a process already holds.
    //
    // SAFETY: `close_range(2)` takes plain integers and touches nothing else.
    if unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) } == -1 {
        return std::io::Error::last_os_error();
    }
    std::os::unix::process::CommandExt::exec(std::process::Command::new(program).args(arguments))
}
/// The network rights the ruleset handles on anything but `host`, granted to no port, which is
/// what refuses them all: every TCP bind and connect from ABI v4, the first with network rights,
/// and every UDP bind and send from ABI v10 (kernel 7.2), the first with a UDP right, so UDP stays
/// open on a kernel between the two, as the docs say. Nothing on `host`. Judged against `host`
/// rather than `none` so a setting the ruleset cannot express, `remote`, fails closed here
/// whatever the caller passed.
pub(super) fn handled_network_for_abi(abi_version: i32, network: crate::config::Network) -> u64 {
    if network == crate::config::Network::Host {
        return 0;
    }
    let mut access = 0;
    if abi_version >= 4 {
        access |= LANDLOCK_ACCESS_NET_BIND_TCP | LANDLOCK_ACCESS_NET_CONNECT_TCP;
    }
    if abi_version >= 10 {
        access |= LANDLOCK_ACCESS_NET_BIND_UDP | LANDLOCK_ACCESS_NET_CONNECT_SEND_UDP;
    }
    access
}

pub(super) fn handled_access_for_abi(abi_version: i32) -> u64 {
    let mut access = LANDLOCK_ACCESS_FS_EXECUTE
        | LANDLOCK_ACCESS_FS_WRITE_FILE
        | LANDLOCK_ACCESS_FS_READ_FILE
        | LANDLOCK_ACCESS_FS_READ_DIR
        | LANDLOCK_ACCESS_FS_REMOVE_DIR
        | LANDLOCK_ACCESS_FS_REMOVE_FILE
        | LANDLOCK_ACCESS_FS_MAKE_CHAR
        | LANDLOCK_ACCESS_FS_MAKE_DIR
        | LANDLOCK_ACCESS_FS_MAKE_REG
        | LANDLOCK_ACCESS_FS_MAKE_SOCK
        | LANDLOCK_ACCESS_FS_MAKE_FIFO
        | LANDLOCK_ACCESS_FS_MAKE_BLOCK
        | LANDLOCK_ACCESS_FS_MAKE_SYM;
    if abi_version >= 2 {
        access |= LANDLOCK_ACCESS_FS_REFER;
    }
    if abi_version >= 3 {
        access |= LANDLOCK_ACCESS_FS_TRUNCATE;
    }
    // ABI v4 added only network flags.
    if abi_version >= 5 {
        access |= LANDLOCK_ACCESS_FS_IOCTL_DEV;
    }
    if abi_version >= 9 {
        access |= LANDLOCK_ACCESS_FS_RESOLVE_UNIX;
    }
    access
}
/// IPC scoping flags for the ruleset. ABI v6 (kernel 6.12) added scoping; restricting it blocks the
/// sandboxed child from reaching abstract Unix sockets (D-Bus and similar) and from signaling
/// processes outside its own Landlock domain. Setting an unknown `scoped` bit makes
/// `landlock_create_ruleset` fail with `EINVAL`, so this stays zero below v6.
pub(super) fn scoped_for_abi(abi_version: i32) -> u64 {
    if abi_version >= 6 {
        LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET | LANDLOCK_SCOPE_SIGNAL
    } else {
        0
    }
}
pub(super) const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
pub(super) const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
pub(super) const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
pub(super) const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
pub(super) const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
pub(super) const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
pub(super) const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
pub(super) const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
pub(super) const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
pub(super) const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
pub(super) const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
pub(super) const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
pub(super) const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
pub(super) const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
pub(super) const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
pub(super) const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
pub(super) const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;
pub(super) const LANDLOCK_ACCESS_FS_IOCTL_DEV: u64 = 1 << 15;
/// ABI v9 (kernel 7.1). Mediates `connect(2)` and addressed `sendmsg(2)` on *pathname* Unix
/// sockets, the class Landlock left entirely unmediated before it: the D-Bus system and session
/// buses, and `/run/systemd/private`. Without this bit in `handled_access_fs` a confined process
/// can hand work to a privileged daemon and have it done on its behalf, which is a complete bypass
/// of the filesystem boundary rather than a gap in it. `scoped` covers only *abstract* sockets, so
/// it does not reach these.
pub(super) const LANDLOCK_ACCESS_FS_RESOLVE_UNIX: u64 = 1 << 16;
pub(super) const LANDLOCK_ACCESS_NET_BIND_TCP: u64 = 1 << 0;
pub(super) const LANDLOCK_ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;
pub(super) const LANDLOCK_ACCESS_NET_BIND_UDP: u64 = 1 << 2;
pub(super) const LANDLOCK_ACCESS_NET_CONNECT_SEND_UDP: u64 = 1 << 3;
pub(super) const LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
pub(super) const LANDLOCK_SCOPE_SIGNAL: u64 = 1 << 1;
#[repr(C)]
pub(super) struct LandlockRulesetAttr {
    pub(super) handled_access_fs: u64,
    pub(super) handled_access_net: u64,
    pub(super) scoped: u64,
}
#[repr(C)]
pub(super) struct LandlockPathBeneathAttr {
    pub(super) allowed_access: u64,
    pub(super) parent_fd: i32,
}

#[cfg(test)]
mod tests;
