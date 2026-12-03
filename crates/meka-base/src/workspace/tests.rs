use super::*;

/// The Windows system directories come from the environment, each once and only where set:
/// a system that keeps Program Files off `C:` is read where it is, and an unset or empty
/// variable names nothing rather than an empty path.
#[test]
fn the_windows_system_directories_follow_the_environment() {
    let lookup = |name: &str| -> Option<std::ffi::OsString> {
        match name {
            "SystemRoot" => Some("D:\\Windows".into()),
            "ProgramFiles" | "ProgramFiles(x86)" => Some("C:\\Program Files".into()),
            "ProgramData" => Some("".into()),
            _ => None,
        }
    };
    let paths: Vec<String> = windows_system_directories_from(lookup)
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    assert_eq!(paths, ["D:\\Windows", "C:\\Program Files"]);
    assert!(windows_system_directories_from(|_| None).is_empty());
}

/// A holder that panics poisons the lock; the next reader still gets the value, because the
/// alternative is every later tool call failing for a bug that already reported itself.
#[test]
fn a_poisoned_cwd_or_roots_handle_still_serves_its_value() {
    let cwd = SharedCwd::new(PathBuf::from("/before"));
    let roots = SharedRoots::new(vec![PathBuf::from("/root")]);
    let poisoned = std::panic::catch_unwind({
        let cwd = cwd.clone();
        let roots = roots.clone();
        move || {
            let _cwd_guard = cwd.0.write().expect("not poisoned yet");
            let _roots_guard = roots.0.write().expect("not poisoned yet");
            panic!("poison both locks");
        }
    });
    assert!(poisoned.is_err(), "the holder must have panicked");

    assert_eq!(cwd.get(), PathBuf::from("/before"));
    assert_eq!(roots.get(), vec![PathBuf::from("/root")]);
    cwd.set(PathBuf::from("/after"));
    assert_eq!(cwd.get(), PathBuf::from("/after"));
}

/// One acceptor for every door a working directory comes through from outside: an existing
/// directory, in the one spelling the row records, or a refusal that says which rule it broke.
#[test]
fn a_working_directory_is_accepted_only_as_an_existing_directory_spelled_canonically() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directory = temp.path().join("project");
    std::fs::create_dir(&directory).expect("mkdir");
    let file = temp.path().join("file");
    std::fs::write(&file, b"x").expect("write");

    assert_eq!(
        accept_cwd(&directory).expect("a directory is accepted"),
        canonical_for_test(&directory)
    );
    assert_eq!(
        accept_cwd(&directory.join("..").join("project").join("."))
            .expect("a directory reached through `..` is the same directory"),
        canonical_for_test(&directory),
        "the row must never record a spelling the fence would compare against another"
    );

    let refused = |path: &Path| accept_cwd(path).expect_err("refused").to_string();
    assert!(refused(Path::new("relative/path")).contains("is not an absolute path"));
    assert!(refused(&temp.path().join("missing")).contains("does not exist"));
    assert!(refused(&file).contains("is not a directory"));
    assert!(refused(&temp.path().join("with\0nul")).contains("contains a NUL byte"));
}

/// A directory name that is not valid Unicode, as each system spells one: a byte that is not
/// UTF-8 on Linux, half of a surrogate pair on Windows. APFS refuses to make one, so the test
/// that needs one does not run on macOS.
#[cfg(any(target_os = "linux", windows))]
fn not_unicode_name() -> std::ffi::OsString {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(b"work-\xff".to_vec())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0x77, 0x6f, 0x72, 0x6b, 0x2d, 0xD800])
    }
}

/// A directory whose path is not valid Unicode is refused, by its own name, beneath one so
/// named, or through a link whose own name is fine: the row and the prompt would name a
/// directory that is not there.
#[cfg(any(target_os = "linux", windows))]
#[test]
fn a_working_directory_whose_path_is_not_unicode_is_refused() {
    let temp = tempfile::tempdir().expect("tempdir");
    let directory = temp.path().join(not_unicode_name());
    let beneath = directory.join("project");
    std::fs::create_dir_all(&beneath).expect("mkdir");

    let refusal = accept_cwd(&directory).expect_err("refused").to_string();
    assert!(
        refusal.contains("resolves to a path that is not valid Unicode"),
        "{refusal}"
    );
    assert!(
        accept_cwd(&beneath).is_err(),
        "its path holds the same name"
    );
    #[cfg(unix)]
    {
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&directory, &link).expect("symlink");
        assert!(accept_cwd(&link).is_err(), "what is recorded is the target");
    }
}

/// A directory named through a symlink is recorded as the directory itself, and a listing
/// filter spelled either way finds the rows; one for a directory that is gone is matched as
/// given, so the sessions it recorded stay findable.
#[cfg(unix)]
#[test]
fn a_working_directory_named_through_a_symlink_is_recorded_as_its_target() {
    let temp = tempfile::tempdir().expect("tempdir");
    let target = temp.path().join("real");
    std::fs::create_dir(&target).expect("mkdir");
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");

    assert_eq!(
        accept_cwd(&link).expect("a symlink to a directory is accepted"),
        canonical_for_test(&target)
    );
    assert_eq!(cwd_filter(&link), canonical_for_test(&target));
    let gone = temp.path().join("gone");
    assert_eq!(cwd_filter(&gone), gone);
}

/// A scope confining nothing, for the tests of the write side.
fn reads_for_test() -> ReadScope {
    ReadScope::unconfined(crate::permission::SharedPermission::new(
        crate::permission::Permission::Workspace,
        crate::permission::EnabledPermissions::ALL,
    ))
}

/// A parent at `level` with `roots` beside `cwd`, reading as `reads` says, for the acceptor
/// tests.
fn reach<'a>(
    level: crate::permission::Permission,
    cwd: &'a SharedCwd,
    roots: &'a SharedRoots,
    reads: &'a ReadScope,
) -> ParentReach<'a> {
    ParentReach {
        level,
        cwd,
        roots,
        reads,
    }
}

fn scope(
    working_directory: impl Into<PathBuf>,
    workspace: &[PathBuf],
    readable: &[PathBuf],
) -> WorkerScope {
    WorkerScope {
        working_directory: working_directory.into(),
        additional_workspace_directories: workspace.to_vec(),
        additional_readable_directories: readable.to_vec(),
    }
}

/// The level rules come before any path is touched: a list beside `unrestricted` confines
/// nothing, anything beside `none` places nothing, and a working directory alone beside
/// `unrestricted` is where the worker starts.
#[test]
fn a_scope_is_judged_by_the_workers_level_before_any_path_is_resolved() {
    use crate::permission::Permission;
    let temp = tempfile::tempdir().expect("tempdir");
    let work = canonical_for_test(temp.path()).join("work");
    std::fs::create_dir_all(&work).expect("dirs");
    let cwd = SharedCwd::new(work.clone());
    let roots = SharedRoots::default();
    let reads = reads_for_test();
    let parent = reach(Permission::Unrestricted, &cwd, &roots, &reads);
    let missing = work.join("missing");

    let refusal = accept_worker_scope(
        &parent,
        Permission::Unrestricted,
        &scope(&work, std::slice::from_ref(&missing), &[]),
    )
    .expect_err("a list beside unrestricted")
    .to_string();
    assert!(
        refusal.contains("name a lower level") && !refusal.contains("does not exist"),
        "refused by level, not by the missing entry: {refusal}"
    );
    let refusal = accept_worker_scope(&parent, Permission::None, &scope(&missing, &[], &[]))
        .expect_err("anything beside none")
        .to_string();
    assert!(refusal.contains("name a higher level"), "{refusal}");
    assert_eq!(
        accept_worker_scope(&parent, Permission::Unrestricted, &scope(&work, &[], &[]))
            .expect("a working directory alone places an unrestricted worker"),
        scope(&work, &[], &[])
    );
}

/// The working directory and the workspace list are judged by what the worker does there:
/// within the parent's writes when it writes, within its reads when it only reads. Outside
/// the reach is one refusal whether or not the directory exists, named as spelled; inside it,
/// a missing directory and a file are told what they are.
#[test]
fn a_scope_lies_within_the_parents_reach_by_what_the_worker_does_there() {
    use crate::permission::{EnabledPermissions, Permission, SharedPermission};
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    let work = base.join("work");
    let docs = base.join("shared").join("docs");
    let sibling = base.join("work2");
    for directory in [&work.join("sub"), &work.join("reference"), &docs, &sibling] {
        std::fs::create_dir_all(directory).expect("dirs");
    }
    let file = work.join("notes.md");
    std::fs::write(&file, b"x").expect("write");
    let cwd = SharedCwd::new(work.clone());
    let roots = SharedRoots::new(vec![base.join("shared")]);
    let reads = reads_for_test();
    let parent = reach(Permission::Workspace, &cwd, &roots, &reads);

    assert_eq!(
        accept_worker_scope(
            &parent,
            Permission::Workspace,
            &scope(work.join("sub"), std::slice::from_ref(&docs), &[])
        )
        .expect("under the cwd and under a named root are both inside"),
        scope(work.join("sub"), std::slice::from_ref(&docs), &[])
    );
    let refused = |level, requested: &WorkerScope| {
        accept_worker_scope(&parent, level, requested)
            .expect_err("refused")
            .to_string()
    };
    let outside = refused(
        Permission::Workspace,
        &scope(&work, std::slice::from_ref(&sibling), &[]),
    );
    assert!(
        outside.contains("`additional_workspace_directories`")
            && outside.contains("outside this session's workspace"),
        "a sibling that shares a prefix is outside: {outside}"
    );
    assert_eq!(
        refused(
            Permission::Workspace,
            &scope(&work, &[sibling.join("missing")], &[])
        ),
        outside.replace(
            &sibling.display().to_string(),
            &sibling.join("missing").display().to_string()
        ),
        "a missing directory outside the reach is refused in the same words as one that is \
             there, so the refusal does not say which it is"
    );
    assert!(
        refused(Permission::Workspace, &scope(&sibling, &[], &[])).contains("`working_directory`"),
        "the working directory is judged the same way"
    );
    let missing = refused(
        Permission::Workspace,
        &scope(work.join("missing"), &[], &[]),
    );
    assert!(
        missing.contains("does not exist"),
        "inside the reach, the parent is told: {missing}"
    );
    assert!(refused(Permission::Workspace, &scope(&file, &[], &[])).contains("is not a directory"));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&sibling, work.join("link")).expect("symlink");
        let through_link = refused(
            Permission::Workspace,
            &scope(&work, &[PathBuf::from("link/missing")], &[]),
        );
        assert!(
            through_link.contains("outside this session's workspace")
                && through_link.contains(&work.join("link/missing").display().to_string())
                && !through_link.contains(&sibling.display().to_string()),
            "judged where the link leads, ahead of whether it exists, and named as spelled: \
                 {through_link}"
        );
        let masked = refused(
            Permission::Workspace,
            &scope(&work, &[], &[PathBuf::from("/tmp")]),
        );
        assert!(masked.contains("system directory"), "{masked}");
    }

    // At `read` the worker writes nothing, so the same sibling is judged against the parent's
    // reads, which reach everywhere here.
    assert_eq!(
        accept_worker_scope(
            &parent,
            Permission::Read,
            &scope(&sibling, std::slice::from_ref(&docs), &[])
        )
        .expect("a reader may hold what the parent reads")
        .working_directory,
        sibling
    );
    // Under a parent whose reads are confined, every directory must lie within them, the
    // readable list included.
    let confined = ReadScope::confined(
        SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        vec![],
        vec![],
    );
    let parent = reach(Permission::Read, &cwd, &roots, &confined);
    for requested in [
        scope(&sibling, &[], &[]),
        scope(&work, &[], std::slice::from_ref(&sibling)),
    ] {
        let refusal = accept_worker_scope(&parent, Permission::Read, &requested)
            .expect_err("outside what the parent reads")
            .to_string();
        assert!(
            refusal.contains("outside what this session reads"),
            "{refusal}"
        );
    }
    assert_eq!(
        accept_worker_scope(
            &parent,
            Permission::Read,
            &scope(work.join("sub"), &[], &[PathBuf::from("reference")])
        )
        .expect("inside the parent's reads, relative to its directory")
        .additional_readable_directories,
        vec![work.join("reference")]
    );
}

