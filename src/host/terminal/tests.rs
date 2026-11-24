use super::*;

/// The handler's count, driven the way SIGINT drives it, against a relay of the test's own: the
/// process-wide one is shared with every other test in the binary.
#[test]
fn a_press_between_turns_starts_a_ladder_of_its_own() {
    let relay = InterruptRelay {
        presses: std::sync::atomic::AtomicUsize::new(0),
        ladder_had_turn: std::sync::atomic::AtomicBool::new(false),
        pressed: tokio::sync::Notify::new(),
        told_to_leave: std::sync::atomic::AtomicBool::new(false),
    };
    let cancel = crate::host::CancelCell::default();

    let token = crate::agent::TurnCancellation::new();
    let published = cancel.publish(token.clone(), cancel.admit());
    assert_eq!(relay.count_press(&cancel), 1);
    assert!(token.is_canceled(), "the first press cancels the turn");
    assert_eq!(
        relay.count_press(&cancel),
        2,
        "a turn still unwinding takes the second press"
    );
    drop(published);

    assert_eq!(
        relay.count_press(&cancel),
        1,
        "a press between turns starts a ladder of its own instead of being the third"
    );
    assert_eq!(
        relay.count_press(&cancel),
        2,
        "a second press at a hung wait still reaches the background tasks"
    );

    let token = crate::agent::TurnCancellation::new();
    let _published = cancel.publish(token, cancel.admit());
    relay.reset();
    assert_eq!(
        relay.count_press(&cancel),
        1,
        "publishing a turn starts the count over, whatever the wait before it counted"
    );
}

/// The Ctrl+C ladder, which nothing else can reach.
///
/// `install_interrupt_handler` is a spawned listener on `tokio::signal::ctrl_c()` ending in
/// `std::process::exit(130)`, so no test drives it; the four mutants that survived the sweep
/// all lived in these two decisions. Both are behavior: collapsing the second press into the
/// third makes Ctrl+C Ctrl+C kill the process instead of the background tasks, which is the
/// unrecoverable outcome the ladder exists to put one more keystroke in front of.
#[test]
fn the_interrupt_ladder_escalates_one_press_at_a_time() {
    assert_eq!(
        escalation_for(1),
        Escalation::CancelTurn,
        "the first press is the shell's contract: the foreground job, and nothing else"
    );
    assert_eq!(
        escalation_for(2),
        Escalation::CancelBackgroundTasks,
        "the second stops the background work, and is the rung whose absence would make the \
             second press fatal"
    );
    for press in [3, 4, 99] {
        assert_eq!(
            escalation_for(press),
            Escalation::Leave,
            "press {press} is past the ladder and leaves"
        );
    }
    // Zero is unreachable -- the counter is incremented before this is asked -- so what matters
    // is that it does not land on a rung, not which one it picks.
    assert_eq!(escalation_for(0), Escalation::Leave);
}

/// Nothing is announced when nothing was stopped, and the plural agrees with the count.
#[test]
fn the_background_cancellation_notice_counts_what_it_stopped() {
    assert_eq!(
        background_cancellation_notice(0),
        None,
        "a second press with nothing running must not claim to have stopped anything"
    );
    assert_eq!(
        background_cancellation_notice(1).as_deref(),
        Some("Stopping 1 background task")
    );
    assert_eq!(
        background_cancellation_notice(4).as_deref(),
        Some("Stopping 4 background tasks")
    );
}
