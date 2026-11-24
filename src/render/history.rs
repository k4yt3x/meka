//! What a stored nudge stands for on a replay.

/// The stage direction a replayed nudge stands for, or none for a message that is not one. The
/// live run announced a checklist nudge with its counts, which the message does not carry, so the
/// replay says what it can; the nudge for a visible reply was announced by nothing, and stands for
/// nothing here.
pub(crate) fn nudge_direction(message: &meka_base::conversation::Message) -> Option<&'static str> {
    match message.nudge() {
        Some((meka_base::conversation::NudgeKind::Checklist, _)) => {
            Some("Checklist: items still open, continuing")
        }
        Some((meka_base::conversation::NudgeKind::VisibleReply, _)) | None => None,
    }
}

#[cfg(test)]
mod tests;