/// What adds nothing is merged, never refused: a repeat, a workspace entry inside the working
/// directory or another entry, a readable entry inside the workspace, a directory in both
/// lists. An entry that contains what is already held is kept, since it widens the worker.
#[test]
fn a_scope_merges_what_adds_nothing() {
    use crate::permission::Permission;
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    let work = base.join("work");
    let out = work.join("out");
    let shared = base.join("shared");
    let docs = shared.join("docs");
    let reference = base.join("reference");
    for directory in [&out, &docs, &reference] {
        std::fs::create_dir_all(directory).expect("dirs");
    }
    let cwd = SharedCwd::new(work.clone());
    let roots = SharedRoots::new(vec![shared.clone(), reference.clone()]);
    let reads = reads_for_test();
    let parent = reach(Permission::Workspace, &cwd, &roots, &reads);

    let accepted = accept_worker_scope(
        &parent,
        Permission::Workspace,
        &scope(
            &work,
            &[out.clone(), docs.clone(), docs.clone(), shared.clone()],
            &[
                docs.clone(),
                out.clone(),
                reference.clone(),
                reference.clone(),
            ],
        ),
    )
    .expect("merged");
    assert_eq!(
        accepted,
        scope(
            &work,
            std::slice::from_ref(&shared),
            std::slice::from_ref(&reference)
        ),
        "`out` is inside the working directory, `docs` is inside `shared`, which replaces \
             it, and the readable list keeps only what the workspace does not already read"
    );
    assert_eq!(
        accept_worker_scope(
            &parent,
            Permission::Workspace,
            &scope(&out, &[], std::slice::from_ref(&work))
        )
        .expect("a readable directory containing the working directory widens the worker"),
        scope(&out, &[], std::slice::from_ref(&work))
    );
    assert_eq!(
        accept_worker_scope(&parent, Permission::Workspace, &scope(&work, &[], &[]))
            .expect("empty lists are the working directory alone"),
        scope(&work, &[], &[])
    );
}

/// The one rule for the three fields, as the call and the spec both state them: a working
/// directory states a scope, nothing states none, and a list beside no working directory is
/// refused rather than read as bare.
#[test]
fn the_three_fields_state_a_scope_or_nothing_and_never_a_list_alone() {
    let directory = PathBuf::from("/work");
    assert_eq!(
        WorkerScope::from_fields(Some(directory.clone()), vec![], vec![]),
        Ok(Some(WorkerScope {
            working_directory: directory.clone(),
            ..Default::default()
        }))
    );
    assert_eq!(WorkerScope::from_fields(None, vec![], vec![]), Ok(None));
    for (workspace, readable) in [
        (vec![directory.clone()], vec![]),
        (vec![], vec![directory.clone()]),
    ] {
        assert_eq!(
            WorkerScope::from_fields(None, workspace, readable),
            Err(ListWithoutWorkingDirectory)
        );
    }
}

/// One refusal names every entry that fails, so a parent fixes the call once rather than
/// learning of one bad entry per spawn.
#[test]
fn a_refusal_names_every_entry_that_fails() {
    use crate::permission::Permission;
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    let work = base.join("work");
    let sibling = base.join("sibling");
    for directory in [&work, &sibling] {
        std::fs::create_dir_all(directory).expect("dirs");
    }
    let cwd = SharedCwd::new(work.clone());
    let roots = SharedRoots::default();
    let reads = reads_for_test();
    let parent = reach(Permission::Workspace, &cwd, &roots, &reads);
    let missing = work.join("missing");
    let gone = work.join("gone");
    let refusal = accept_worker_scope(
        &parent,
        Permission::Workspace,
        &scope(
            &work,
            &[sibling.clone(), missing.clone()],
            std::slice::from_ref(&gone),
        ),
    )
    .expect_err("three entries fail")
    .to_string();
    for entry in [&sibling, &missing, &gone] {
        assert!(
            refusal.contains(&entry.display().to_string()),
            "{} must be named: {refusal}",
            entry.display()
        );
    }
    assert_eq!(refusal.lines().count(), 3, "one line per entry: {refusal}");
}

/// A parent at `unrestricted` reaches everywhere and may place a worker anywhere that is a
/// directory; its worker at `unrestricted` may start in a directory the sandbox would mask,
/// since nothing is masked there.
#[test]
fn an_unrestricted_parent_may_place_a_worker_anywhere() {
    use crate::permission::Permission;
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    let work = base.join("work");
    let elsewhere = base.join("elsewhere");
    for directory in [&work, &elsewhere] {
        std::fs::create_dir_all(directory).expect("dirs");
    }
    let cwd = SharedCwd::new(work);
    let roots = SharedRoots::default();
    let reads = reads_for_test();
    let parent = reach(Permission::Unrestricted, &cwd, &roots, &reads);
    assert_eq!(
        accept_worker_scope(&parent, Permission::Workspace, &scope(&elsewhere, &[], &[]))
            .expect("outside the parent's own directory")
            .working_directory,
        elsewhere
    );
    #[cfg(unix)]
    {
        assert!(
            accept_worker_scope(&parent, Permission::Workspace, &scope("/tmp", &[], &[])).is_err(),
            "a worker that is confined cannot hold a masked directory"
        );
        assert!(
            accept_worker_scope(&parent, Permission::Unrestricted, &scope("/tmp", &[], &[]))
                .is_ok(),
            "one that is not confined may start there"
        );
    }
}

/// A private directory refuses a root at or under it and nothing above it: the masks are
/// applied after every bind, so a root that merely contains the store cannot reach it.
#[cfg(unix)]
#[test]
fn a_private_directory_refuses_roots_at_or_under_it_but_not_above() {
    let private = vec![PathBuf::from("/home/someone/.config/meka")];
    assert!(is_masked_root(
        Path::new("/home/someone/.config/meka"),
        &private
    ));
    assert!(is_masked_root(
        Path::new("/home/someone/.config/meka/skills"),
        &private
    ));
    assert!(!is_masked_root(Path::new("/home/someone"), &private));
    assert!(!is_masked_root(
        Path::new("/home/someone/.config"),
        &private
    ));
    assert!(!is_masked_root(
        Path::new("/home/someone/project"),
        &private
    ));
}

/// A private directory is one that exists, is a directory, and is not already a system mask.
/// The last case is what an override pointed at `/tmp` itself would produce: taking `/tmp` as
/// private would mask every working directory under it. The one kept is listed first, and every
/// path listed is that directory: on macOS each directory has a second path, through the data
/// volume, which is listed with it.
#[test]
fn a_private_directory_is_an_existing_directory_that_is_not_a_system_mask() {
    let temp = tempfile::tempdir().expect("tempdir");
    let kept = canonical_for_test(temp.path());
    let file = temp.path().join("file");
    std::fs::write(&file, b"x").expect("write");
    let mut candidates = vec![temp.path().to_path_buf(), temp.path().join("missing"), file];
    // `cfg!` rather than `#[cfg]`, so the binding is mutated on every platform and Windows
    // does not see an unused `mut`.
    if cfg!(unix) {
        candidates.push(PathBuf::from("/tmp"));
    }

    let private = private_directories_among(candidates);
    assert_eq!(private.first(), Some(&kept), "{private:?}");
    let the_kept_one = DirectoryId::of(&kept);
    assert!(the_kept_one.is_some(), "{kept:?}");
    assert!(
        private
            .iter()
            .all(|path| DirectoryId::of(path) == the_kept_one),
        "a candidate that is missing, a file or a system mask is listed: {private:?}"
    );
}

/// A released lock is pruned on the next acquisition and a held one is not, so the map is
/// bounded by the files being written concurrently rather than by every file ever touched.
#[tokio::test]
async fn a_released_write_lock_is_pruned_and_a_held_one_is_kept() {
    let locks = WriteLocks::default();
    let stop = tokio_util::sync::CancellationToken::new();
    let held = locks
        .lock_path(Path::new("/held"), &stop)
        .await
        .expect("held");
    let released = locks
        .lock_path(Path::new("/released"), &stop)
        .await
        .expect("released");
    drop(released);
    let _next = locks
        .lock_path(Path::new("/next"), &stop)
        .await
        .expect("next");

    let mut keys: Vec<PathBuf> = crate::sync::lock(&locks.by_path).keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, [PathBuf::from("/held"), PathBuf::from("/next")]);
    drop(held);
}

/// The read door is the write fence's twin: below `unrestricted` nothing under Meka's own
/// directories is readable, whatever roots the session holds. Without it a session at `read`,
/// the level whose contract is "cannot change the machine", could read the credential store.
#[test]
fn a_private_directory_is_not_readable_below_unrestricted() {
    use crate::permission::Permission;
    let private = vec![PathBuf::from("/home/someone/.local/share/meka")];
    let store = Path::new("/home/someone/.local/share/meka/meka.db");
    for permission in [Permission::Read, Permission::Workspace, Permission::None] {
        let refusal = private_read_refusal_with(permission, store, &private, &[])
            .unwrap_or_else(|| panic!("{permission:?} must refuse the store"));
        assert!(refusal.contains("Meka's own directory"), "{refusal}");
    }
    assert!(
        private_read_refusal_with(Permission::Unrestricted, store, &private, &[]).is_none(),
        "unrestricted reads it, as it writes it"
    );
    assert!(
        private_read_refusal_with(
            Permission::Read,
            Path::new("/home/someone/.local/share/other"),
            &private,
            &[]
        )
        .is_none()
    );
}

/// The skills store stays readable inside the private config directory: a skill's bundled
/// files are what its body tells the model to read, a dot-file of the skill's own included.
/// The config file beside the store does not, and neither does a dot-entry at the store's top
/// level, which discovery skips: `.git` there is the user's history, not a skill.
#[test]
fn the_skills_store_is_readable_inside_the_private_config_directory() {
    use crate::permission::Permission;
    let config = PathBuf::from("/home/someone/.config/meka");
    let private = vec![config.clone()];
    let readable = vec![config.join("skills")];
    assert!(
        private_read_refusal_with(
            Permission::Read,
            &config.join("skills/deploy/scripts/helper.sh"),
            &private,
            &readable
        )
        .is_none(),
        "a bundled file is the model's to read"
    );
    assert!(
        private_read_refusal_with(
            Permission::Read,
            &config.join("config.toml"),
            &private,
            &readable
        )
        .is_some(),
        "the file beside the store stays private"
    );
    assert!(
        private_read_refusal_with(
            Permission::Read,
            &config.join("skills/deploy/.env.example"),
            &private,
            &readable
        )
        .is_none(),
        "a skill's own dot-file is bundled with it"
    );
    let refusal = private_read_refusal_with(
        Permission::Read,
        &config.join("skills/.git/config"),
        &private,
        &readable,
    )
    .expect("a dot-entry at the store's top level is hidden with the directory");
    assert!(refusal.contains("Meka's own directory"), "{refusal}");
}

