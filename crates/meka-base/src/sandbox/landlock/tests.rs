use std::{collections::HashMap, os::unix::process::CommandExt, path::PathBuf};

/// The host's usable ABI, or a loud skip: CI runs this matrix on macOS and Windows too, and
/// on a Linux runner whose kernel is too old.
fn usable_abi() -> Option<i32> {
    let abi = super::landlock_abi_or_errno()
        .ok()
        .filter(|abi| *abi >= super::MIN_LANDLOCK_ABI);
    if abi.is_none() {
        eprintln!("skipping: no usable Landlock on this host");
    }
    abi
}

/// Run `script` under the ruleset and hand back its exit code, which carries the result: a
/// script ending in `; true` would make a ruleset denying every write and one allowing every
/// write produce the same success.
fn confined_exit(abi: i32, grants: Vec<super::LandlockGrant>, script: &str) -> Option<i32> {
    confined_exit_under(abi, grants, script, crate::config::Network::Host)
}

/// [`confined_exit`] under a network setting, for the tests that judge the network rights.
fn confined_exit_under(
    abi: i32,
    grants: Vec<super::LandlockGrant>,
    script: &str,
    network: crate::config::Network,
) -> Option<i32> {
    let mut command = std::process::Command::new("/bin/sh");
    command.arg("-c").arg(script);
    unsafe {
        command.pre_exec(move || {
            super::apply_landlock(abi, &grants, network).map_err(std::io::Error::from_raw_os_error)
        });
    }
    command.status().expect("spawn").code()
}

fn by_path(grants: &[super::LandlockGrant]) -> HashMap<PathBuf, u64> {
    grants
        .iter()
        .map(|grant| {
            let path: &std::ffi::OsStr =
                std::os::unix::ffi::OsStrExt::from_bytes(grant.path.as_bytes());
            (PathBuf::from(path), grant.allowed)
        })
        .collect()
}

/// With reads confined, nothing is granted on `/`: each readable path gets read and
/// execution whole, or listing and execution with reads per sibling where Meka's directories
/// lie beneath it, and the writable roots keep every right.
#[test]
fn a_confined_read_set_grants_nothing_on_the_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let home = base.join("home");
    let private = home.join(".config/meka");
    let system = base.join("usr");
    let work = home.join("work");
    for directory in [&private, &system, &work] {
        std::fs::create_dir_all(directory).expect("mkdir");
    }
    let read = super::LANDLOCK_ACCESS_FS_EXECUTE
        | super::LANDLOCK_ACCESS_FS_READ_FILE
        | super::LANDLOCK_ACCESS_FS_READ_DIR;
    let grants = by_path(&super::landlock_grants(
        9,
        std::slice::from_ref(&work),
        Some(&[system.clone(), home.clone()]),
        &[],
        std::slice::from_ref(&private),
    ));
    assert!(
        !grants.contains_key(std::path::Path::new("/")),
        "{grants:?}"
    );
    assert_eq!(grants.get(&system), Some(&read));
    assert_eq!(
        grants.get(&home),
        Some(&(super::LANDLOCK_ACCESS_FS_EXECUTE | super::LANDLOCK_ACCESS_FS_READ_DIR)),
        "a readable path above Meka's directory lists but reads per sibling"
    );
    assert_eq!(
        grants.get(&home.join(".config")),
        None,
        "the directory on the way to the private one gets no rule of its own"
    );
    assert!(!grants.contains_key(&private), "{grants:?}");
    assert_eq!(
        grants.get(&work),
        Some(&super::handled_access_for_abi(9)),
        "the writable root keeps every right"
    );

    // A readable entry that is a symlink, as `/lib64` is on a merged-`/usr` system, gets no
    // rule: one on the link inode would be refused by the kernel and take the spawn down.
    let link = base.join("lib64");
    std::os::unix::fs::symlink(&system, &link).expect("link");
    let file = base.join("release");
    std::fs::write(&file, "x").expect("write");
    let grants = by_path(&super::landlock_grants(
        9,
        &[],
        Some(&[link.clone(), file.clone(), base.join("gone")]),
        &[],
        &[],
    ));
    assert!(!grants.contains_key(&link), "{grants:?}");
    assert!(!grants.contains_key(&base.join("gone")), "{grants:?}");
    assert_eq!(
        grants.get(&file),
        Some(&(super::LANDLOCK_ACCESS_FS_EXECUTE | super::LANDLOCK_ACCESS_FS_READ_FILE)),
        "a file takes the rights a file may carry"
    );
}

