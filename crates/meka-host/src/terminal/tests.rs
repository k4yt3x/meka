use super::*;

/// The Ctrl+C ladder's rungs. Each is behavior: collapsing the second press into the third makes
/// Ctrl+C Ctrl+C leave instead of stopping the background tasks, which is the unrecoverable outcome
/// the ladder exists to put one more keystroke in front of.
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

// The ladder.

/// Each press climbs the ladder a turn started: the turn, then the background tasks, then the
/// process. A press that finds no turn after one that did starts a ladder of its own.
#[test]
fn the_ladder_climbs_while_a_turn_is_found_and_starts_again_once_none_is() {
    let turn = Some(uuid::Uuid::new_v4());
    let mut ladder = Ladder::default();
    assert_eq!(ladder.press(turn), Escalation::CancelTurn);
    assert_eq!(ladder.press(turn), Escalation::CancelBackgroundTasks);
    assert_eq!(ladder.press(None), Escalation::CancelTurn);
    assert_eq!(ladder.press(None), Escalation::CancelBackgroundTasks);
    assert_eq!(ladder.press(None), Escalation::Leave);
}

/// The count starts over at each turn's start: a press in each of two turns in a row, and a press
/// in a turn after an idle one, are each the first rung.
#[test]
fn the_ladder_starts_over_with_each_turn() {
    let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let mut ladder = Ladder::default();
    assert_eq!(ladder.press(Some(first)), Escalation::CancelTurn);
    assert_eq!(
        ladder.press(Some(second)),
        Escalation::CancelTurn,
        "a press in the next turn is that turn's first"
    );
    let mut ladder = Ladder::default();
    assert_eq!(ladder.press(None), Escalation::CancelTurn);
    assert_eq!(
        ladder.press(Some(first)),
        Escalation::CancelTurn,
        "a press in a turn after an idle one is the turn's first"
    );
}

/// A turn known only by its start, one that started and ended between two idle presses, starts
/// the count over too.
#[test]
fn a_turn_that_started_between_two_idle_presses_starts_the_count_over() {
    let mut ladder = Ladder::default();
    assert_eq!(ladder.press(None), Escalation::CancelTurn);
    ladder.started(uuid::Uuid::new_v4());
    assert_eq!(ladder.press(None), Escalation::CancelTurn);
    assert_eq!(ladder.press(None), Escalation::CancelBackgroundTasks);
}

/// Today's rule kept: a press in a turn, the turn ends, then two presses that find none: the first
/// rung, the first again, then the second.
#[test]
fn a_press_that_finds_no_turn_after_one_that_did_starts_a_ladder_of_its_own() {
    let turn = uuid::Uuid::new_v4();
    let mut ladder = Ladder::default();
    ladder.started(turn);
    assert_eq!(ladder.press(Some(turn)), Escalation::CancelTurn);
    assert_eq!(ladder.press(None), Escalation::CancelTurn);
    assert_eq!(ladder.press(None), Escalation::CancelBackgroundTasks);
}

/// A press heard while the one before it waits on its stop's answer finds a session that is not
/// answering: both are counted at once, so no rung waits on the session. The answers that come
/// later count nothing again, and name the turn whose ladder the count is on.
#[test]
fn a_press_heard_while_the_one_before_waits_on_its_answer_is_counted_at_once() {
    let turn = Some(uuid::Uuid::new_v4());
    let mut ladder = Ladder::default();
    assert_eq!(ladder.pressed(), [], "a press alone waits on its answer");
    assert_eq!(ladder.pressed(), [
        Escalation::CancelTurn,
        Escalation::CancelBackgroundTasks
    ]);
    assert_eq!(ladder.pressed(), [Escalation::Leave]);
    for _ in 0..3 {
        assert_eq!(ladder.answered(turn), None);
    }
    assert_eq!(ladder.pressed(), []);
    assert_eq!(
        ladder.answered(turn),
        Some(Escalation::Leave),
        "the turn the late answers found is the one the count was on"
    );
}