/// A process's own `/proc` directory is refused below `unrestricted` by the same rule that
/// refuses Meka's directories, whether named by pid, `self` or `thread-self`.
#[test]
fn a_process_s_proc_entries_are_not_readable_below_unrestricted() {
    use crate::permission::Permission;
    let private = vec![PathBuf::from("/home/someone/.local/share/meka")];
    for entry in [
        "/proc/1234/environ",
        "/proc/1234/mem",
        "/proc/self/environ",
        "/proc/thread-self/cmdline",
        "/proc/42/fd/3",
    ] {
        let refusal = private_read_refusal_with(Permission::Read, Path::new(entry), &private, &[])
            .unwrap_or_else(|| panic!("{entry} must be refused"));
        assert!(refusal.contains("`/proc` entry"), "{refusal}");
        assert!(
            private_read_refusal_with(Permission::Unrestricted, Path::new(entry), &private, &[])
                .is_none(),
            "unrestricted reads {entry}"
        );
    }
    assert!(!is_process_proc_entry(
        Path::new("/procfs/1234/environ"),
        &ProcMounts::of_this_process()
    ));
}

/// The mount table tells every mount of procfs, wherever it is and whatever of procfs it shows,
/// and nothing that is not procfs, a mount point's escaped space included.
#[cfg(target_os = "linux")]
#[test]
fn the_mount_table_tells_every_mount_of_procfs() {
    let table = b"22 1 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
23 1 0:22 / /sys rw,nosuid shared:2 - sysfs sysfs rw
40 22 0:35 / /proc/sys/fs/binfmt_misc rw,relatime shared:24 - binfmt_misc binfmt_misc rw
51 30 0:47 / /var/lib/mock/build\\040root/proc rw,relatime - proc proc rw
52 30 0:21 /1234 /srv/one rw,relatime master:12 - proc proc rw
53 30 0:48 / /tmp/notproc rw - tmpfs proc rw
";
    assert_eq!(procfs_mounts_in(table), vec![
        ProcMount {
            point: PathBuf::from("/proc"),
            root: PathBuf::from("/"),
        },
        ProcMount {
            point: PathBuf::from("/var/lib/mock/build root/proc"),
            root: PathBuf::from("/"),
        },
        ProcMount {
            point: PathBuf::from("/srv/one"),
            root: PathBuf::from("/1234"),
        },
    ]);
}

/// A path names a process's procfs entry by the mount of procfs it lies on, whatever that mount
/// is spelled and whatever of procfs it shows: a second mount's `environ`, and one process's
/// directory bound elsewhere, are refused as `/proc`'s are, and what lies beside them is not.
#[cfg(unix)]
#[test]
fn a_process_s_entries_are_known_on_every_mount_of_procfs() {
    let procfs = ProcMounts(vec![
        ProcMount {
            point: PathBuf::from("/proc"),
            root: PathBuf::from("/"),
        },
        ProcMount {
            point: PathBuf::from("/build/proc"),
            root: PathBuf::from("/"),
        },
        ProcMount {
            point: PathBuf::from("/srv/one"),
            root: PathBuf::from("/1234"),
        },
    ]);
    for entry in [
        "/proc/1234/environ",
        "/build/proc/1234/environ",
        "/build/proc/thread-self/cmdline",
        "/srv/one/environ",
        "/srv/one/task/1235/mem",
    ] {
        assert!(
            is_process_proc_entry(Path::new(entry), &procfs),
            "{entry} is a process's entry"
        );
    }
    for other in [
        "/proc/meminfo",
        "/build/proc/cpuinfo",
        "/build/procfs/1234/environ",
        "/build/1234/environ",
        "/srv/two/environ",
    ] {
        assert!(
            !is_process_proc_entry(Path::new(other), &procfs),
            "{other} is no process's entry"
        );
    }
    let own = std::process::id();
    assert!(!is_process_proc_entry(
        Path::new(&format!("/build/proc/{own}/net/tcp")),
        &procfs
    ));
    assert!(is_process_proc_entry(
        Path::new("/build/proc/1/mounts"),
        &procfs
    ));
}

#[cfg(target_os = "linux")]
const SECOND_PROCFS: &str = "WORKSPACE_TESTS_SECOND_PROCFS";

/// Through a second mount of procfs, made where the fence is asked, a process's `environ` is
/// refused at `read` and this process's `mounts` stays readable, as at `/proc`. The mount is made
/// in a user and pid namespace of the test's own, where it needs no privilege, and what asks is a
/// child, since a process with threads cannot enter a namespace. Skipped, saying so, where the
/// system gives no such namespace.
#[cfg(target_os = "linux")]
#[test]
fn a_process_s_entries_are_refused_through_a_second_mount_of_procfs() {
    let in_a_namespace = || {
        let mut unshare = std::process::Command::new("unshare");
        unshare.args(["--user", "--map-root-user", "--mount", "--pid", "--fork"]);
        unshare
    };
    match in_a_namespace().arg("true").output() {
        Ok(output) if output.status.success() => {}
        refused => {
            eprintln!("skipping: no user and pid namespace of its own on this system: {refused:?}");
            return;
        }
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    std::fs::create_dir(base.join("proc")).expect("a mount point");
    let ran = in_a_namespace()
        .args([
            "sh",
            "-c",
            r#"mount -t proc proc "$1" && exec "$2" --exact "$3" --ignored --nocapture"#,
            "sh",
        ])
        .arg(base.join("proc"))
        .arg(std::env::current_exe().expect("the test binary"))
        .arg("workspace::tests::the_fence_asked_where_procfs_is_mounted_twice")
        .env(SECOND_PROCFS, &base)
        .output()
        .expect("the child runs");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    assert!(ran.status.success() && said.contains("1 passed"), "{said}");
}

/// The child of [`a_process_s_entries_are_refused_through_a_second_mount_of_procfs`]: ignored so a
/// plain run never selects it, and doing nothing when it is selected by hand.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "re-entered by its parent test inside a pid namespace; does nothing on its own"]
fn the_fence_asked_where_procfs_is_mounted_twice() {
    use crate::permission::Permission;
    let Some(base) = std::env::var_os(SECOND_PROCFS) else {
        return;
    };
    let second = PathBuf::from(base).join("proc");
    let fence = ReadFence::at(Permission::Read, &Directories::new(None, None));
    let environ = second.join("self").join("environ");
    assert!(
        std::fs::read(resolve_existing_prefix(&environ)).is_ok(),
        "the premise: the second mount shows this process's environment"
    );
    assert!(
        fence.refusal(&environ).is_some(),
        "{} is readable at `read`",
        environ.display()
    );
    assert!(
        fence.refusal(&second.join("1").join("cmdline")).is_some(),
        "another spelling of a process's entry there is readable at `read`"
    );
    assert_eq!(
        fence.refusal(&second.join("self").join("mounts")),
        None,
        "this process's own `mounts` there is refused"
    );
}

/// The system-wide `/proc` files stay readable below `unrestricted` as a read tool judges them,
/// resolved: `/proc/mounts` and `/proc/net` are links into the reading process's own directory,
/// and what they lead to carries no secret.
#[cfg(target_os = "linux")]
#[test]
fn the_system_wide_proc_files_stay_readable_as_a_read_tool_asks() {
    use crate::permission::Permission;
    let config = tempfile::tempdir().expect("a config directory");
    let fence = ReadFence::at(
        Permission::Read,
        &Directories::new(Some(config.path().to_path_buf()), None),
    );
    let refused: Vec<String> = ["/proc/meminfo", "/proc/mounts", "/proc/net/tcp"]
        .into_iter()
        .filter_map(|path| fence.refusal(Path::new(path)))
        .collect();
    assert!(refused.is_empty(), "{}", refused.join("\n"));
    for other in [
        "/proc/self/environ",
        "/proc/self/mountinfo",
        "/proc/1/mounts",
    ] {
        assert!(
            fence.refusal(Path::new(other)).is_some(),
            "{other} stays refused"
        );
    }
}

/// Below `unrestricted` a reader takes no device's contents and no socket's: each is refused in a
/// word for what it is, worded with the spelling the caller used. A regular file and a pipe are
/// admitted, and a directory and a path that is not there are let through to the read's own
/// error. `unrestricted` reads whatever opens.
#[cfg(unix)]
#[test]
fn a_device_s_and_a_socket_s_contents_are_refused_below_unrestricted() {
    use std::os::unix::ffi::OsStrExt;

    use crate::permission::Permission;
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    let file = base.join("file");
    std::fs::write(&file, "words").expect("a regular file");
    let socket = base.join("socket");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("a socket");
    let pipe = base.join("pipe");
    let name = std::ffi::CString::new(pipe.as_os_str().as_bytes()).expect("a path");
    // SAFETY: a NUL-terminated path in a directory this test owns.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "a pipe");
    let device = Path::new("/dev/null");
    let installation = Directories::new(None, None);
    let fence = ReadFence::at(Permission::Read, &installation);

    for (refused, what) in [(socket.as_path(), "a socket"), (device, "a device")] {
        let refusal = fence
            .refusal_of_contents(Path::new("as-spelled"), refused)
            .unwrap_or_else(|| panic!("the contents of {what} are refused"));
        assert!(
            refusal.contains(&format!("'as-spelled' is {what}"))
                && refusal.contains("`unrestricted`"),
            "{refusal}"
        );
    }
    assert_eq!(
        fence.refusal_of_contents(&pipe, &pipe),
        None,
        "a pipe is read, as a confined command reads one"
    );
    for admitted in [&file, &base, &base.join("missing")] {
        assert_eq!(
            fence.refusal_of_contents(admitted, admitted),
            None,
            "{} is the read's own to answer",
            admitted.display()
        );
    }
    let unrestricted = ReadFence::at(Permission::Unrestricted, &installation);
    for read in [socket.as_path(), device] {
        assert_eq!(
            unrestricted.refusal_of_contents(read, read),
            None,
            "`unrestricted` reads {}",
            read.display()
        );
    }
}

/// The names macOS gives this process's own descriptors are `/dev/fd`, every entry in it, and
/// the three links to its first entries, and nothing beside them: not a floppy's `/dev/fd0`, not
/// another device, not a directory of the same name elsewhere.
#[test]
fn this_process_s_own_descriptors_are_named_by_dev_fd_and_the_links_into_it() {
    for own in [
        "/dev/fd",
        "/dev/fd/0",
        "/dev/fd/12",
        "/dev/stdin",
        "/dev/stdout",
        "/dev/stderr",
    ] {
        assert!(is_own_descriptor_entry(Path::new(own)), "{own}");
    }
    for other in [
        "/dev",
        "/dev/fd0",
        "/dev/fdescfs/0",
        "/dev/null",
        "/dev/stdinput",
        "/dev/shm/fd/0",
        "/proc/self/fd/0",
        "/tmp/dev/fd/0",
        "dev/fd/0",
    ] {
        assert!(!is_own_descriptor_entry(Path::new(other)), "{other}");
    }
}

/// On macOS the read fence refuses this process's own descriptors by those names below
/// `unrestricted`, the links as the entries they lead to, and reads them at `unrestricted`.
#[cfg(target_os = "macos")]
#[test]
fn the_read_fence_refuses_this_process_s_own_descriptors_on_macos() {
    use crate::permission::Permission;
    let installation = Directories::new(None, None);
    let fence = ReadFence::at(Permission::Read, &installation);
    for name in ["/dev/fd", "/dev/fd/0", "/dev/stdin", "/dev/stderr"] {
        let refusal = fence
            .refusal(Path::new(name))
            .unwrap_or_else(|| panic!("{name} is refused"));
        assert!(
            refusal.contains(&format!("'{name}' names one of Meka's own descriptors"))
                && refusal.contains("`unrestricted`"),
            "{refusal}"
        );
    }
    assert_eq!(
        ReadFence::at(Permission::Unrestricted, &installation).refusal(Path::new("/dev/fd/0")),
        None
    );
}

/// A process's own `/proc` entries are refused below `unrestricted` whether or not any of Meka's
/// directories resolves, and read at `unrestricted` by either of the fence's two judgments.
#[cfg(target_os = "linux")]
#[test]
fn a_process_s_proc_entries_follow_the_level_alone() {
    use crate::permission::Permission;
    let environ = Path::new("/proc/self/environ");
    let fence = ReadFence::at(Permission::Read, &Directories::new(None, None));
    assert!(
        fence.refusal(environ).is_some(),
        "`/proc/self/environ` is readable at `read` when no private directory resolves"
    );
    let resolved = canonical_for_test(environ);
    let fence = ReadFence::at(Permission::Unrestricted, &Directories::new(None, None));
    assert_eq!(fence.refusal(environ), None);
    assert_eq!(fence.refusal_shown(environ, &resolved), None);
}

/// Meka's own directories stay private where they lie under the runtime directory, as an
/// ephemeral install puts them: only a directory the sandbox masks, or one above it, is left to
/// the masks.
#[test]
#[cfg(unix)]
fn meka_s_directories_under_the_runtime_directory_stay_private() {
    use crate::permission::Permission;
    let temp = tempfile::tempdir().expect("tempdir");
    let runtime = canonical_for_test(temp.path()).join("runtime");
    let config = runtime.join("meka");
    std::fs::create_dir_all(&config).expect("dirs");
    let file = config.join("config.toml");
    std::fs::write(&file, "").expect("config");

    let _guard = crate::sync::lock(&RUNTIME_DIR_ENV_LOCK);
    let previous = std::env::var_os("XDG_RUNTIME_DIR");
    // SAFETY: `XDG_RUNTIME_DIR` is process-global; `RUNTIME_DIR_ENV_LOCK` serializes every test
    // that touches it and the guard is held across the whole set/read/restore cycle.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", &runtime) };

    let under = ReadFence::at(
        Permission::Read,
        &Directories::new(Some(config.clone()), None),
    )
    .refusal(&file);
    let at = private_directories(&Directories::new(Some(runtime.clone()), None));

    // Restored before asserting: a panic here must not leak the variable into every test that
    // runs after it.
    match previous {
        Some(value) => unsafe { std::env::set_var("XDG_RUNTIME_DIR", value) },
        None => unsafe { std::env::remove_var("XDG_RUNTIME_DIR") },
    }

    assert!(
        under.is_some(),
        "`config.toml` under the runtime directory is readable at `read`"
    );
    assert!(at.is_empty(), "the runtime directory itself is the masks'");
}

/// The in-process write door refuses Meka's own directories even when a workspace root
/// contains them, the same rule the sandbox masks enforce for the shell.
#[test]
fn the_write_fence_refuses_meka_s_own_directories_under_a_containing_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = canonical_for_test(temp.path());
    let store = root.join("meka-store");
    std::fs::create_dir(&store).expect("store");
    let cwd = SharedCwd::new(root.clone());
    let scope = WriteScope::new(
        crate::permission::SharedPermission::new(
            crate::permission::Permission::Workspace,
            crate::permission::EnabledPermissions::DEFAULT,
        ),
        SharedRoots::default(),
        WriteLocks::default(),
        &Directories::new(None, None),
    );
    let private = vec![store.clone()];
    let level = crate::permission::Permission::Workspace;
    assert!(
        scope
            .admit_with_private(
                level,
                &cwd,
                &root.join("notes.txt"),
                &root.join("notes.txt"),
                &private
            )
            .is_ok(),
        "a path beside the store is still inside the workspace"
    );
    let config = store.join("config.toml");
    let refusal = scope
        .admit_with_private(level, &cwd, &config, &config, &private)
        .expect_err("a path inside the store is refused although the root contains it");
    assert!(refusal.contains("Meka's own directory"), "{refusal}");
    assert!(
        scope
            .admit_with_private(level, &cwd, &config, &config, &[])
            .is_ok(),
        "the refusal is the private list's doing, not the root's"
    );
}

