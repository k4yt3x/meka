use super::*;

/// A replay does not put the nudge's words in the user's mouth: a checklist nudge stands for
/// the stage direction the live run showed, and the thinking-only one for nothing, as live.
#[test]
fn a_replayed_nudge_is_a_stage_direction_or_nothing() {
    let checklist = meka_base::conversation::Message::nudge_message(
        meka_base::conversation::NudgeKind::Checklist,
        "[Checklist: items are still open, so this turn is not over.]",
    );
    assert_eq!(
        nudge_direction(&checklist),
        Some("Checklist: items still open, continuing")
    );
    let thinking = meka_base::conversation::Message::nudge_message(
        meka_base::conversation::NudgeKind::VisibleReply,
        meka_base::conversation::THINKING_ONLY_NUDGE,
    );
    assert_eq!(nudge_direction(&thinking), None);
}
