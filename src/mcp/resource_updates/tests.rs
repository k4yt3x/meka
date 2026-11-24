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
/// unbounded one is memory a remote peer decides the size of. Raising `MAX_LEDGER_ENTRIES` to
/// `usize::MAX` left every suite green.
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