/// Under `base`, a directory `private` holding a `config.toml`, and a directory `beside` it.
fn a_private_directory_and_one_beside_it(base: &Path) {
    std::fs::create_dir(base.join("private")).expect("private");
    std::fs::create_dir(base.join("beside")).expect("beside");
    std::fs::write(base.join("private").join("config.toml"), "secret = true\n").expect("a file");
}

/// Every door that keeps Meka's own directories apart refuses `private` when it is reached through
/// `other`, another path to the same directory, which canonicalization keeps as it is: the read
/// fence, for a file in it, one not there yet and the directory itself; the write fence under a
/// root that contains it; and the judge of a workspace root. The directory `beside` the other path
/// stays in every door's reach, so what refuses is the directory and not the way there.
fn every_door_keeps_a_private_directory_apart_through(private: &Path, other: &Path) {
    use crate::permission::Permission;

    assert_ne!(private, other);
    assert_eq!(
        resolve_existing_prefix(other),
        other,
        "the premise: canonicalization keeps the other path apart"
    );
    let list = vec![private.to_path_buf()];
    let base = other.parent().expect("a directory holds it");
    let beside = base.join("beside");
    for path in [
        other.join("config.toml"),
        other.join("not-there-yet"),
        other.to_path_buf(),
    ] {
        let refusal = private_read_refusal_with(Permission::Read, &path, &list, &[])
            .unwrap_or_else(|| panic!("a read of {} is refused", path.display()));
        assert!(refusal.contains("Meka's own directory"), "{refusal}");
    }
    assert!(
        private_read_refusal_with(Permission::Read, &beside, &list, &[]).is_none(),
        "the directory beside it is read"
    );
    assert!(is_masked_root(other, &list), "no workspace root at it");
    assert!(!is_masked_root(&beside, &list), "one beside it is a root");
    let scope = WriteScope::new(
        crate::permission::SharedPermission::new(
            Permission::Workspace,
            crate::permission::EnabledPermissions::DEFAULT,
        ),
        SharedRoots::default(),
        WriteLocks::default(),
        &Directories::new(None, None),
    );
    let cwd = SharedCwd::new(base.to_path_buf());
    let config = other.join("config.toml");
    let refusal = scope
        .admit_with_private(Permission::Workspace, &cwd, &config, &config, &list)
        .expect_err("a write into it is refused although the root contains the path");
    assert!(refusal.contains("Meka's own directory"), "{refusal}");
    let notes = beside.join("notes.txt");
    assert!(
        scope
            .admit_with_private(Permission::Workspace, &cwd, &notes, &notes, &list)
            .is_ok(),
        "a write beside it lands"
    );
}

/// Where [`a_private_directory_is_kept_apart_through_another_mount_of_it`] tells its child the
/// directory it mounted twice.
#[cfg(target_os = "linux")]
const MOUNTED_TWICE: &str = "WORKSPACE_TESTS_MOUNTED_TWICE";

/// A second mount of a private directory is the directory: every door refuses it there as it does
/// at its usual path, asked where both mounts stand ([`asked_where_mounted_twice_for_test`]).
#[cfg(target_os = "linux")]
#[test]
fn a_private_directory_is_kept_apart_through_another_mount_of_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    a_private_directory_and_one_beside_it(&base);
    std::fs::create_dir(base.join("other")).expect("other");
    asked_where_mounted_twice_for_test(
        &base.join("private"),
        &base.join("other"),
        "workspace::tests::the_doors_asked_inside_the_mount_namespace",
        MOUNTED_TWICE,
        &base,
    );
}

/// The child of [`a_private_directory_is_kept_apart_through_another_mount_of_it`]: ignored so a
/// plain run never selects it, and doing nothing when it is selected by hand.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "re-entered by its parent test inside a mount namespace; does nothing on its own"]
fn the_doors_asked_inside_the_mount_namespace() {
    let Some(base) = std::env::var_os(MOUNTED_TWICE) else {
        return;
    };
    let base = PathBuf::from(base);
    every_door_keeps_a_private_directory_apart_through(&base.join("private"), &base.join("other"));
    assert_eq!(
        private_directories_among([base.join("private")]),
        vec![base.join("private"), base.join("other")],
        "the mount table tells the other path, for what names a path: a mask, a policy's rule"
    );
}

/// The mount table gives a directory's other paths: under another mount of its filesystem (a
/// Btrfs top level beside the subvolume, a bind mount of the directory itself), and the mount
/// point of a part of it, whose name is unescaped. A mount of another filesystem that shows the
/// same directory name, a mount of something else, and the mount its own path goes through give
/// none.
#[cfg(target_os = "linux")]
#[test]
fn the_mount_table_gives_a_directory_s_other_paths() {
    let table = "\
22 1 0:27 /@ / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw,subvol=/@
40 22 0:27 /@home /home rw,relatime shared:20 - btrfs /dev/nvme0n1p2 rw,subvol=/@home
55 22 0:27 / /mnt/top rw,relatime shared:30 - btrfs /dev/nvme0n1p2 rw,subvolid=5
60 22 0:27 /@home/u/.config/meka/skills /srv/shared\\040skills rw - btrfs /dev/nvme0n1p2 rw
61 22 8:1 /@home/u/.config/meka /mnt/lookalike rw - ext4 /dev/sda1 rw
62 22 0:27 /@home/u/.config/meka /mnt/bound rw - btrfs /dev/nvme0n1p2 rw
63 22 0:27 /@home/u/other /mnt/unrelated rw - btrfs /dev/nvme0n1p2 rw
";
    let directory = Path::new("/home/u/.config/meka");
    let other = |path: &str, same_as: &str| ThroughAnotherMount {
        path: PathBuf::from(path),
        same_as: PathBuf::from(same_as),
    };
    assert_eq!(
        paths_through_other_mounts(directory, table.as_bytes()),
        vec![
            other("/mnt/top/@home/u/.config/meka", "/home/u/.config/meka"),
            other("/srv/shared skills", "/home/u/.config/meka/skills"),
            other("/mnt/bound", "/home/u/.config/meka"),
        ]
    );
}

/// A directory's own path goes through the mount that lies on top: with another filesystem
/// mounted over `/home`, the first one's other mounts are not paths to what is under it now.
#[cfg(target_os = "linux")]
#[test]
fn a_directory_is_reached_through_the_mount_on_top() {
    let table = "\
40 22 0:27 /@home /home rw - btrfs /dev/nvme0n1p2 rw
55 22 0:27 / /mnt/top rw - btrfs /dev/nvme0n1p2 rw
70 40 0:99 / /home rw - tmpfs tmpfs rw
71 22 0:99 /u /mnt/again rw - tmpfs tmpfs rw
";
    assert_eq!(
        paths_through_other_mounts(Path::new("/home/u/.config/meka"), table.as_bytes()),
        vec![ThroughAnotherMount {
            path: PathBuf::from("/mnt/again/.config/meka"),
            same_as: PathBuf::from("/home/u/.config/meka"),
        }]
    );
}

/// On macOS the data volume has a path of its own to each directory firmlinked into the system
/// volume's tree, `/System/Volumes/Data/private/var/...` beside `/private/var/...`, and
/// canonicalization keeps it as it is: every door refuses a private directory through it as it
/// does at its usual path.
#[cfg(target_os = "macos")]
#[test]
fn a_private_directory_is_kept_apart_through_the_data_volume_s_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    a_private_directory_and_one_beside_it(&base);
    let through_the_volume =
        Path::new("/System/Volumes/Data").join(base.strip_prefix("/").expect("absolute"));
    assert!(
        through_the_volume.join("private").is_dir(),
        "the premise: the data volume's own path reaches the temporary directory: {}",
        through_the_volume.display()
    );
    every_door_keeps_a_private_directory_apart_through(
        &base.join("private"),
        &through_the_volume.join("private"),
    );
}

