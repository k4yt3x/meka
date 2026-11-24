//! Cheap, dependency-free token estimation for the context gauge's fallback paths: the
//! post-compaction interim, the pre-send projection, and a resume of a row that recorded no
//! measurement, where there is no fresh provider `usage` to read. The authoritative figure is
//! always the provider's reported usage (see `Agent::record_context_tokens`); this only fills the
//! gap until the next real response corrects it. [`bound_text`] is the other kind of number this
//! module gives: not an estimate but a bound, for the one caller that acts before any correction.
//!
//! We estimate on UTF-8 **byte** length, not `char` count. BPE tokenizers merge roughly four bytes
//! per token for ASCII, and byte length tracks token count far better than code-point count for
//! multibyte scripts: a CJK character is one `char` but ~3 UTF-8 bytes and ~1 token, so
//! `chars().count() / 4` would undercount CJK by ~3x while `len() / 4` stays in the right ballpark.
//! This mirrors Codex's "4 bytes per token" heuristic. It is deliberately approximate; precision is
//! not needed for a transient interim value.

use crate::conversation::{ContentBlock, Message};

/// UTF-8 bytes of text per estimated token.
const BYTES_PER_TOKEN: u64 = 4;

/// Flat estimate for an image block (images don't tokenize by text length). Mirrors Claude Code's
/// ~2000 and pi's 1200; a middle value is plenty for a fallback.
const IMAGE_TOKENS: u64 = 1500;

/// Small per-message overhead for the role/turn framing the wire format wraps around each message.
const MESSAGE_OVERHEAD_TOKENS: u64 = 4;

/// Estimate the tokens a string contributes, from its UTF-8 byte length. Rounds up so non-empty
/// text never estimates to zero.
pub(crate) fn estimate_text(text: &str) -> u64 {
    (text.len() as u64).div_ceil(BYTES_PER_TOKEN)
}

/// A *bound* on the tokens a string will cost, for text about to be put into context by a tool
/// that sizes its own result. The estimate above is corrected by the next measurement; a bound is
/// acted on before any measurement can correct it, and its wrong answers are not symmetric: too
/// low sends a request the window cannot hold, too high cuts a read the model can continue. So it
/// counts the way BPE tokenizers split at their finest, not on average: a run of letters merges
/// about five to a token, but every digit, symbol and non-ASCII character is counted as one, which
/// is where four bytes per token under-reads by two to three times (measured: 736 KB of digits
/// reported as 460k tokens). Whitespace merges into its neighbor, except that a run of it, the
/// indentation of code, costs one.
#[derive(Default)]
struct TokenBound {
    total: u64,
    letters: u32,
    whitespace: u32,
}

impl TokenBound {
    /// Letters per token in a run, the rate ordinary English words merge at.
    const LETTERS_PER_TOKEN: u32 = 5;

    fn push(&mut self, character: char) {
        if character.is_ascii_alphabetic() {
            self.whitespace = 0;
            self.letters += 1;
            if self.letters % Self::LETTERS_PER_TOKEN == 1 {
                self.total += 1;
            }
            return;
        }
        self.letters = 0;
        if character.is_ascii_whitespace() {
            self.whitespace += 1;
            if self.whitespace == 2 {
                self.total += 1;
            }
            return;
        }
        self.whitespace = 0;
        self.total += 1;
    }
}

/// The most tokens `text` is expected to cost; see [`TokenBound`].
pub(crate) fn bound_text(text: &str) -> u64 {
    let mut bound = TokenBound::default();
    for character in text.chars() {
        bound.push(character);
    }
    bound.total
}

/// The longest prefix of `text`, in bytes and on a character boundary, whose [`estimate_text`] is
/// within `tokens`. The estimate's counterpart of [`prefix_within`], for a cut that is measured
/// the way the rest of its budget is.
pub(crate) fn estimated_prefix_within(text: &str, tokens: u64) -> usize {
    let bytes = usize::try_from(tokens.saturating_mul(BYTES_PER_TOKEN)).unwrap_or(usize::MAX);
    text.floor_char_boundary(bytes.min(text.len()))
}

