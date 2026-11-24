/// The discard deletes through the guarded door. What that defends needs a second process: the
/// row's lock has gone by the time it runs, and `meka -c` there can take the newest root in
/// the gap, after which the plain door cascaded the row away under a session that process was
/// running. Asserted against the source, as the HTTP twin
/// `a_failed_build_rolls_its_row_back_through_the_guarded_door` is; the guarded door's own
/// refusal is `deleting_a_session_another_process_holds_is_refused`.
#[test]
fn an_unusable_session_is_discarded_through_the_guarded_door() {
    let source = include_str!("../session.rs").replace("\r\n", "\n");
    let body = source
        .split("async fn discard_unusable_session(")
        .nth(1)
        .expect("the discard this assertion is about")
        .split("\n}\n")
        .next()
        .expect("splitting always yields a first part");
    assert!(
        body.contains("discarded unusable session"),
        "the scanned region no longer covers the discard, so this assertion proves nothing"
    );
    assert!(
        body.contains("delete_session_unless_attached("),
        "the discard must delete through the guarded door"
    );
    assert!(
        !body.contains(".delete_session("),
        "and must not take the plain door, which deletes under whoever holds the row"
    );
}