/// On Windows a drive's administrative share is another path to everything on the drive,
/// `\\localhost\C$\Users\...` beside `C:\Users\...`, and canonicalization keeps it a share's path,
/// in the verbatim spelling `\\?\UNC\localhost\C$\Users\...`: every door refuses a private
/// directory through it as it does at its usual path. Skipped, saying so, where the share is not
/// reachable, as for a process that is not elevated.
#[cfg(windows)]
#[test]
fn a_private_directory_is_kept_apart_through_the_drive_s_share() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    a_private_directory_and_one_beside_it(&base);
    let mut components = base.components();
    let Some(std::path::Component::Prefix(prefix)) = components.next() else {
        panic!("a path on a drive: {}", base.display());
    };
    let std::path::Prefix::Disk(letter) = prefix.kind() else {
        eprintln!("skipping: the temporary directory is not on a lettered drive");
        return;
    };
    let through_the_share = PathBuf::from(format!(r"\\localhost\{}$\", char::from(letter)))
        .join(components.skip(1).collect::<PathBuf>());
    if !through_the_share.join("private").is_dir() {
        eprintln!(
            "skipping: the drive's share is not reachable here: {}",
            through_the_share.display()
        );
        return;
    }
    every_door_keeps_a_private_directory_apart_through(
        &base.join("private"),
        &canonical_for_test(through_the_share.join("private")),
    );
}

fn shared(path: &std::path::Path) -> SharedCwd {
    SharedCwd::new(path.to_path_buf())
}

/// The three sources compose into one canonical, containment-deduplicated set.
#[test]
fn writable_roots_combines_the_cwd_with_every_named_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    for name in ["work", "shared", "extra"] {
        std::fs::create_dir(base.join(name)).expect("create dir");
    }

    let roots = writable_roots(
        &shared(&base.join("work")),
        &SharedRoots::new(vec![base.join("shared"), base.join("extra")]),
        &Directories::new(None, None),
    );

    assert_eq!(roots, vec![
        base.join("work"),
        base.join("shared"),
        base.join("extra"),
    ]);
}

/// Containment is judged on the *resolved* path, so a link that leads out of the workspace is
/// not inside it once resolved.
///
/// Named for what it actually checks. `is_within_roots` is a component-wise prefix test and
/// deliberately does no symlink resolution of its own (`normalize_lexically` is documented as
/// not touching them), so the resolution this depends on happens in the caller
/// (`resolve_write_target`, via `resolve_existing_prefix`). The fixture stands in for that
/// caller by canonicalizing before it asks.
///
/// This layer does not resolve the link: feeding it the *spelled* path returns `true`, and the
/// reason that is safe is that no caller ever does.
#[test]
#[cfg(unix)]
fn a_resolved_path_leading_out_of_the_workspace_is_not_within_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    let outside = base.join("outside");
    std::fs::create_dir(&work).expect("work");
    std::fs::create_dir(&outside).expect("outside");
    std::os::unix::fs::symlink(&outside, work.join("escape")).expect("symlink");

    let roots = writable_roots(
        &shared(&work),
        &roots_for_test(),
        &Directories::new(None, None),
    );
    let spelled = work.join("escape").join("passwd");
    let escaped = crate::workspace::canonical_for_test(work.join("escape")).join("passwd");

    assert!(is_within_roots(&work.join("src"), &roots));
    // The spelled form *is* admitted, and stating that is the point: it is what makes
    // resolving-before-asking load-bearing rather than decorative. An implementation that
    // compared as written would take this path and land the bytes in `outside`.
    assert!(
        is_within_roots(&spelled, &roots),
        "this layer does not resolve links, so the spelled path passes -- which is exactly why \
             the caller must resolve first"
    );
    assert!(
        !is_within_roots(&escaped, &roots),
        "a link resolving outside the root must not be inside it"
    );
}

/// The boundary tracks the cwd rather than freezing at the value it was built with.
///
/// Documented behavior, not an accident of the implementation: `/cd` is meant to move the
/// workspace, and a boundary that stayed put would refuse writes to the directory the user is
/// plainly now working in. Named roots are unaffected by the move, which is what keeps a
/// client-supplied folder the client's rather than the cwd's.
#[test]
fn writable_roots_follow_the_cwd_when_it_moves() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    for name in ["before", "after", "named"] {
        std::fs::create_dir(base.join(name)).expect("create dir");
    }
    let cwd = shared(&base.join("before"));
    let named = SharedRoots::new(vec![base.join("named")]);

    assert_eq!(
        writable_roots(&cwd, &named, &Directories::new(None, None)),
        vec![base.join("before"), base.join("named"),]
    );

    cwd.set(base.join("after"));

    assert_eq!(
        writable_roots(&cwd, &named, &Directories::new(None, None)),
        vec![base.join("after"), base.join("named")],
        "the boundary must move with the cwd and leave named roots alone"
    );
}

/// A share's verbatim path is held as the share's own, every component kept, and a path that is
/// no drive's and no share's verbatim one is left as it is.
#[test]
#[cfg(windows)]
fn a_share_s_verbatim_path_is_held_as_the_share_s_own() {
    let held = |path: &str| strip_verbatim(PathBuf::from(path));
    assert_eq!(
        held(r"\\?\UNC\server\share\ws\a b\f.txt").to_str(),
        Some(r"\\server\share\ws\a b\f.txt")
    );
    assert_eq!(
        held(r"\\?\UNC\server\share\").to_str(),
        Some(r"\\server\share\")
    );
    assert_eq!(
        held(r"\\server\share\ws").to_str(),
        Some(r"\\server\share\ws")
    );
    assert_eq!(
        held(r"\\?\GLOBALROOT\Device\x").to_str(),
        Some(r"\\?\GLOBALROOT\Device\x")
    );
    // A path inside a root held that way is inside it, however the path was spelled.
    let root = held(r"\\?\UNC\server\share\ws");
    assert!(held(r"\\?\UNC\server\share\ws\f.txt").starts_with(&root));
    assert!(std::path::Path::new(r"\\server\share\ws\f.txt").starts_with(&root));
    assert!(!std::path::Path::new(r"\\server\other\ws\f.txt").starts_with(&root));
}

/// A canonical root and an as-spelled target inside it agree, despite Windows' verbatim prefix.
///
/// Invisible to every Linux test: `canonicalize` hands back `\\?\C:\ws`, the fence checks a
/// target spelled `C:\ws\f.txt` against it, and `starts_with` says no. Writes outside would
/// still be refused, so the boundary would look correct while refusing everything the level
/// exists to allow.
#[test]
#[cfg(windows)]
fn a_verbatim_root_admits_an_as_spelled_path_inside_it() {
    use std::path::{Component, Prefix};

    let temp = tempfile::tempdir().expect("tempdir");
    // Deliberately *not* `canonical_for_test`: this test is about the verbatim prefix, so it
    // needs the raw spelling the helper exists to remove.
    let canonical = std::fs::canonicalize(temp.path()).expect("canonicalize");
    assert!(
        matches!(
            canonical.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimDisk(_))
        ),
        "precondition: Windows canonicalize returns a verbatim path, got {}",
        canonical.display()
    );
    // The as-spelled form is derived from `canonical`, never from `temp.path()`. The two differ
    // by more than the prefix wherever `TEMP` resolves through an 8.3 short name, which is
    // exactly what the GitHub Windows runner does: `canonicalize` expands `RUNNER~1` to
    // `runneradmin`, so comparing against the raw handle would fail on a difference this test
    // is not about.
    let as_spelled = strip_verbatim(canonical.clone());

    // The rebuild must preserve every component, not merely drop the prefix.
    assert_eq!(
        strip_verbatim(canonical.join("a").join("b")),
        as_spelled.join("a").join("b")
    );

    // Held as every door holds a working directory, canonical with the prefix stripped: a root
    // held in another spelling of its directory is left out ([`pinned_root`]), and the raw handle
    // is one wherever `TEMP` goes through a short name.
    let roots = writable_roots(
        &shared(&as_spelled),
        &roots_for_test(),
        &Directories::new(None, None),
    );
    assert_eq!(
        writable_roots(
            &shared(&canonical),
            &roots_for_test(),
            &Directories::new(None, None)
        ),
        roots,
        "a root held in its verbatim spelling is the same root"
    );
    assert!(
        is_within_roots(&as_spelled.join("f.txt"), &roots),
        "an as-spelled path inside the root must be admitted: roots {roots:?}"
    );
    assert!(
        is_within_roots(&canonical.join("f.txt"), &roots),
        "a verbatim path inside the root must be admitted too: roots {roots:?}"
    );
    assert!(!is_within_roots(
        std::path::Path::new(r"C:\Windows\x"),
        &roots
    ));
}

/// A file is not a workspace root, and neither is a masked system directory.
///
/// Both refusals exist because a backend cannot express the boundary otherwise, and both are
/// reachable from `--additional-workspace-directory` or an ACP client. A file root makes
/// Landlock reject its own rule with `EINVAL` inside `pre_exec`, which kills every shell
/// command in the session rather than just a write to that root. A root at or above one of
/// Bubblewrap's tmpfs masks un-masks it, and those masks are what keep the D-Bus and
/// systemd sockets out of reach, so `--additional-workspace-directory /run/user/1000` would
/// turn a workspace grant into `systemd-run --user`.
#[test]
fn writable_roots_refuses_a_file_and_a_masked_system_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");
    let not_a_directory = base.join("notes.md");
    std::fs::write(&not_a_directory, b"x").expect("write");

    let roots = writable_roots(
        &shared(&work),
        &SharedRoots::new(vec![not_a_directory]),
        &Directories::new(None, None),
    );
    assert_eq!(roots, vec![work.clone()], "a file must not become a root");

    #[cfg(unix)]
    {
        let roots = writable_roots(
            &shared(&work),
            &SharedRoots::new(vec![
                PathBuf::from("/run"),
                PathBuf::from("/proc"),
                PathBuf::from("/"),
            ]),
            &Directories::new(None, None),
        );
        assert_eq!(
            roots,
            vec![work],
            "no masked system directory may become a root: {roots:?}"
        );
    }
}

/// A runtime directory named only by `$XDG_RUNTIME_DIR` is refused in both directions.
///
/// The ancestor direction is the half that matters. `$XDG_RUNTIME_DIR` sits under `$HOME` on
/// WSL and on minimal window managers, so an ordinary `cd ~` names an ancestor of the session
/// bus, and a boundary that only refused the directory itself would hand the bus back to a
/// confined shell.
#[test]
#[cfg(unix)]
fn a_runtime_directory_named_by_the_environment_is_refused_from_either_side() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let runtime = base.join("runtime");
    let socket = runtime.join("bus");
    std::fs::create_dir_all(&socket).expect("dirs");
    let sibling = base.join("project");
    std::fs::create_dir(&sibling).expect("sibling");

    let _guard = crate::sync::lock(&RUNTIME_DIR_ENV_LOCK);
    let previous = std::env::var_os("XDG_RUNTIME_DIR");
    // SAFETY: `XDG_RUNTIME_DIR` is process-global; `RUNTIME_DIR_ENV_LOCK` serializes every test
    // that touches it and the guard is held across the whole set/read/restore cycle.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", &runtime) };

    let at = is_system_root(&runtime, &Directories::new(None, None));
    let under = is_system_root(&socket, &Directories::new(None, None));
    let above = is_system_root(&base, &Directories::new(None, None));
    let beside = is_system_root(&sibling, &Directories::new(None, None));

    // Restored before asserting: a panic here must not leak the variable into every test that
    // runs after it.
    match previous {
        Some(value) => unsafe { std::env::set_var("XDG_RUNTIME_DIR", value) },
        None => unsafe { std::env::remove_var("XDG_RUNTIME_DIR") },
    }

    assert!(at, "the runtime directory itself must be refused");
    assert!(under, "a socket inside it must be refused");
    assert!(
        above,
        "an ancestor un-masks the whole tree, which is what `cd ~` does on WSL"
    );
    assert!(
        !beside,
        "a sibling holds no session socket and must stay usable as a workspace root"
    );
}

