//! What a session says outside a card: a reply's words and reasoning, a notice, a prompt that
//! reached it from elsewhere than the editor, and the plan.

use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, NoticeSeverity, PlanEntry, PlanEntryPriority, PlanEntryStatus,
    SessionUpdate, TextContent,
};
use meka_base::{
    checklist::{ChecklistItem, ChecklistStatus},
    conversation::ContentBlock as MekaContentBlock,
};

/// The update that says a notice: a `notice` for an advisory when the client renders one, else an
/// assistant-message chunk. The chunk's `[Meka]` prefix (`[Meka warn]` for a
/// [`meka_base::ports::NoticeLevel::Warn`]) tells a person reading the transcript the line is
/// Meka's; a client that wants the severity advertises `session.notices` and reads it typed. A
/// stage direction is a chunk whatever the client renders: it annotates a place in the reply, and
/// a notice has no place.
///
/// Shorter than the label a model reads ahead of Meka's notes, since a person looking at their own
/// editor needs no gloss on the product's name.
pub(super) fn notice_update(
    notice: &meka_base::ports::Notice,
    client_renders_notices: bool,
) -> SessionUpdate {
    let text = match notice.kind {
        // Between the reply it annotates and the reply that follows.
        meka_base::ports::NoticeKind::StageDirection => {
            return own_paragraph(&format!("({})", notice.text));
        }
        meka_base::ports::NoticeKind::Advisory if client_renders_notices => {
            let severity = match notice.level {
                meka_base::ports::NoticeLevel::Info => NoticeSeverity::Info,
                meka_base::ports::NoticeLevel::Warn => NoticeSeverity::Warning,
            };
            return SessionUpdate::Notice(agent_client_protocol::v1::schema::Notice::new(
                severity,
                notice.text.clone(),
            ));
        }
        meka_base::ports::NoticeKind::Advisory => {
            let prefix = match notice.level {
                meka_base::ports::NoticeLevel::Info => "[Meka]",
                meka_base::ports::NoticeLevel::Warn => "[Meka warn]",
            };
            format!("{prefix} {}", notice.text)
        }
    };
    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
        agent_client_protocol::v1::schema::TextContent::new(text),
    )))
}

/// `text` of Meka's own as a paragraph of the agent message the editor builds from chunks. No
/// chunk Meka sends carries a `messageId`, the protocol's one mark of where a message's chunks
/// end, and this one can land between two of a reply's, so it brings its own paragraph breaks:
/// without them it reads as part of the sentence around it, and a fence that opens no line is no
/// fence.
pub(super) fn own_paragraph(text: &str) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        format!("\n\n{text}\n\n"),
    ))))
}

/// Convert Meka's checklist into ACP [`PlanEntry`] rows for [`SessionUpdate::Plan`]. A deferred
/// item is still open from the user's side and ACP has no fourth state, so it reports as
/// `Pending`, with what it waits on in its text. Completed and canceled items have left the list,
/// so the panel only ever shows what remains. Meka tracks no per-item priority, so every entry is
/// reported as `Medium`.
pub(super) fn checklist_to_plan(items: &[ChecklistItem]) -> Vec<PlanEntry> {
    items
        .iter()
        .map(|item| {
            let status = match item.status {
                ChecklistStatus::Pending | ChecklistStatus::Deferred => PlanEntryStatus::Pending,
                ChecklistStatus::InProgress => PlanEntryStatus::InProgress,
            };
            let content = match item.status {
                ChecklistStatus::Deferred => {
                    let reason = item.reason.as_deref().unwrap_or_default();
                    format!("{} (deferred: {reason})", item.text)
                }
                ChecklistStatus::Pending | ChecklistStatus::InProgress => item.text.clone(),
            };
            PlanEntry::new(content, PlanEntryPriority::Medium, status)
        })
        .collect()
}

/// What a replay sends for a reply's `block` when it holds words or reasoning, as the live turn
/// sent it: a refusal's words as the model's, nothing for a part with nothing to read.
/// `after_thought` says whether the last update was a thought, and is kept up to date.
pub(super) fn reply_update(
    block: &MekaContentBlock,
    after_thought: &mut bool,
) -> Option<SessionUpdate> {
    let (update, thought) = match block {
        MekaContentBlock::Text { text, .. } | MekaContentBlock::Refusal { text, .. } => {
            if meka_base::text::is_blank(text) {
                return None;
            }
            let update = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                agent_client_protocol::v1::schema::TextContent::new(text.clone()),
            )));
            (update, false)
        }
        MekaContentBlock::Thinking { parts, .. } => {
            let reasoning = meka_base::conversation::reasoning_text(parts);
            if meka_base::text::is_blank(&reasoning) {
                return None;
            }
            (thought_chunk(&reasoning, *after_thought), true)
        }
        MekaContentBlock::RedactedThinking { .. } => (
            thought_chunk(meka_base::conversation::REDACTED_THINKING, *after_thought),
            true,
        ),
        _ => return None,
    };
    *after_thought = thought;
    Some(update)
}

/// A thought's words as the chunk that carries them. The protocol tells one message's chunks from
/// another's only by a `messageId`, which no chunk Meka sends carries, so a thought that follows
/// another starts a paragraph of its own.
pub(super) fn thought_chunk(text: &str, after_thought: bool) -> SessionUpdate {
    let text = if after_thought {
        format!("\n\n{text}")
    } else {
        text.to_string()
    };
    SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(
        agent_client_protocol::v1::schema::TextContent::new(text),
    )))
}

/// Build the `session/update` that shows a schedule's prompt as the user turn that triggered the
/// reply.
///
/// Zed skips an echoed `UserMessageChunk` only when it matches a message it optimistically added
/// itself before calling `session/prompt`. A scheduled turn has no such message, so this renders --
/// and without it the editor would show an answer with nothing above it explaining the question.
pub(super) fn out_of_band_prompt_update(prompt: &str) -> SessionUpdate {
    SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        prompt.to_string(),
    ))))
}

#[cfg(test)]
mod tests;
