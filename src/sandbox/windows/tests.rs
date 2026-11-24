use super::*;

/// Read a directory's DACL and ask whether Meka's write ACE is on it.
///
/// Test-only, because production only ever asks this from inside `set_workspace_ace`, which
/// already holds the descriptor it read.
fn carries_workspace_ace(root: &std::path::Path) -> bool {
    let sid_text: Vec<u16> = workspace_write_sid(root)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut sid: *mut core::ffi::c_void = ptr::null_mut();
    assert_ne!(
        unsafe { ConvertStringSidToSidW(sid_text.as_ptr(), &mut sid) },
        0,
        "the capability SID must parse"
    );
    let _sid_guard = LocalFreeGuard(sid);
    let target: Vec<u16> = root
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut acl: *mut ACL = ptr::null_mut();
    let mut descriptor: *mut core::ffi::c_void = ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            target.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    assert_eq!(status, 0, "reading the DACL must succeed");
    let _descriptor_guard = LocalFreeGuard(descriptor);
    unsafe { has_workspace_ace(acl, sid) }
}

/// The short-circuit that keeps `ensure` from re-propagating the DACL on every command must
/// answer both ways against a real ACL.
///
/// Both failure directions are silent, which is why this is asserted rather than reasoned
/// about. Always-false costs only time, so nothing would ever surface it: the measured
/// 280ms-per-command would simply stay. Always-true is worse -- `ensure` would stop placing
/// the ACE at all and every `workspace` write would be denied on a tree Meka believed it
/// had granted.
///
/// The specific traps are the mask and the flags, and both were settled by dumping a real
/// ACL rather than by reasoning: the mask comes back as the `GENERIC_WRITE | DELETE` that
/// was written and is *not* mapped to `FILE_GENERIC_WRITE`, while the flags come back as
/// `0xb`, carrying an `INHERIT_ONLY_ACE` bit nothing in Meka asked for. A check written
/// from the documentation alone would have tested for flag equality and never matched.
#[test]
fn the_workspace_ace_is_recognized_once_placed_and_not_before() {
    let workspace = tempfile::tempdir().expect("temp dir");
    let root = workspace.path();

    assert!(
        !carries_workspace_ace(root),
        "a fresh directory carries no workspace ACE"
    );

    unsafe { set_workspace_ace(root, true) }.expect("granting must succeed");
    assert!(
        carries_workspace_ace(root),
        "the ACE just placed must be recognized, or `ensure` re-propagates the whole tree \
             on every command"
    );

    unsafe { set_workspace_ace(root, false) }.expect("revoking must succeed");
    assert!(
        !carries_workspace_ace(root),
        "a revoked ACE must read as absent, or `ensure` would skip re-placing a grant that \
             another Meka took back"
    );
}

/// The capability SID is stable for a path and distinct between paths.
///
/// Stability is what lets a grant be recognized and revoked instead of accumulating a new
/// ACE per run; distinctness is what stops two of the user's workspaces sharing one.
#[test]
fn the_workspace_sid_is_deterministic_and_per_path() {
    let a = std::path::Path::new(r"C:\Users\x\project");
    let b = std::path::Path::new(r"C:\Users\x\other");
    assert_eq!(workspace_write_sid(a), workspace_write_sid(a));
    assert_ne!(workspace_write_sid(a), workspace_write_sid(b));
    assert!(workspace_write_sid(a).starts_with("S-1-4-"));
    // Windows paths are case-insensitive, so two spellings of one directory must not mint
    // two identities and leave half the ACEs unrevoked.
    assert_eq!(
        workspace_write_sid(a),
        workspace_write_sid(std::path::Path::new(r"C:\USERS\X\PROJECT"))
    );
}

/// Every caller shares one ledger, so no teardown can revoke another's grant.
///
/// The failure this guards is quiet: with a ledger per `ToolRegistry`, a sub-agent finishing
/// its task dropped its registry and took the parent's ACEs with it, leaving a parent still at
/// `workspace` unable to write to its own root.
#[test]
fn the_process_shares_one_grant_ledger() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = crate::workspace::canonical_for_test(temp.path());

    // A sub-agent's handle, taken and dropped the way its `ToolRegistry` is dropped the
    // moment its task finishes. Identity alone (`Arc::ptr_eq` on two calls) was the whole
    // test and could not fail: a `OnceLock` returns itself by construction, so it held
    // equally well for the per-registry ledger this exists to rule out.
    {
        let borrowed = std::sync::Arc::clone(process_grants());
        borrowed.ensure(&root).expect("grant");
    }
    assert!(
        icacls(&root).contains(&workspace_write_sid(&root)),
        "one holder going away must not take the grant with it"
    );

    // And the grant placed through that handle is the one the process-wide release takes
    // back, which is the other half of "one ledger".
    process_grants().revoke_all();
    assert!(
        !icacls(&root).contains(&workspace_write_sid(&root)),
        "the shared ledger must still own what was granted through a clone of it"
    );
}

/// A granted ACE is visible and a revoked one leaves nothing behind.
#[test]
fn a_workspace_grant_round_trips() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = crate::workspace::canonical_for_test(temp.path());
    let grants = WindowsGrants::default();

    grants.ensure(&root).expect("grant");
    let after_grant = icacls(&root);
    assert!(
        after_grant.contains(&workspace_write_sid(&root)),
        "the capability must appear in the DACL: {after_grant}"
    );

    grants.revoke_all();
    let after_revoke = icacls(&root);
    assert!(
        !after_revoke.contains(&workspace_write_sid(&root)),
        "revoking must leave no residue: {after_revoke}"
    );
}

fn icacls(path: &std::path::Path) -> String {
    let output = std::process::Command::new("icacls")
        .arg(path)
        .output()
        .expect("icacls");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Allocating a console must not disturb stdin/stdout.
///
/// Under ACP Meka speaks JSON-RPC over those handles, so a console allocation that
/// redirected them would break the session silently, with no error anywhere.
///
/// **What this covers and what it cannot.** It calls `allocate_hidden_console` rather than
/// `ensure_console`, because a `cargo test` process always has a console and `ensure_console`
/// returns early: the previous version of this test never reached the code it was named after.
/// Calling the inner function does run the snapshot-and-restore, but `AllocConsole` itself
/// fails with `ERROR_ACCESS_DENIED` in a process that already has one, so the branch where the
/// allocation *succeeds* and rebinds the handles is still not reachable from a test binary.
/// That branch is verified by running Meka headless on Windows hardware, which is where the
/// feasibility probe measured it in the first place.
#[test]
fn allocating_a_console_leaves_the_standard_handles_alone() {
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    let (before_in, before_out) = unsafe {
        (
            GetStdHandle(STD_INPUT_HANDLE),
            GetStdHandle(STD_OUTPUT_HANDLE),
        )
    };
    // Safe: the body is a snapshot-and-restore around one `AllocConsole`, and a test
    // process already holds a console, so that call is a no-op here.
    unsafe { allocate_hidden_console() };
    let (after_in, after_out) = unsafe {
        (
            GetStdHandle(STD_INPUT_HANDLE),
            GetStdHandle(STD_OUTPUT_HANDLE),
        )
    };
    assert_eq!(before_in, after_in, "stdin was rebound");
    assert_eq!(before_out, after_out, "stdout was rebound");
}