/// A root *above* a masked directory un-masks it just as surely as a root *at* it.
///
/// bwrap binds each root after its tmpfs masks and the later mount wins, so
/// `--additional-workspace-directory /var` would restore the host's world-writable `/var/tmp`
/// inside the sandbox. The gap is
/// reachable without any exotic setup: `$XDG_RUNTIME_DIR` sits under `$HOME` on WSL and on
/// minimal window managers, so an ordinary `cd ~` would hand the session bus back.
#[test]
#[cfg(unix)]
fn a_root_above_a_masked_directory_is_refused_too() {
    for ancestor in ["/var", "/run"] {
        assert!(
            is_system_root(
                std::path::Path::new(ancestor),
                &Directories::new(None, None)
            ),
            "{ancestor} is an ancestor of a masked directory and must be refused"
        );
    }
    // The control: an ordinary directory that merely shares a textual prefix with one.
    assert!(
        !is_system_root(std::path::Path::new("/vary"), &Directories::new(None, None)),
        "`starts_with` is component-wise, so /vary is not an ancestor of /var/tmp"
    );
}

/// A root **at** a masked directory is refused; a root **under** one is not.
///
/// Both halves are load-bearing and they pull in opposite directions, which is why they are
/// asserted together. Admitting `/tmp` itself is a sandbox escape: bubblewrap masks it with a
/// tmpfs and then binds each workspace root back afterwards, so `--bind-try /tmp /tmp` restores
/// the whole host `/tmp` and with it every X11, D-Bus and tmux socket living there. Refusing
/// everything *under* a masked directory is the opposite failure: `/run/media/<user>/<disk>` is
/// where udisks2 mounts removable drives, so a project on an external drive would resolve fine
/// and then be discarded, leaving a boundary that permits nothing anywhere.
#[test]
#[cfg(unix)]
fn a_root_at_a_masked_directory_is_refused_but_one_under_it_is_not() {
    for refused in ["/tmp", "/var/tmp", "/run", "/proc", "/dev", "/sys"] {
        assert!(
            is_system_root(Path::new(refused), &Directories::new(None, None)),
            "{refused} is masked, so binding it back would un-mask what the mask hides"
        );
    }
    for admitted in [
        "/run/media/someone/disk/project",
        "/tmp/work",
        "/var/tmp/build",
        "/dev/shm/scratch",
    ] {
        assert!(
            !is_system_root(Path::new(admitted), &Directories::new(None, None)),
            "{admitted} is under a masked directory, not at it, and binding it back restores \
                 only itself"
        );
    }
    // The session's socket tree stays refused as a whole, with or without the variable set,
    // because every path in it is the kind of socket the masks exist to hide. The uid is one
    // that cannot be this process's own: asserting on the developer's real `XDG_RUNTIME_DIR`
    // would pass through the environment branch below and leave this literal one unguarded.
    assert!(is_system_root(
        Path::new("/run/user/99999"),
        &Directories::new(None, None)
    ));
    assert!(is_system_root(
        Path::new("/run/user/99999/bus"),
        &Directories::new(None, None)
    ));

    // And the real pipeline agrees: a tempdir (which lives under `/tmp` on this host) is a
    // usable root, while `/tmp` itself is not.
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    assert_eq!(
        usable_roots([base.clone()], &Directories::new(None, None)),
        vec![base]
    );
    assert!(usable_roots([PathBuf::from("/tmp")], &Directories::new(None, None)).is_empty());
}

/// The closed fallback admits nothing, including under the working directory: `writable_roots`
/// unconditionally folds in the cwd, so a `deny_all` built at `Workspace` with an empty root
/// list would grant the entire working tree. Unreachable in production, which is exactly why
/// nothing would notice.
#[test]
fn deny_all_admits_nothing_not_even_the_cwd() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let cwd = shared(&base);
    let scope = WriteScope::deny_all(&Directories::new(None, None));

    assert_eq!(
        scope.confined_to_at(crate::permission::Permission::Workspace, &cwd),
        Some(Vec::new()),
        "the closed fallback must name no writable root at all"
    );
    assert!(
        scope.admit(&cwd, &base.join("f.txt")).is_err(),
        "a write in the working directory must be refused by the closed fallback"
    );
    assert!(scope.admit(&cwd, &base).is_err());
}

/// Which levels confine, spelled out for all four.
///
/// Spelled out because a `_ => None` arm would exempt `none` and `read` along with the level it
/// meant, and `[tools.tool_permissions]` can dispatch a write tool at either of those.
#[test]
fn only_unrestricted_disclaims_a_write_boundary() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let cwd = shared(&base);

    for level in [
        crate::permission::Permission::None,
        crate::permission::Permission::Read,
        crate::permission::Permission::Workspace,
        crate::permission::Permission::Unrestricted,
    ] {
        let scope = WriteScope::new(
            crate::permission::SharedPermission::new(
                level,
                crate::permission::EnabledPermissions::ALL,
            ),
            roots_for_test(),
            WriteLocks::default(),
            &Directories::new(None, None),
        );
        let outside = std::env::temp_dir().join("meka-outside-every-root.txt");
        match level {
            crate::permission::Permission::Unrestricted => {
                assert_eq!(
                    scope.confined_to_at(level, &cwd),
                    None,
                    "{level} disclaims a boundary: a write reaches anywhere"
                );
                scope
                    .admit(&cwd, &outside)
                    .expect("an unconfined level admits a path outside every root");
            }
            _ => {
                assert_eq!(
                    scope.confined_to_at(level, &cwd),
                    Some(vec![base.clone()]),
                    "{level} must be confined to the working directory"
                );
                scope
                    .admit(&cwd, &base.join("f.txt"))
                    .expect("a write inside the workspace is admitted");
                assert!(
                    scope.admit(&cwd, &outside).is_err(),
                    "{level} must refuse a write outside every root"
                );
            }
        }
    }
}

/// A `..` that climbs out of the workspace is refused even though the path is never created.
///
/// `admit` is reached with a path that does not exist yet on every `file_write` to a new file,
/// so `canonicalize` cannot answer and the only defense is resolving the components as text
/// first. Without that, `starts_with` is component-wise and answers yes for
/// `<root>/../../etc/passwd`, because the literal path really does begin with `<root>`, so
/// the escape is admitted by the check written to refuse it.
///
/// Both halves are asserted. The refusal alone would still pass against an implementation that
/// refused everything containing `..`, which would break `<root>/a/../b`: a legitimate write
/// that normalizes back inside.
#[test]
fn a_parent_traversal_out_of_the_workspace_is_refused_before_the_file_exists() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    std::fs::create_dir(&work).expect("work");
    let cwd = shared(&work);
    let scope = WriteScope::new(
        crate::permission::SharedPermission::new(
            crate::permission::Permission::Workspace,
            crate::permission::EnabledPermissions::ALL,
        ),
        roots_for_test(),
        WriteLocks::default(),
        &Directories::new(None, None),
    );

    let escape = work.join("..").join("..").join("etc").join("passwd");
    assert!(
        !escape.exists(),
        "the point of this test is a target `canonicalize` cannot resolve"
    );
    let refusal = scope
        .admit(&cwd, &escape)
        .expect_err("a `..` leaving the workspace must be refused");
    assert!(
        refusal.contains("outside the workspace"),
        "the refusal must name the boundary: {refusal}"
    );

    scope
        .admit(&cwd, &work.join("a").join("..").join("b.txt"))
        .expect("a `..` that normalizes back inside the workspace is an ordinary write");
}

/// A root that does not resolve permits nothing rather than permitting its name.
///
/// Empty is the honest answer when the cwd has been deleted under a running session, and every
/// caller has to treat it as "no write may land anywhere".
#[test]
fn an_unresolvable_root_is_dropped_rather_than_passed_through() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let missing = base.join("was-deleted");

    assert!(
        writable_roots(
            &shared(&missing),
            &roots_for_test(),
            &Directories::new(None, None)
        )
        .is_empty()
    );

    // Against a populated root set, which is what makes this an independent check: run
    // against the roots this same call has just proved empty, `is_within_roots` is `.any()`
    // over `&[]`, false for every input no matter what the function does.
    let real = base.join("real");
    std::fs::create_dir(&real).expect("real root");
    let roots = writable_roots(
        &shared(&real),
        &roots_for_test(),
        &Directories::new(None, None),
    );
    assert!(!roots.is_empty(), "the control root must resolve");
    assert!(
        is_within_roots(&real.join("f.txt"), &roots),
        "a path under a resolvable root is inside it"
    );
    assert!(
        !is_within_roots(&missing.join("f.txt"), &roots),
        "a path under an unresolvable root is inside nothing, even when other roots exist"
    );
}

/// A root keeps the place it was named at. One named before it exists joins once a directory is
/// made there, never through a link made there; a working directory inside another root, its
/// directory swapped for a link, is left out while the root around it holds.
#[test]
#[cfg(unix)]
fn a_root_a_link_now_leads_elsewhere_from_is_left_out() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    let (work, outside, later) = (base.join("work"), base.join("outside"), base.join("later"));
    std::fs::create_dir_all(work.join("sub")).expect("work");
    std::fs::create_dir(&outside).expect("outside");
    let directories = Directories::new(None, None);
    let named = SharedRoots::new(vec![later.clone()]);

    assert_eq!(writable_roots(&shared(&work), &named, &directories), vec![
        work.clone()
    ]);
    std::os::unix::fs::symlink(&outside, &later).expect("a link at the root");
    assert_eq!(
        writable_roots(&shared(&work), &named, &directories),
        vec![work.clone()],
        "a link at a root named before it existed moved the boundary"
    );
    std::fs::remove_file(&later).expect("the link");
    std::fs::create_dir(&later).expect("the directory");
    assert_eq!(writable_roots(&shared(&work), &named, &directories), [
        work.clone(),
        later
    ]);

    let sub = work.join("sub");
    std::fs::rename(&sub, work.join("sub.moved")).expect("moved");
    std::os::unix::fs::symlink(&outside, &sub).expect("a link at the working directory");
    assert_eq!(
        writable_roots(
            &shared(&sub),
            &SharedRoots::new(vec![work.clone()]),
            &directories
        ),
        [work],
        "a link at a working directory inside another root moved the boundary"
    );
}

/// A nested root is redundant: anything under it is already permitted by its ancestor.
#[test]
fn writable_roots_drops_roots_contained_by_another() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = crate::workspace::canonical_for_test(temp.path());
    std::fs::create_dir_all(base.join("work/nested")).expect("dirs");

    let roots = writable_roots(
        &shared(&base.join("work")),
        &SharedRoots::new(vec![base.join("work/nested")]),
        &Directories::new(None, None),
    );
    assert_eq!(roots, vec![base.join("work")]);
    assert!(is_within_roots(&base.join("work/nested/f.txt"), &roots));
}

/// `cwd` leads and duplicates are dropped: a client is free to repeat `cwd` inside
/// `additionalDirectories`, and a repeated root would double every search result and spend the
/// shared walk budget twice on the same tree.
#[test]
fn search_roots_puts_cwd_first_and_dedupes() {
    let cwd = SharedCwd::new(PathBuf::from("/work/main"));
    let roots = SharedRoots::new(vec![
        PathBuf::from("/work/shared"),
        PathBuf::from("/work/main"),
        PathBuf::from("/work/shared"),
        PathBuf::from("/work/docs"),
    ]);

    assert_eq!(search_roots(&cwd, &roots), vec![
        PathBuf::from("/work/main"),
        PathBuf::from("/work/shared"),
        PathBuf::from("/work/docs"),
    ]);
}

/// A root nested inside another is covered by it, so keeping both walks that tree twice and
/// reports every file in it twice.
#[test]
fn search_roots_drops_roots_nested_in_another() {
    let cwd = SharedCwd::new(PathBuf::from("/work/main"));
    let roots = SharedRoots::new(vec![
        PathBuf::from("/work/main/nested"),
        PathBuf::from("/work/other"),
    ]);

    assert_eq!(search_roots(&cwd, &roots), vec![
        PathBuf::from("/work/main"),
        PathBuf::from("/work/other"),
    ]);
}

