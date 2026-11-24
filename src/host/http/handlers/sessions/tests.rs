/// The dormant repin must hold both locks; see
/// [`crate::host::http::reattach::assert_dormant_fast_path_is_serialized`] for why this is
/// asserted against the source.
///
/// What it defends here: the function decides what to write on the strength of the session
/// *not* being resident, then awaits five times before writing. Without the reconstruction
/// lock, any turn, scheduler fire, compaction or rewind arriving meanwhile rebuilds the agent
/// from the *old* profile; the row then moves and the session runs, bills and gauges the
/// profile it had left until it is evicted -- hours, at the default idle timeout.
///
/// `tests/serve.rs`'s `a_dormant_repin_and_the_agent_rebuilt_after_it_agree` covers what is
/// reachable -- that the PATCH takes the dormant path at all, and that the row and the agent
/// rebuilt from it agree afterwards -- but not the serialization, which only shows up under a
/// race it cannot create.
#[test]
fn the_dormant_patch_serializes_against_reconstruction() {
    crate::host::http::reattach::assert_dormant_fast_path_is_serialized(
        include_str!("../sessions.rs"),
        "async fn patch_dormant_session(",
        "dormant_record(state, id)",
        "record_profile_switch(",
    );
}

/// Both rollbacks delete through the guarded door. What that defends needs a second process:
/// the row's lock has gone by the time either runs, and `meka -c` there can take the newest
/// root in the gap, after which the plain door cascaded the row away under a session that
/// process was running. Asserted against the source for the reason the test above is; the
/// guarded door's own refusal is `deleting_a_session_another_process_holds_is_refused`.
#[test]
fn a_failed_build_rolls_its_row_back_through_the_guarded_door() {
    let source = include_str!("../sessions.rs").replace("\r\n", "\n");
    for (signature, sentinel) in [
        (
            "impl Drop for SessionRollback {",
            "session rollback: deleted orphan row",
        ),
        ("async fn roll_back_fork(", "failed to roll back fork"),
    ] {
        let body = source
            .split(signature)
            .nth(1)
            .expect("the rollback this assertion is about")
            .split("\n}\n")
            .next()
            .expect("splitting always yields a first part");
        assert!(
            body.contains(sentinel),
            "the scanned region no longer covers {signature}, so this assertion proves nothing"
        );
        assert!(
            body.contains("delete_session_unless_attached("),
            "{signature} must delete through the guarded door"
        );
        assert!(
            !body.contains(".delete_session("),
            "{signature} must not take the plain door, which deletes under whoever holds the row"
        );
    }
}
