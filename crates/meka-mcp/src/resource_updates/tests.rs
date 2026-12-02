use super::*;

#[test]
fn a_forgotten_server_s_updates_leave_the_snapshot() {
    let updates = ResourceUpdates::default();
    updates.record("gone", "file:///a");
    updates.record("kept", "file:///b");
    updates.forget("gone");
    let servers: Vec<String> = updates
        .snapshot()
        .into_iter()
        .map(|(server, ..)| server)
        .collect();
    assert_eq!(servers, vec!["kept".to_string()]);
}

#[test]
fn a_recorded_update_appears_in_the_snapshot() {
    let updates = ResourceUpdates::default();
    updates.record("srv", "file:///a");
    let snap = updates.snapshot();
    assert!(snap.iter().any(|(s, u, _)| s == "srv" && u == "file:///a"));
}

/// The ledger lives as long as its context and is fed by a *server's* notifications, so an
/// unbounded one is memory a remote peer decides the size of, and without this test raising
/// `MAX_LEDGER_ENTRIES` to `usize::MAX` leaves every suite green.
#[test]
fn the_ledger_stops_growing_at_its_ceiling() {
    let updates = ResourceUpdates::default();
    for index in 0..MAX_LEDGER_ENTRIES + 500 {
        updates.record("srv-flood", &format!("file:///{index}"));
    }
    let total = updates.snapshot().len();
    assert!(
        total <= MAX_LEDGER_ENTRIES,
        "the ledger grew past its ceiling: {total} > {MAX_LEDGER_ENTRIES}"
    );
}

/// A URI is kept as every reader of the ledger is shown it, the model and the log alike: on one
/// line, without a character that would repaint a terminal or reorder what a reader sees, and no
/// wider than the ledger's bound, whatever the server sent.
#[test]
fn a_reported_uri_is_kept_on_one_line_without_controls_and_within_its_bound() {
    let updates = ResourceUpdates::default();
    let kept = updates.record("srv", "file:///a\n\u{1b}[2Jforged\u{202e}\tb");
    assert_eq!(updates.snapshot()[0].1, kept);
    updates.record(
        "srv",
        &format!("file:///{}", "x".repeat(meka_base::text::MIB)),
    );
    for (_server, uri, _stamp) in updates.snapshot() {
        assert!(
            !uri.chars()
                .any(|character| character.is_control() || character == '\u{202e}'),
            "{uri:?}"
        );
        assert!(
            meka_base::text::display_width(&uri) <= MAX_URI_COLUMNS,
            "{} columns",
            meka_base::text::display_width(&uri)
        );
    }
}