/// And the inverse: a root that *contains* `cwd` wins, because its walk already reaches
/// everything under `cwd`. Dropping `cwd` from the search set is safe; it stays the base for
/// relative paths and the shell either way.
#[test]
fn search_roots_lets_an_ancestor_root_subsume_cwd() {
    let cwd = SharedCwd::new(PathBuf::from("/work/main"));
    let roots = SharedRoots::new(vec![PathBuf::from("/work")]);
    assert_eq!(search_roots(&cwd, &roots), vec![PathBuf::from("/work")]);
}

/// A shared prefix is not containment: `/work/main2` is not inside `/work/main`.
#[test]
fn search_roots_keeps_sibling_with_shared_prefix() {
    let cwd = SharedCwd::new(PathBuf::from("/work/main"));
    let roots = SharedRoots::new(vec![PathBuf::from("/work/main2")]);
    assert_eq!(search_roots(&cwd, &roots), vec![
        PathBuf::from("/work/main"),
        PathBuf::from("/work/main2"),
    ]);
}

/// The single-root case has to stay exactly one path: that is every screen and HTTP session,
/// and every ACP client that sends no extra roots.
#[test]
fn search_roots_without_extras_is_just_cwd() {
    let cwd = SharedCwd::new(PathBuf::from("/work/main"));
    let roots = SharedRoots::default();
    assert_eq!(search_roots(&cwd, &roots), vec![PathBuf::from(
        "/work/main"
    )]);
}

#[test]
fn resolve_against_cwd_passes_absolute_paths_through() {
    let cwd = SharedCwd::new(PathBuf::from("/home/agent"));
    let absolute = std::path::Path::new("/etc/hosts");
    let resolved = resolve_against_cwd(&cwd, absolute);
    assert_eq!(resolved, PathBuf::from("/etc/hosts"));
}

#[test]
fn resolve_against_cwd_joins_relative_paths_to_session_cwd() {
    let cwd = SharedCwd::new(PathBuf::from("/home/agent/project"));
    let resolved = resolve_against_cwd(&cwd, "src/main.rs");
    assert_eq!(resolved, PathBuf::from("/home/agent/project/src/main.rs"));
}

#[test]
fn resolve_against_cwd_follows_subsequent_writes() {
    // Confirms multiple sessions in one process would observe their own cwds: a write to the
    // shared lock is visible on the next resolve, without touching process cwd.
    let cwd = SharedCwd::new(PathBuf::from("/tmp/a"));
    let first = resolve_against_cwd(&cwd, "foo.txt");
    cwd.set(PathBuf::from("/tmp/b"));
    let second = resolve_against_cwd(&cwd, "foo.txt");
    assert_eq!(first, PathBuf::from("/tmp/a/foo.txt"));
    assert_eq!(second, PathBuf::from("/tmp/b/foo.txt"));
}

/// The read boundary: inside a root or a base path is admitted, outside is refused with the
/// roots named, `unrestricted` disclaims it, and a scope without one admits everything but
/// Meka's own directories.
#[test]
fn a_confined_read_stays_within_the_roots_and_the_base_paths() {
    use crate::permission::{EnabledPermissions, Permission, SharedPermission};
    let temp = tempfile::tempdir().expect("tempdir");
    let work = canonical_for_test(temp.path()).join("work");
    let system = canonical_for_test(temp.path()).join("system");
    let elsewhere = canonical_for_test(temp.path()).join("elsewhere");
    for directory in [&work, &system, &elsewhere] {
        std::fs::create_dir(directory).expect("mkdir");
        std::fs::write(directory.join("file.txt"), "x").expect("write");
    }
    let cwd = SharedCwd::new(work.clone());
    let at = |level| SharedPermission::new(level, EnabledPermissions::ALL);

    let confined = ReadScope::confined(at(Permission::Read), vec![], vec![system.clone()]);
    assert!(confined.admit(&cwd, &work.join("file.txt")).is_ok());
    assert!(confined.admit(&cwd, &system.join("file.txt")).is_ok());
    let refusal = confined
        .admit(&cwd, &elsewhere.join("file.txt"))
        .expect_err("outside the roots");
    assert!(
        refusal.contains("outside the readable directories")
            && refusal.contains(&work.display().to_string())
            && refusal.contains("the system directories")
            && !refusal.contains(&system.display().to_string()),
        "the refusal names the session's root and the system directories in a word: {refusal}"
    );
    assert_eq!(
        confined.confined_to_at(Permission::Read, &cwd),
        Some(vec![work.clone(), system.clone()])
    );
    assert_eq!(
        confined.session_roots_at(Permission::Read, &cwd),
        Some(vec![work.clone()]),
        "the block names the session's roots alone"
    );

    let unrestricted =
        ReadScope::confined(at(Permission::Unrestricted), vec![], vec![system.clone()]);
    assert!(
        unrestricted
            .admit(&cwd, &elsewhere.join("file.txt"))
            .is_ok()
    );
    assert_eq!(
        unrestricted.confined_to_at(Permission::Unrestricted, &cwd),
        None
    );

    let unconfined = ReadScope::unconfined(at(Permission::Read));
    assert!(unconfined.admit(&cwd, &elsewhere.join("file.txt")).is_ok());
    assert_eq!(unconfined.confined_to_at(Permission::Read, &cwd), None);
}

/// A symlink inside a root that points out of it resolves to where it lands, and is refused
/// there; a walk that reaches it through the fence steps around it.
#[cfg(unix)]
#[test]
fn a_symlink_out_of_a_readable_root_is_refused_by_the_fence() {
    use crate::permission::{EnabledPermissions, Permission, SharedPermission};
    let temp = tempfile::tempdir().expect("tempdir");
    let work = canonical_for_test(temp.path()).join("work");
    let elsewhere = canonical_for_test(temp.path()).join("elsewhere");
    std::fs::create_dir_all(&work).expect("mkdir");
    std::fs::create_dir_all(&elsewhere).expect("mkdir");
    std::fs::write(elsewhere.join("secret"), "x").expect("write");
    std::os::unix::fs::symlink(elsewhere.join("secret"), work.join("link")).expect("link");
    let cwd = SharedCwd::new(work.clone());
    let scope = ReadScope::confined(
        SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        vec![],
        vec![],
    );
    let fence = scope.fence(&cwd);
    let through_link = fence
        .refusal(&work.join("link"))
        .expect("the link lands outside");
    assert!(
        through_link.contains(&work.join("link").display().to_string())
            && !through_link.contains(&elsewhere.display().to_string()),
        "the refusal names the link as spelled, not where it leads: {through_link}"
    );
    assert!(!fence.hides(&work), "the root itself is inside");
    assert!(
        !fence.hides(&work.join("missing")),
        "a path that does not exist inside the roots is admitted; the read of it fails on \
             its own"
    );
    assert_eq!(
        fence.refusal(&elsewhere.join("missing")),
        fence
            .refusal(&elsewhere.join("secret"))
            .map(|refusal| refusal.replace(
                &elsewhere.join("secret").display().to_string(),
                &elsewhere.join("missing").display().to_string()
            )),
        "a path outside the roots is refused in the same words whether or not it exists"
    );
    std::os::unix::fs::symlink(&elsewhere, work.join("door")).expect("link");
    assert!(
        fence.hides(&work.join("door").join("missing")),
        "a missing name behind a link out of the roots is judged where the link leads"
    );
}

/// A link whose target is missing is followed to where it leads, so a missing path behind it
/// is judged where the kernel would fail on it: outside the roots when the target is, and
/// refused in the words an existing one is; an absolute and a relative target alike, and a
/// chain. A loop is left as spelled, inside, where the read fails on its own.
#[cfg(unix)]
#[test]
fn a_dangling_link_is_followed_to_where_it_leads() {
    use crate::permission::{EnabledPermissions, Permission, SharedPermission};
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    let work = base.join("work");
    let elsewhere = base.join("elsewhere");
    for directory in [&work, &elsewhere] {
        std::fs::create_dir_all(directory).expect("mkdir");
    }
    std::os::unix::fs::symlink(elsewhere.join("missing"), work.join("dangling")).expect("link");
    std::os::unix::fs::symlink("../elsewhere/missing", work.join("relative")).expect("link");
    std::os::unix::fs::symlink("dangling", work.join("chain")).expect("link");
    std::os::unix::fs::symlink("loop", work.join("loop")).expect("link");

    assert_eq!(
        resolve_existing_prefix(&work.join("dangling")),
        elsewhere.join("missing")
    );
    assert_eq!(
        resolve_existing_prefix(&work.join("dangling").join("deeper")),
        elsewhere.join("missing").join("deeper"),
        "the walk continues past the target"
    );
    assert_eq!(
        resolve_existing_prefix(&work.join("relative")),
        elsewhere.join("missing"),
        "a relative target resolves against the link's directory"
    );
    assert_eq!(
        resolve_existing_prefix(&work.join("chain")),
        elsewhere.join("missing")
    );
    assert_eq!(
        resolve_existing_prefix(&work.join("loop")),
        work.join("loop"),
        "a loop stays as spelled"
    );

    // Through the fence: the link is refused as the existing target would be, named as
    // spelled, and a missing name inside the roots is still admitted.
    let cwd = SharedCwd::new(work.clone());
    let scope = ReadScope::confined(
        SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        vec![],
        vec![],
    );
    let fence = scope.fence(&cwd);
    let refusal = fence
        .refusal(&work.join("dangling"))
        .expect("the link leads outside");
    assert!(
        refusal.contains(&work.join("dangling").display().to_string())
            && !refusal.contains(&elsewhere.display().to_string()),
        "{refusal}"
    );
    assert_eq!(
        refusal.replace("dangling", "missing"),
        fence
            .refusal(&elsewhere.join("missing"))
            .map(|refusal| refusal.replace(
                &elsewhere.display().to_string(),
                &work.display().to_string()
            ))
            .expect("outside"),
        "the same words as for the target spelled outright"
    );
    assert!(fence.refusal(&work.join("loop")).is_none());
}

/// The boundary keeps the paths that exist, in both spellings, and drops a configured entry
/// that is missing, relative, or a directory the sandbox masks; a skill root comes along the
/// same way; and the base is resolved whether or not the switch is on, so a sub-agent a spawn
/// confines has the platform's paths.
#[test]
fn the_read_boundary_takes_only_paths_that_resolve() {
    let temp = tempfile::tempdir().expect("tempdir");
    let present = canonical_for_test(temp.path()).join("present");
    let skills = canonical_for_test(temp.path()).join("skills");
    std::fs::create_dir_all(&present).expect("mkdir");
    std::fs::create_dir_all(&skills).expect("mkdir");
    let missing = present.join("not-there");
    // `.` resolves against the process's directory, so only the relative rule drops it; `/tmp`
    // is a masked directory on Unix alone.
    let readable: Vec<PathBuf> = [present.clone(), missing.clone(), PathBuf::from(".")]
        .into_iter()
        .chain(cfg!(unix).then(|| PathBuf::from("/tmp")))
        .collect();
    let boundary = ReadBoundary::new(
        true,
        &readable,
        &[skills.clone(), skills.join("absent")],
        &Directories::new(None, None),
    );
    assert!(boundary.confined);
    assert!(boundary.base.contains(&present));
    assert!(boundary.base.contains(&skills), "a skill root is readable");
    assert!(!boundary.base.contains(&missing));
    assert!(!boundary.base.contains(&skills.join("absent")));
    let process_directory = std::env::current_dir()
        .and_then(std::fs::canonicalize)
        .map(strip_verbatim)
        .expect("current directory");
    assert!(
        !boundary.base.iter().any(|path| path.is_relative())
            && !boundary.base.contains(&process_directory),
        "a relative entry is dropped in both spellings: {:?}",
        boundary.base
    );
    #[cfg(unix)]
    assert!(
        !boundary.base.contains(&PathBuf::from("/tmp"))
            && !boundary.base.contains(&PathBuf::from("/private/tmp")),
        "a masked directory is dropped, or the bind would hand its sockets back: {:?}",
        boundary.base
    );
    let system = system_read_paths();
    assert!(
        !system.is_empty(),
        "every platform locates some system directory"
    );
    for path in &system {
        // Both spellings of an existing path: the name a bind mount wants and the target a
        // rule wants.
        assert_eq!(
            boundary.base.contains(path),
            path.exists(),
            "{}",
            path.display()
        );
        assert_eq!(
            boundary.base.contains(
                &std::fs::canonicalize(path)
                    .map(strip_verbatim)
                    .unwrap_or_default()
            ),
            path.exists(),
            "{}",
            path.display()
        );
    }
    let off = ReadBoundary::new(
        false,
        &readable,
        std::slice::from_ref(&skills),
        &Directories::new(None, None),
    );
    assert!(!off.confined);
    assert_eq!(
        off.base, boundary.base,
        "the base is the same with the switch off, for a sub-agent a spawn confines"
    );
}

