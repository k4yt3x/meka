use std::cell::Cell;

use super::{Residency, is_ours};

/// The inbox driver's question takes a session this process holds as its own, mid-turn too,
/// since the driver waits for the turn, and answers without probing the lock it holds itself.
#[test]
fn a_session_this_process_holds_is_its_own_mid_turn_or_not() {
    for residency in [Residency::Resident, Residency::MidTurn] {
        let probed = Cell::new(false);
        let ours = is_ours(residency, || {
            probed.set(true);
            false
        });
        assert!(ours, "{residency:?}");
        assert!(!probed.get(), "{residency:?} was probed");
    }
}

/// The case this exists for: a session an operator has open in a screen. Declining here is what
/// keeps `prepare` from evaluating the schedule's gate for a session whose turns this process
/// does not run.
#[test]
fn a_session_another_process_holds_is_declined() {
    assert!(!is_ours(Residency::NotResident, || false));
    assert!(
        is_ours(Residency::NotResident, || true),
        "a free lock is ours to take"
    );
}

/// An unreadable session map means we cannot rule out being the holder, so the probe would be
/// unsound. Skipping the tick is free: the schedule keeps its occurrence and comes back.
#[test]
fn an_unreadable_session_map_declines_rather_than_probing() {
    let probed = Cell::new(false);
    let takeable = is_ours(Residency::Unknown, || {
        probed.set(true);
        true
    });
    assert!(!takeable);
    assert!(
        !probed.get(),
        "probing would be unsound when we may be the holder"
    );
}