/// The longest prefix of `text`, in bytes and on a character boundary, whose [`bound_text`] is
/// within `tokens`.
pub(crate) fn prefix_within(text: &str, tokens: u64) -> usize {
    let mut bound = TokenBound::default();
    for (index, character) in text.char_indices() {
        bound.push(character);
        if bound.total > tokens {
            return index;
        }
    }
    text.len()
}

/// Estimate the tokens one message contributes to the context.
pub(crate) fn estimate_message(message: &Message) -> u64 {
    let mut total = MESSAGE_OVERHEAD_TOKENS;
    for block in &message.content {
        let block_tokens = match block {
            // Sent as text, so each costs what its text costs.
            ContentBlock::Text { .. }
            | ContentBlock::TurnContext { .. }
            | ContentBlock::Nudge { .. }
            | ContentBlock::HarnessNote { .. }
            | ContentBlock::Summary { .. }
            | ContentBlock::Inbox { .. }
            | ContentBlock::Scheduled { .. }
            | ContentBlock::BackgroundReport { .. }
            | ContentBlock::Invocation { .. }
            | ContentBlock::Resource { .. }
            | ContentBlock::Refusal { .. } => {
                block.model_text().map_or(0, |text| estimate_text(&text))
            }
            // Never sent.
            ContentBlock::Unrecognized { .. } => 0,
            ContentBlock::Image { .. } => IMAGE_TOKENS,
            // The readable half only, which is the whole cost under `Signed` and an under-read
            // under `Sealed`: there the text is a summary and the reasoning is the sealed blob
            // beside it, replayed on every later request and billed as the reasoning tokens it
            // decrypts to, a figure its base64 length does not give (measured: 2572 bytes
            // decrypting to ~491 tokens, where this estimator's bytes-per-token would say 643).
            // Counting it would be guesswork about the provider's side, so the gap is deliberate,
            // in the same direction as the tool schemas this already omits. Three of the four
            // callers correct against the provider's reported usage on the next response;
            // `compute_compaction_split` does not, so a reasoning-heavy tail is kept larger than
            // its budget rather than smaller: the safe direction, but not a free one.
            ContentBlock::Thinking { parts, .. } => parts
                .iter()
                .map(|part| estimate_text(&part.text))
                .fold(0, u64::saturating_add),
            // Same shape, same reasoning: opaque encrypted reasoning whose on-wire token cost isn't
            // derivable from `data` length.
            ContentBlock::RedactedThinking { .. } => 0,
            // Tool-call args are serialized JSON on the wire; count the name plus the compact JSON.
            ContentBlock::ToolUse {
                name,
                input,
                unparsed,
                ..
            } => estimate_text(name).saturating_add(estimate_text(
                &crate::conversation::call_arguments_text(input, unparsed.as_ref()),
            )),
            ContentBlock::ToolResult { content, .. } => content
                .iter()
                .map(|item| match item.wire_part() {
                    crate::conversation::ResultPart::Text(text) => estimate_text(&text),
                    crate::conversation::ResultPart::Image(_) => IMAGE_TOKENS,
                    crate::conversation::ResultPart::ToolReference(tool_name) => {
                        estimate_text(tool_name)
                    }
                })
                .fold(0u64, u64::saturating_add),
        };
        total = total.saturating_add(block_tokens);
    }
    total
}

/// Estimate the tokens a set of messages contributes. Used to seed the context gauge when there is
/// no fresh provider reading (post-compaction, or on resume before the first turn). It omits the
/// fixed system-prompt + tool-schema overhead, so it under-reads the true input until the next real
/// response corrects it; acceptable for the transient interim value.
pub(crate) fn estimate_messages(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(estimate_message)
        .fold(0u64, u64::saturating_add)
}

#[cfg(test)]
mod tests;