/// A spawn turns read confinement on and never off: a confined parent's worker is confined
/// whatever the call says, an unconfined parent's when the call states a scope.
#[test]
fn a_spawn_turns_read_confinement_on_and_never_off() {
    let base = vec![PathBuf::from("/usr")];
    let on = ReadBoundary {
        confined: true,
        base: base.clone(),
        directories: Directories::new(None, None),
    };
    let off = ReadBoundary {
        confined: false,
        base: base.clone(),
        directories: Directories::new(None, None),
    };
    for stated in [false, true] {
        assert!(on.for_worker(stated).confined, "stated {stated}");
        assert_eq!(on.for_worker(stated).base, base);
    }
    assert!(!off.for_worker(false).confined);
    assert!(off.for_worker(true).confined);
    assert_eq!(off.for_worker(true).base, base);
}

/// A worker's directory is judged against the parent's readable reach at every level below
/// `unrestricted`, not only against its write reach at `workspace`: a parent at `read` whose
/// reads are confined cannot resume a worker in a directory it can no longer read.
#[test]
fn a_workers_directory_is_admitted_within_the_parents_readable_reach() {
    use crate::permission::{EnabledPermissions, Permission, SharedPermission};
    let temp = tempfile::tempdir().expect("tempdir");
    let work = canonical_for_test(temp.path()).join("work");
    let elsewhere = canonical_for_test(temp.path()).join("elsewhere");
    std::fs::create_dir_all(work.join("sub")).expect("mkdir");
    std::fs::create_dir_all(&elsewhere).expect("mkdir");
    let cwd = SharedCwd::new(work.clone());
    let roots = SharedRoots::default();
    let at = |level| SharedPermission::new(level, EnabledPermissions::ALL);

    let admit = |level, scope: &ReadScope, directory: &Path| {
        let parent = ParentReach {
            level,
            cwd: &cwd,
            roots: &roots,
            reads: scope,
        };
        admit_within_parent_reach(
            &parent,
            level == Permission::Workspace,
            directory,
            directory,
        )
    };

    let confined = ReadScope::confined(at(Permission::Read), vec![], vec![]);
    assert!(admit(Permission::Read, &confined, &work.join("sub")).is_ok());
    let refusal =
        admit(Permission::Read, &confined, &elsewhere).expect_err("outside the readable reach");
    assert!(
        refusal.contains("outside what this session reads")
            && refusal.contains(&work.display().to_string()),
        "{refusal}"
    );
    assert_eq!(
        admit(Permission::Read, &confined, &elsewhere.join("missing"))
            .expect_err("outside the readable reach, whether or not it exists"),
        refusal.replace(
            &elsewhere.display().to_string(),
            &elsewhere.join("missing").display().to_string()
        ),
        "a missing directory outside the reach is refused in the same words as one that is \
             there, so the refusal does not say which it is"
    );
    assert!(
        admit(Permission::Unrestricted, &confined, &elsewhere).is_ok(),
        "`unrestricted` reaches everywhere"
    );

    let open = ReadScope::unconfined(at(Permission::Read));
    assert!(
        admit(Permission::Read, &open, &elsewhere).is_ok(),
        "a parent reading everywhere bounds nothing at `read`"
    );
    let refusal =
        admit(Permission::Workspace, &open, &elsewhere).expect_err("outside the write reach");
    assert!(
        refusal.contains("outside this session's workspace"),
        "{refusal}"
    );
    assert_eq!(
        admit(Permission::Workspace, &open, &elsewhere.join("missing"))
            .expect_err("outside the write reach, whether or not it exists"),
        refusal.replace(
            &elsewhere.display().to_string(),
            &elsewhere.join("missing").display().to_string()
        )
    );
}

/// A session's root under `/dev` stays in the readable roots, behind the `/dev` that covers it:
/// a sandbox that mounts a `/dev` of its own reaches the root only by the root's own name. A
/// root under any other base path folds into it, and `/dev` as a root is named once.
#[test]
fn a_session_s_root_under_dev_stays_beside_dev() {
    let (usr, dev) = (PathBuf::from("/usr"), PathBuf::from("/dev"));
    let base = [usr.clone(), dev.clone()];
    let session = [
        PathBuf::from("/dev/shm/work"),
        PathBuf::from("/dev/shm/work/nested"),
        PathBuf::from("/usr/share/doc"),
    ];
    assert_eq!(readable_roots(&session, &base), vec![
        usr.clone(),
        dev.clone(),
        PathBuf::from("/dev/shm/work")
    ]);
    assert_eq!(readable_roots(std::slice::from_ref(&dev), &base), vec![
        dev, usr
    ]);
}

/// A directory the base set names under `/dev` stays as a session's root there does, since the
/// configuration's directory reaches a command the same way; of two nested directories under
/// `/dev`, whichever list names them, the broader one stays.
#[test]
fn a_base_directory_under_dev_stays_beside_dev() {
    let (usr, dev) = (PathBuf::from("/usr"), PathBuf::from("/dev"));
    let shared = PathBuf::from("/dev/shm/shared");
    let base = [usr.clone(), dev.clone(), shared.clone()];
    let session = [PathBuf::from("/home/work"), shared.join("work")];
    assert_eq!(readable_roots(&session, &base), vec![
        PathBuf::from("/home/work"),
        usr,
        dev,
        shared
    ]);
}

/// The readable roots fold in the writable roots, the read-only roots and the base set, each
/// canonical, with a root already covered by another dropped.
#[test]
fn readable_roots_fold_every_kind_of_root_in() {
    let temp = tempfile::tempdir().expect("tempdir");
    let top = canonical_for_test(temp.path());
    let work = top.join("work");
    let nested = work.join("nested");
    let docs = top.join("docs");
    for directory in [&work, &nested, &docs] {
        std::fs::create_dir_all(directory).expect("mkdir");
    }
    let session = usable_roots(
        [work.clone(), nested, docs.clone()],
        &Directories::new(None, None),
    );
    let roots = readable_roots(&session, &[top.join("system")]);
    assert_eq!(roots, vec![work, docs, top.join("system")]);
}

/// The network line is stated only where something is cut off; at `unrestricted`, where
/// nothing confines the shell, it names the tool the cut still withholds; and where the
/// shell's backend holds the setting as another value, each tool's own is named.
#[test]
fn the_scope_lines_state_the_network_only_when_it_is_cut_off() {
    use crate::config::Network;
    let cwd = std::path::Path::new("/work");
    let lines = |permission, network, shell_network| {
        render_scope_lines(&ScopeLines {
            permission,
            cwd,
            roots: &[],
            readable: None,
            network,
            shell_network,
            directories: &Directories::new(None, None),
        })
    };
    assert!(
        lines(Permission::Workspace, Network::None, Network::None)
            .ends_with("Network: none (shell and web_fetch)\n")
    );
    assert!(!lines(Permission::Workspace, Network::Host, Network::Host).contains("Network:"));
    assert!(
        lines(Permission::Unrestricted, Network::None, Network::Host)
            .ends_with("Network: none (web_fetch)\n")
    );
    assert!(lines(Permission::Read, Network::None, Network::None).contains("Network: none"));
    assert!(
        lines(Permission::Read, Network::Remote, Network::Remote)
            .ends_with("Network: remote (shell and web_fetch)\n")
    );
    // A backend that holds `remote` as `none`, and the restricted token, which holds `none`
    // as the host for a command: the line names what each tool reaches.
    assert!(
        lines(Permission::Read, Network::Remote, Network::None)
            .ends_with("Network: remote (web_fetch), none (shell)\n")
    );
    assert!(
        lines(Permission::Read, Network::None, Network::Host)
            .ends_with("Network: none (web_fetch)\n")
    );
    assert!(
        lines(Permission::Unrestricted, Network::Remote, Network::Host)
            .ends_with("Network: remote (web_fetch)\n")
    );
}

/// A follow-up holds a sub-agent to the directories its spawn named. A worker that writes a
/// directory above its working directory can put a link where that one stood: the recorded scope
/// is then refused, naming the field, the directory and where it leads now, where the acceptor
/// alone would hand the worker that place. A link that leads out of the parent's reach is refused
/// in the acceptor's own words, which say neither where it leads nor whether anything is there.
#[cfg(unix)]
#[test]
fn a_recorded_scope_is_held_to_the_directories_its_spawn_named() {
    use crate::permission::Permission;
    let temp = tempfile::tempdir().expect("tempdir");
    let base = canonical_for_test(temp.path());
    let project = base.join("project");
    let granted = project.join("granted");
    let task = granted.join("task");
    let kept_back = project.join("kept-back");
    let outside = base.join("outside");
    for directory in [&task, &kept_back, &outside] {
        std::fs::create_dir_all(directory).expect("dirs");
    }
    let cwd = SharedCwd::new(project.clone());
    let roots = SharedRoots::default();
    let reads = reads_for_test();
    let parent = reach(Permission::Workspace, &cwd, &roots, &reads);

    // The spawn: the worker works in `granted/task` and may write all of `granted`.
    let recorded = accept_worker_scope(
        &parent,
        Permission::Workspace,
        &scope(&task, std::slice::from_ref(&granted), &[]),
    )
    .expect("the spawn's scope is inside the parent's workspace");
    assert_eq!(
        accept_recorded_worker_scope(&parent, Permission::Workspace, &recorded)
            .expect("a scope nothing has moved is the one a follow-up holds"),
        recorded
    );

    // What a command of the worker can do inside `granted`, which it writes.
    std::fs::remove_dir(&task).expect("remove");
    std::os::unix::fs::symlink(&kept_back, &task).expect("the link");
    assert_eq!(
        accept_worker_scope(&parent, Permission::Workspace, &recorded)
            .expect("the premise: the acceptor alone follows the link")
            .working_directory,
        kept_back
    );
    let refusal = accept_recorded_worker_scope(&parent, Permission::Workspace, &recorded)
        .expect_err("the working directory no longer resolves to itself")
        .to_string();
    assert!(
        refusal.contains("`working_directory`")
            && refusal.contains(&format!("'{}'", task.display()))
            && refusal.contains(&format!("'{}'", kept_back.display())),
        "{refusal}"
    );

    std::fs::remove_file(&task).expect("remove the link");
    std::os::unix::fs::symlink(&outside, &task).expect("a link out of the parent's reach");
    let refusal = accept_recorded_worker_scope(&parent, Permission::Workspace, &recorded)
        .expect_err("outside the parent's reach")
        .to_string();
    assert!(
        refusal.contains("outside this session's workspace")
            && !refusal.contains(&outside.display().to_string()),
        "{refusal}"
    );
}