/// End-to-end through the kernel: a confined `sh` reads its root and the system paths it was
/// granted, and is refused everything else.
#[test]
fn a_confined_read_set_is_honored_by_the_kernel() {
    let Some(abi) = usable_abi() else {
        return;
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    let outside = base.join("outside");
    std::fs::create_dir(&work).expect("work");
    std::fs::create_dir(&outside).expect("outside");
    std::fs::write(work.join("inside.txt"), "inside\n").expect("write");
    std::fs::write(outside.join("secret.txt"), "secret\n").expect("write");
    let boundary = crate::workspace::ReadBoundary::new(
        true,
        &[],
        &[],
        &crate::paths::Directories::new(None, None),
    );
    let readable: Vec<PathBuf> = std::iter::once(work.clone())
        .chain(boundary.base.iter().cloned())
        .collect();
    let grants = super::landlock_grants(abi, &[], Some(&readable), &[], &[]);
    let script = format!(
        "cat {work}/inside.txt >/dev/null 2>&1 || exit 3\n\
             ls /usr/bin >/dev/null 2>&1 || exit 5\n\
             if cat {outside}/secret.txt >/dev/null 2>&1; then exit 4; fi\n\
             if ls {outside} >/dev/null 2>&1; then exit 6; fi\n\
             exit 0",
        work = work.display(),
        outside = outside.display(),
    );
    match confined_exit(abi, grants, &script) {
        Some(0) => {}
        Some(3) => panic!("the read inside the root was refused"),
        Some(4) => panic!("the read outside every root was permitted"),
        Some(5) => panic!("the system directories were not readable"),
        Some(6) => panic!("a listing outside the roots was permitted"),
        other => panic!("the confined shell did not run: exit {other:?}"),
    }
}

/// End-to-end proof that the kernel honors the workspace boundary, not just that Meka computed
/// it: a real `sh` under a real Landlock ruleset, checked by what lands on disk.
#[test]
fn a_confined_shell_writes_inside_the_root_and_is_refused_outside() {
    let Some(abi) = usable_abi() else {
        return;
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    let outside = base.join("outside");
    std::fs::create_dir(&work).expect("work");
    std::fs::create_dir(&outside).expect("outside");

    let grants = super::landlock_grants(abi, std::slice::from_ref(&work), None, &[], &[]);
    let script = format!(
        "echo in > {}/inside.txt 2>/dev/null || exit 3\n\
             if echo out > {}/escaped.txt 2>/dev/null; then exit 4; fi\n\
             exit 0",
        work.display(),
        outside.display()
    );
    match confined_exit(abi, grants, &script) {
        Some(0) => {}
        Some(3) => panic!("the write inside the workspace root was refused"),
        Some(4) => panic!("the write outside every root was permitted"),
        other => panic!("the confined shell did not run: exit {other:?}"),
    }

    assert!(
        work.join("inside.txt").exists(),
        "a write inside the workspace root must land"
    );
    assert!(
        !outside.join("escaped.txt").exists(),
        "a write outside every root must be refused by the kernel, not merely by Meka"
    );
}

/// With no writable root, the same ruleset refuses both. This is the read-only case, and it
/// proves the grant above came from the root rather than from Landlock not being applied.
#[test]
fn an_unwritable_confinement_refuses_even_the_workspace() {
    let Some(abi) = usable_abi() else {
        return;
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let script = format!("echo x > {}/nope.txt 2>/dev/null; true", base.display());
    confined_exit(
        abi,
        super::landlock_grants(abi, &[], None, &[], &[]),
        &script,
    );

    assert!(
        !base.join("nope.txt").exists(),
        "read-only means read-only: granting nothing must write nothing"
    );
}

/// A confined command cannot open another terminal's pty, which would take what is typed
/// there, at the `read` level or with a workspace, while the rest of `/dev` stays as it was.
/// The pty is a real one the test opens, so the kernel is what refuses it.
#[test]
fn a_confined_command_cannot_read_another_terminal() {
    let Some(abi) = usable_abi() else {
        return;
    };
    // SAFETY: `posix_openpt`, `grantpt`, `unlockpt` and `ptsname_r` on a descriptor this test
    // owns, closed at the end.
    let (master, slave) = unsafe {
        let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(master >= 0, "a pty opens");
        assert_eq!(libc::grantpt(master), 0);
        assert_eq!(libc::unlockpt(master), 0);
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(libc::ptsname_r(master, name.as_mut_ptr(), name.len()), 0);
        let slave = std::ffi::CStr::from_ptr(name.as_ptr())
            .to_string_lossy()
            .into_owned();
        (master, slave)
    };
    // In a subshell: a failed redirection on `exec` ends the shell that runs it.
    let open_it = format!("if (exec 3< {slave}) 2>/dev/null; then exit 4; fi; exit 0");
    assert_eq!(
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&open_it)
            .status()
            .expect("spawn")
            .code(),
        Some(4),
        "unconfined, the test's own pty opens"
    );

    let temp = tempfile::tempdir().expect("tempdir");
    let root = crate::workspace::canonical_for_test(temp.path());
    for (label, writable) in [("read level", vec![]), ("workspace", vec![root])] {
        let grants = super::landlock_grants(abi, &writable, None, &[], &[]);
        assert_eq!(
            confined_exit(abi, grants.clone(), &open_it),
            Some(0),
            "{slave} must not open under {label}"
        );
        assert_eq!(
            confined_exit(abi, grants, "head -c 1 /dev/urandom > /dev/null"),
            Some(0),
            "the rest of /dev still reads under {label}"
        );
    }
    // SAFETY: the descriptor `posix_openpt` returned above.
    unsafe { libc::close(master) };
}

/// `2>/dev/null` works under Landlock, as it does under Bubblewrap and Seatbelt: discarding
/// output is not a write to the machine.
#[test]
fn discarding_output_to_dev_null_is_permitted_in_every_confinement() {
    let Some(abi) = usable_abi() else {
        return;
    };

    // Both root lists: `&[]` is the `read` level, a real root is `workspace`. `/dev/null` is
    // granted by its own rule rather than by the roots, so it has to hold under both.
    let temp = tempfile::tempdir().expect("tempdir");
    let root = crate::workspace::canonical_for_test(temp.path());
    for (label, writable) in [("read level", vec![]), ("workspace", vec![root])] {
        let grants = super::landlock_grants(abi, &writable, None, &[], &[]);
        assert_eq!(
            confined_exit(abi, grants, "echo discarded > /dev/null"),
            Some(0),
            "a redirect to /dev/null must succeed under {label}, where nothing else outside \
                 the roots is writable"
        );
    }
}

/// A kernel that has Landlock but left it out of `lsm=` is told the boot parameter, not sent
/// after a newer kernel it already has; one without it is sent after the kernel.
#[test]
fn a_kernel_that_left_landlock_out_of_its_boot_list_is_told_the_remedy() {
    let disabled =
        super::backend_unavailable_reason(&super::landlock_probe_from_abi(Err(libc::EOPNOTSUPP)))
            .expect("unusable");
    assert!(
        disabled.contains("disabled at boot") && disabled.contains("`lsm=`"),
        "the boot list is the remedy: {disabled}"
    );
    let absent =
        super::backend_unavailable_reason(&super::landlock_probe_from_abi(Err(libc::ENOSYS)))
            .expect("unusable");
    assert!(
        absent.contains("5.13") && !absent.contains("lsm="),
        "a kernel without Landlock needs a newer kernel: {absent}"
    );
}

/// The planner never names a private directory or a directory on the way to it: a rule on any
/// of those would cover the store beneath. Siblings get the rights, a file only the file-class
/// subset the kernel accepts on one, and a symlink entry nothing at all.
#[test]
fn grants_step_around_a_private_directory_and_its_ancestors() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let private = base.join("a/b/meka");
    std::fs::create_dir_all(&private).expect("private");
    std::fs::create_dir(base.join("a/b/other")).expect("other");
    std::fs::write(base.join("a/file"), "x").expect("file");
    std::os::unix::fs::symlink("b", base.join("a/link")).expect("link");
    std::fs::create_dir(base.join("open")).expect("open");
    let handled = super::handled_access_for_abi(9);
    let read = super::LANDLOCK_ACCESS_FS_EXECUTE | super::LANDLOCK_ACCESS_FS_READ_DIR;

    let grants = by_path(&super::landlock_grants(
        9,
        std::slice::from_ref(&base.join("a")),
        None,
        &[],
        std::slice::from_ref(&private),
    ));
    for excluded in [
        base.clone(),
        base.join("a"),
        base.join("a/b"),
        private.clone(),
        base.join("a/link"),
    ] {
        assert!(
            !grants.contains_key(&excluded),
            "'{}' must carry no rule of its own",
            excluded.display()
        );
    }
    assert_eq!(
        grants[&PathBuf::from("/")],
        read,
        "reading files is not global"
    );
    assert_eq!(
        grants[&base.join("open")],
        super::LANDLOCK_ACCESS_FS_READ_FILE
    );
    assert_eq!(grants[&base.join("a/b/other")], handled);
    assert_eq!(grants[&base.join("a/file")], handled & super::ACCESS_FILE);

    // Nothing private to hide, and the host's input still is: `/` lists and runs, and every
    // entry off the way to `/dev/pts`, `/dev/input`, the raw keyboards and the virtual
    // consoles reads files.
    let plain = by_path(&super::landlock_grants(
        9,
        std::slice::from_ref(&base.join("a")),
        None,
        &[],
        &[],
    ));
    assert_eq!(plain[&PathBuf::from("/")], read);
    for on_the_way in [
        "/dev",
        "/dev/pts",
        "/dev/input",
        "/dev/tty0",
        "/dev/tty1",
        "/dev/hidraw0",
        "/dev/vcs",
        "/dev/vcsa1",
    ] {
        assert!(
            !plain.contains_key(&PathBuf::from(on_the_way)),
            "{on_the_way}: {plain:?}"
        );
    }
    if std::path::Path::new("/dev/tty").exists() {
        assert!(
            plain.contains_key(&PathBuf::from("/dev/tty")),
            "the controlling terminal is not another's: {plain:?}"
        );
    }
    assert_eq!(
        plain[&PathBuf::from("/etc")],
        super::LANDLOCK_ACCESS_FS_READ_FILE
    );
    assert_eq!(plain[&base.join("a")], handled);

    // Scratch space: everything but socket resolution.
    let scratch = by_path(&super::landlock_grants(
        9,
        &[],
        None,
        std::slice::from_ref(&base.join("open")),
        &[],
    ));
    assert_eq!(
        scratch[&base.join("open")],
        handled & !super::LANDLOCK_ACCESS_FS_RESOLVE_UNIX
    );
}

/// A writable root at a directory of the host's input gets no rule: a root's rule carries the
/// read right, which the read grants withhold there. Asked of the directories that exist.
#[test]
fn a_writable_root_at_the_host_s_input_gets_no_rule() {
    for root in ["/dev/pts", "/dev/input"].map(PathBuf::from) {
        if !root.is_dir() {
            continue;
        }
        let grants = by_path(&super::landlock_grants(
            9,
            std::slice::from_ref(&root),
            None,
            &[],
            &[],
        ));
        assert!(
            !grants.contains_key(&root),
            "'{}' carries a rule: {:?}",
            root.display(),
            grants.get(&root)
        );
    }
}

/// A confined shell cannot read a file inside a private directory, can read its sibling, and
/// can still list the private directory: the bytes are the secret, the names are not.
#[test]
fn a_private_directory_is_unreadable_and_its_siblings_are_not() {
    let Some(abi) = usable_abi() else {
        return;
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let private = base.join("private");
    let open = base.join("open");
    std::fs::create_dir(&private).expect("private");
    std::fs::create_dir(&open).expect("open");
    std::fs::write(private.join("secret.txt"), "s").expect("secret");
    std::fs::write(open.join("file.txt"), "f").expect("file");

    let grants = super::landlock_grants(abi, &[], None, &[], std::slice::from_ref(&private));
    let script = format!(
        "cat {open}/file.txt >/dev/null 2>&1 || exit 3\n\
             ls {private} >/dev/null 2>&1 || exit 5\n\
             if cat {private}/secret.txt >/dev/null 2>&1; then exit 4; fi\n\
             exit 0",
        open = open.display(),
        private = private.display()
    );
    match confined_exit(abi, grants, &script) {
        Some(0) => {}
        Some(3) => panic!("a file beside the private directory was refused"),
        Some(4) => panic!("a file inside the private directory was readable"),
        Some(5) => panic!("listing the private directory was refused"),
        other => panic!("the confined shell did not run: exit {other:?}"),
    }
}

/// Where [`a_private_directory_is_unreadable_through_another_mount_of_it`] tells its child the
/// directory it mounted twice.
const MOUNTED_TWICE: &str = "LANDLOCK_TESTS_MOUNTED_TWICE";

/// A second mount of a private directory is as unreadable as the directory. A rule lands on the
/// directory a path names, so one on the other mount, granted as a sibling on the way to the
/// private directory, would open the directory by both of its paths: the other mount is stepped
/// around as the directory is. Asked where both mounts stand
/// ([`crate::workspace::asked_where_mounted_twice_for_test`]).
#[test]
fn a_private_directory_is_unreadable_through_another_mount_of_it() {
    if usable_abi().is_none() {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    for name in ["private", "other", "open"] {
        std::fs::create_dir(base.join(name)).expect("a directory");
    }
    std::fs::write(base.join("private").join("secret.txt"), "s").expect("secret");
    std::fs::write(base.join("open").join("file.txt"), "f").expect("file");
    crate::workspace::asked_where_mounted_twice_for_test(
        &base.join("private"),
        &base.join("other"),
        "sandbox::landlock::tests::the_rules_asked_inside_the_mount_namespace",
        MOUNTED_TWICE,
        &base,
    );
}

/// The child of [`a_private_directory_is_unreadable_through_another_mount_of_it`]: ignored so a
/// plain run never selects it, and doing nothing when it is selected by hand.
#[test]
#[ignore = "re-entered by its parent test inside a mount namespace; does nothing on its own"]
fn the_rules_asked_inside_the_mount_namespace() {
    let Some(base) = std::env::var_os(MOUNTED_TWICE) else {
        return;
    };
    let base = PathBuf::from(base);
    let abi = usable_abi().expect("the parent found a usable Landlock");
    let private = base.join("private");
    let listed = crate::workspace::private_directories(&crate::paths::Directories::new(
        Some(private.clone()),
        Some(private.clone()),
    ));
    let grants = super::landlock_grants(abi, &[], None, &[], &listed);
    let script = format!(
        "cat {open}/file.txt >/dev/null 2>&1 || exit 3\n\
         if cat {private}/secret.txt >/dev/null 2>&1; then exit 5; fi\n\
         if cat {other}/secret.txt >/dev/null 2>&1; then exit 4; fi\n\
         exit 0",
        open = base.join("open").display(),
        private = private.display(),
        other = base.join("other").display(),
    );
    match confined_exit(abi, grants, &script) {
        Some(0) => {}
        Some(3) => panic!("a file beside the private directory was refused"),
        Some(5) => panic!("a file inside the private directory was readable at its own path"),
        Some(4) => {
            panic!("a file inside the private directory was readable through its other mount")
        }
        other => panic!("the confined shell did not run: exit {other:?}"),
    }
}

/// A workspace root above a private directory: writes land beside it and are refused inside.
/// This is the case a root at `$HOME` produces, and a rule on the root itself would hand the
/// store back. The cost is pinned too: creating a file directly in the root is refused, because
/// the only rule that could grant it is the withheld one, while an existing file there stays
/// writable and a sibling directory takes new files.
#[test]
fn a_root_above_a_private_directory_writes_beside_it_and_not_inside_it() {
    let Some(abi) = usable_abi() else {
        return;
    };

    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let private = base.join("private");
    let other = base.join("other");
    std::fs::create_dir(&private).expect("private");
    std::fs::create_dir(&other).expect("other");
    std::fs::write(base.join("existing.txt"), "old\n").expect("existing");

    let grants = super::landlock_grants(
        abi,
        std::slice::from_ref(&base),
        None,
        &[],
        std::slice::from_ref(&private),
    );
    let script = format!(
        "echo x > {base}/existing.txt 2>/dev/null || exit 3\n\
             echo x > {other}/in.txt 2>/dev/null || exit 5\n\
             if echo x > {private}/inside.txt 2>/dev/null; then exit 4; fi\n\
             if echo x > {base}/fresh.txt 2>/dev/null; then exit 6; fi\n\
             exit 0",
        base = base.display(),
        other = other.display(),
        private = private.display()
    );
    match confined_exit(abi, grants, &script) {
        Some(0) => {}
        Some(3) => panic!("an existing file directly under the root was not writable"),
        Some(4) => panic!("a write inside the private directory was permitted"),
        Some(5) => panic!("a write in a sibling directory under the root was refused"),
        Some(6) => panic!(
            "a file was created directly in the root, which only a rule covering the private \
                 directory could grant"
        ),
        other => panic!("the confined shell did not run: exit {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(base.join("existing.txt")).expect("read back"),
        "x\n"
    );
    assert!(other.join("in.txt").exists());
    assert!(!private.join("inside.txt").exists());
    assert!(!base.join("fresh.txt").exists());
}

/// The ruleset handles every TCP bind and connect on `none` from ABI v4 and every UDP bind
/// and send from ABI v10, which granted to no port refuses them all; nothing on `host`, and
/// nothing on an ABI without network rights.
#[test]
fn the_ruleset_handles_tcp_from_abi_4_and_udp_from_abi_10_on_none() {
    let tcp = super::LANDLOCK_ACCESS_NET_BIND_TCP | super::LANDLOCK_ACCESS_NET_CONNECT_TCP;
    let udp = super::LANDLOCK_ACCESS_NET_BIND_UDP | super::LANDLOCK_ACCESS_NET_CONNECT_SEND_UDP;
    assert_eq!(
        super::handled_network_for_abi(4, crate::config::Network::None),
        tcp
    );
    assert_eq!(
        super::handled_network_for_abi(9, crate::config::Network::None),
        tcp,
        "UDP has no right below ABI v10"
    );
    assert_eq!(
        super::handled_network_for_abi(10, crate::config::Network::None),
        tcp | udp
    );
    assert_eq!(
        super::handled_network_for_abi(3, crate::config::Network::None),
        0
    );
    assert_eq!(
        super::handled_network_for_abi(10, crate::config::Network::Host),
        0
    );
    assert_eq!(
        super::handled_network_for_abi(10, crate::config::Network::Remote),
        tcp | udp,
        "`remote` is refused whole rather than let through as `host`"
    );
}

/// A command under the ruleset cannot connect to a TCP port on `none` and can on `host`,
/// judged by the kernel against a listener this test holds.
#[test]
fn a_confined_command_cannot_connect_on_none() {
    let Some(abi) = usable_abi() else {
        return;
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().expect("address").port();
    let script = format!(
        "python3 -c \"import socket; socket.create_connection(('127.0.0.1', {port}), 2)\" \
             >/dev/null 2>&1 && exit 5; exit 6"
    );
    // The system paths readable and executable, as a read-only command has them, so the
    // shell and the interpreter can start; only the network differs between the two runs.
    let grants = super::landlock_grants(abi, &[], None, &[], &[]);
    let exit_under = |network| confined_exit_under(abi, grants.clone(), &script, network);
    assert_eq!(
        exit_under(crate::config::Network::Host),
        Some(5),
        "the listener must be reachable on `host`, or the test proves nothing"
    );
    assert_eq!(
        exit_under(crate::config::Network::None),
        Some(6),
        "the connect must be refused on `none`"
    );
}

/// A command under the ruleset cannot send a UDP datagram on `none` from ABI v10, the first
/// with a UDP right, and can on `host`; below v10 the datagram goes through on `none` too,
/// which is what the docs say of such a kernel.
#[test]
fn a_confined_command_cannot_send_a_datagram_on_none_from_abi_10() {
    let Some(abi) = usable_abi() else {
        return;
    };
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    let port = socket.local_addr().expect("address").port();
    let script = format!(
        "python3 -c \"import socket; socket.socket(socket.AF_INET, socket.SOCK_DGRAM)\
             .sendto(b'x', ('127.0.0.1', {port}))\" >/dev/null 2>&1 && exit 5; exit 6"
    );
    let grants = super::landlock_grants(abi, &[], None, &[], &[]);
    let exit_under = |network| confined_exit_under(abi, grants.clone(), &script, network);
    assert_eq!(
        exit_under(crate::config::Network::Host),
        Some(5),
        "the datagram must go through on `host`, or the test proves nothing"
    );
    let refused = abi >= 10;
    assert_eq!(
        exit_under(crate::config::Network::None),
        Some(if refused { 6 } else { 5 }),
        "ABI v{abi}: a datagram on `none` is refused from v10 and goes through below it"
    );
}
