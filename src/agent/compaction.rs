//! Compaction and the checkpoint turn that precedes it: what is summarized, where the split falls,
//! and what the model is asked to save first.

use super::*;
use crate::{
    conversation::{
        CompactionRecord, CompactionSource, CompactionTrigger, NudgeKind, THINKING_ONLY_NUDGE,
    },
    session::{
        CompactRequest, SUMMARY_SHAPE, compaction_retained_budget, compaction_tail_budget,
        compaction_verbatim_budget,
    },
    text::quote_lines,
};

/// The heading a compaction's message opens on, above the summary, so the model reads what
/// follows as a summary of turns it no longer sees rather than as the person's words.
const COMPACTION_SUMMARY_PREFIX: &str = "[Conversation summary from session compaction]";
/// The lines that open and close the section of a summary message where compaction copies the
/// messages received as they were written, so the model reads where the quotes begin and end.
const RETAINED_MESSAGES_HEADER: &str = "[Messages received, as written, oldest first]";
/// The line that closes the section [`RETAINED_MESSAGES_HEADER`] opens.
const RETAINED_MESSAGES_END: &str = "[End of messages received]";

/// How many compactions a single turn may honor on the agent's own request.
///
/// Each one costs a summarizer call and, with `[session].compact_checkpoint` on, up to
/// [`CHECKPOINT_MAX_ITERATIONS`] more. A model that asks again in the same turn is answered by the
/// tool and then dropped, not carried forward: it can ask again on a later turn, and meanwhile a
/// confused agent is bounded to one round rather than a loop.
pub(super) const MAX_REQUESTED_COMPACTIONS: u32 = 1;
/// Say what a checkpoint durably wrote, on every path out of a compaction that ran one.
///
/// A compaction that lands names the memories on its boundary and in the `Compacted` event, so
/// every surface says them; one that ends in an interrupt or an error says nothing of them, and
/// the writes are durable the moment they run, so without this line they would leave no trace at
/// any verbosity. A function rather than a line at the end because the report has to leave with
/// the error too, not only with the summary.
///
/// `info!` rather than `warn!`: a lifecycle signpost, not a problem.
pub(super) fn report_checkpoint_memories(memories_written: &[String]) {
    if memories_written.is_empty() {
        return;
    }
    let count = memories_written.len();
    let noun = if count == 1 { "memory" } else { "memories" };
    let names = memories_written.join(", ");
    tracing::info!("checkpoint wrote {count} {noun}: {names}");
}
/// Provider round-trips one checkpoint turn may take before its summary is read off.
///
/// A bound, not a budget: the turn should need one or two (write a memory, then submit). This only
/// stops a model that keeps finding more to save from compacting forever, and a turn that reaches
/// it falls back to the summarizer rather than failing outright.
pub(super) const CHECKPOINT_MAX_ITERATIONS: usize = 8;
/// What a checkpoint turn produced.
pub(super) struct Checkpoint {
    summary: String,
    keep_recent: Option<bool>,
}
/// Appended as a user message so the checkpoint runs under the real system prompt and standing
/// instructions.
pub(super) fn checkpoint_instruction(
    request: &CompactRequest,
    available: &prompt::AvailableTools,
) -> String {
    // The request carries the turn's whole catalog, so what answers here is said outright.
    let names = available
        .names()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut instruction = format!(
        "[Checkpoint]\nEarlier context will be replaced by your summary. Available now: {names}; \
         every other call is refused. Preserve state, without starting new work.\n\n"
    );
    if available.is_available("memory_write") {
        instruction.push_str(
            "Use `memory_write` for durable preferences, constraints, and decisions needed in later \
             sessions; update existing notes rather than duplicating them.\n",
        );
    }
    if available.is_available("scratchpad_write") {
        instruction
            .push_str("Use `scratchpad_write` for working material this task still needs.\n");
    }
    instruction.push_str("Then call `context_replace` once, last, with your summary. ");
    instruction.push_str(SUMMARY_SHAPE);
    if request
        .person_keeps_recent()
        .or(request.keep_recent)
        .is_some_and(|keep| !keep)
    {
        instruction.push_str(
            " Recent rounds will not be kept verbatim; cover what still matters from them.",
        );
    } else {
        instruction.push_str(
            " Recent rounds may be kept verbatim, but the summary must stand on its own.",
        );
    }
    let history = available.history_guidance();
    if !history.is_empty() {
        instruction.push_str(&format!("\n\n{history}"));
    }
    if let Some(extra) = &request.instructions {
        instruction.push_str(&format!("\n\n{FOCUS_HEADER}\n{extra}"));
    }
    instruction
}

/// Introduces a `/compact <instructions>` focus in both summary prompts. Emphasis within the
/// sections, never a license to drop one: what a focus is for is deciding what to say more about.
const FOCUS_HEADER: &str = "Additional focus; every section above still applies:";

/// Split a conversation for compaction into `(to_summarize, to_keep)`. The kept tail is the largest
/// recent suffix whose estimated tokens stay within `keep_budget`, then snapped backward to a
/// boundary that splits no tool_use/tool_result pair: a plain user message, or an assistant message
/// that opens a tool round, whose result then follows it into the tail. The second kind is what
/// lets a compaction inside a turn keep that turn's latest rounds and summarize its earlier ones
/// along with the history; a boundary only at user messages kept a whole turn or none of it. The
/// summary that precedes the tail is a user message, so a tail opening on an assistant message
/// still alternates. If that leaves fewer than `MIN_SUMMARIZE` messages to summarize, the whole
/// conversation is summarized and no tail is kept (a smaller head saves too little to be worth a
/// boundary), except for a trailing user message nobody has answered: that is the request the
/// model is about to answer, and it stays verbatim however short the conversation, or the model
/// answers a summary of it and the user's words are gone from the window.
pub(super) fn compute_compaction_split(
    view: &[Message],
    keep_budget: u64,
) -> (Vec<Message>, Vec<Message>) {
    const MIN_SUMMARIZE: usize = 4;
    if view.len() <= MIN_SUMMARIZE {
        return summarize_all_but_a_trailing_prompt(view);
    }

    // Grow the tail from the end while it fits the budget; always keep at least the last message.
    let mut split = view.len();
    let mut tail_tokens = 0u64;
    while let Some(message) = split.checked_sub(1).and_then(|previous| view.get(previous)) {
        let candidate = tail_tokens.saturating_add(crate::tokens::estimate_message(message));
        if candidate > keep_budget && split < view.len() {
            break;
        }
        tail_tokens = candidate;
        split -= 1;
    }

    // Snap back to a boundary that splits no pair. This only grows the tail, so it never orphans
    // a tool_result.
    while split > 0 {
        let Some(message) = view.get(split) else {
            break;
        };
        if opens_a_boundary(message) {
            break;
        }
        split -= 1;
    }

    if split >= MIN_SUMMARIZE {
        let (head, tail) = view.split_at(split);
        (head.to_vec(), tail.to_vec())
    } else {
        summarize_all_but_a_trailing_prompt(view)
    }
}

/// Take the thinking Claude checks out of a compaction's own copy of the conversation, for a
/// request Claude rejected over a thinking block's signature. Returns whether there was any.
fn remove_claude_thinking(messages: &mut [Message]) -> bool {
    let mut removed = false;
    for message in messages {
        if let Some(without) = message.without_claude_thinking() {
            *message = without;
            removed = true;
        }
    }
    removed
}

/// The section of a summary message that quotes the request a running turn is answering. One
/// definition, so the writer and [`carries_the_request`] cannot disagree about its shape.
fn request_section(words: &str) -> String {
    format!(
        "\n\n[The request this turn is answering, as the user wrote it]\n\n{}",
        quote_request(words)
    )
}

/// Whether a kept message already puts the request in the window: the prompt itself, whose words
/// are its whole text. An earlier summary that quoted it never sits in a kept tail, since every
/// split leaves the view's first message, where a summary sits, in the part it summarizes.
fn carries_the_request(message: &Message, words: &str) -> bool {
    message.role == Role::User && message.text_paragraphs() == words
}

/// The request a mid-turn compaction quotes, cut in the middle when it is longer than what any
/// single tool result may carry inline: a pasted document with the question at either end keeps
/// both ends, and the archive keeps all of it.
fn quote_request(words: &str) -> String {
    let limit = crate::conversation::MAX_INLINE_RESULT_BYTES;
    if words.len() <= limit {
        return words.to_string();
    }
    let head_end = words.floor_char_boundary(limit / 2);
    let tail_start = words.ceil_char_boundary(words.len() - limit / 2);
    format!(
        "{}\n[... {} bytes of the request omitted here; `conversation_read` reaches all of it ...]\n{}",
        &words[..head_end],
        tail_start - head_end,
        &words[tail_start..]
    )
}

/// The messages received during the summarized turns, copied as they were written: the newest that
/// fit `budget`, returned oldest first. `head` is what the summary replaces, so nothing the kept
/// tail carries is copied a second time, and neither is `request`, which [`request_section`]
/// quotes.
///
/// Copied by code rather than asked of the model, because what a person sent is a fact Meka holds,
/// and a summary that restates it is a guess made where the truth was at hand. The loss it guards
/// against is the one the agent cannot notice: a rule left out of a summary is a rule it does not
/// know to search for.
fn retained_messages(head: &[Message], request: Option<&str>, budget: u64) -> Vec<String> {
    let mut selected = Vec::new();
    // Costed as rendered, quoting and frame included, since that is what enters the window, and
    // in the estimate the split spends the tail's share in, so the two halves of one budget add up.
    let mut remaining = budget.saturating_sub(crate::tokens::estimate_text(&retained_section(&[])));
    for message in head.iter().rev() {
        let blocks: Vec<&str> = received_blocks(message)
            .into_iter()
            .filter(|block| request != Some(*block))
            .collect();
        if blocks.is_empty() {
            continue;
        }
        let quoted = quote_lines(&blocks.join("\n\n"));
        let cost = crate::tokens::estimate_text(&quoted);
        if cost <= remaining {
            remaining -= cost;
            selected.push(quoted);
            continue;
        }
        // The one that overflows keeps its head: a rule is stated at the top of a pasted document
        // more often than at its end, and the archive keeps all of it either way. The archive
        // rather than a tool by name, since a worker may lack the tool that reads it.
        let cut_marker = "> [... cut here; the archive holds all of it ...]";
        let room = remaining.saturating_sub(crate::tokens::estimate_text(cut_marker));
        let end = crate::tokens::estimated_prefix_within(&quoted, room);
        // A cut can land just after a quote mark on a blank line; that mark carries nothing.
        let kept = quoted[..end]
            .trim_end_matches(|character: char| character == '>' || character.is_whitespace());
        if !kept.is_empty() {
            selected.push(format!("{kept}\n{cut_marker}"));
        }
        break;
    }
    selected.reverse();
    selected
}

/// What a compaction keeps verbatim after its summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// Nothing: the summary stands in for the whole conversation.
    Nothing,
    /// The largest recent stretch the verbatim budget holds.
    Recent,
}

/// The head to summarize, the tail to keep, and the messages received to copy.
///
/// Two passes rather than one, so the copy's share of the verbatim budget is spent only when there
/// is something to copy: a worker's brief is the request in flight and a one-shot run has one
/// prompt, and cutting their tail for an empty section would keep fewer rounds for nothing. The
/// first split spends the whole budget on the tail; only when that head holds received messages
/// is the tail cut to its share and the copy taken from the wider head.
///
/// `quote_received` is off for a retention compaction: the copy takes the newest messages that
/// fit whatever their date, and its section says the archive holds the rest, both of which the
/// sweep that follows would make untrue.
fn split_and_retain(
    view: &[Message],
    kept: Kept,
    quote_received: bool,
    request: Option<&str>,
    context_window: u64,
) -> (Vec<Message>, Vec<Message>, Vec<String>) {
    let copy_budget = compaction_retained_budget(context_window);
    let retained_from = |head: &[Message]| {
        if quote_received {
            retained_messages(head, request, copy_budget)
        } else {
            Vec::new()
        }
    };
    match kept {
        // Keeping nothing means the summary has to cover everything, tail included. The
        // checkpoint turn may ask for this, having read the whole conversation, and a person's
        // compaction does unless they asked for a tail. The summarizer is handed the head alone
        // and would drop the rest on the floor, so its head widens to the whole conversation.
        Kept::Nothing => {
            let head = view.to_vec();
            let retained = retained_from(&head);
            return (head, Vec::new(), retained);
        }
        Kept::Recent => {}
    }
    let full = compute_compaction_split(view, compaction_verbatim_budget(context_window));
    if !quote_received {
        return (full.0, full.1, Vec::new());
    }
    let retained = retained_messages(&full.0, request, copy_budget);
    if retained.is_empty() {
        return (full.0, full.1, retained);
    }
    let (head, tail) = compute_compaction_split(view, compaction_tail_budget(context_window));
    let retained = retained_messages(&head, request, copy_budget);
    // The cut tail is not always a superset of the full one: a first split that fell under the
    // split's minimum summarized everything but a trailing prompt, and the second can land on a
    // boundary whose head holds no received message at all. The rule is that an empty section
    // costs nothing, so the first split stands then.
    if retained.is_empty() {
        let retained = retained_messages(&full.0, request, copy_budget);
        return (full.0, full.1, retained);
    }
    (head, tail, retained)
}

/// The text blocks of `message` a person sent, or none for an assistant message, a tool-result
/// carrier with no inbox item beside the results, or what Meka wrote in a user message: a note, a
/// nudge, or an earlier compaction's summary, whose own quotes must not be quoted again. An inbox
/// item keeps the header above it, which is what tells the reader it was relayed and by whom;
/// without it a relayed message would read as the operator's own.
fn received_blocks(message: &Message) -> Vec<&str> {
    if message.role != Role::User {
        return Vec::new();
    }
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            ContentBlock::Inbox { text, .. }
            | ContentBlock::Scheduled { text, .. }
            | ContentBlock::Invocation { text, .. }
            | ContentBlock::Resource { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// The section of a summary message that carries [`retained_messages`], each quoted line by line
/// so a message with headings of its own cannot be read as a heading of the summary.
fn retained_section(entries: &[String]) -> String {
    let mut section = format!(
        "\n\n{RETAINED_MESSAGES_HEADER}\nThe most recent that fit, quoted for their wording; the \
         summary above states their standing, and the archive holds the rest.\n"
    );
    for entry in entries {
        section.push('\n');
        section.push_str(entry);
        section.push('\n');
    }
    section.push('\n');
    section.push_str(RETAINED_MESSAGES_END);
    section
}

/// Whether a kept tail may start on `message`: a prompt, a nudge included, since the model has
/// it to answer, or an assistant message that opens a tool round, since its result is the next
/// message and follows it into the tail.
fn opens_a_boundary(message: &Message) -> bool {
    match message.role {
        Role::User => message.is_prompt(),
        Role::Assistant => message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. })),
    }
}

/// The whole conversation as the head, save a trailing unanswered prompt, which is the tail.
///
/// Only a prompt qualifies: a trailing `tool_result` belongs to the `tool_use` before it, and
/// keeping it alone would orphan the pair the snap-back exists to protect.
fn summarize_all_but_a_trailing_prompt(view: &[Message]) -> (Vec<Message>, Vec<Message>) {
    match view.split_last() {
        Some((last, head)) if !head.is_empty() && last.is_prompt() => {
            (head.to_vec(), vec![last.clone()])
        }
        _ => (view.to_vec(), Vec::new()),
    }
}
/// What a compaction did on its way, kept whatever its outcome: the memories its checkpoint wrote,
/// durable the moment they ran, the checkpoint's rounds and the summarizer's replies.
#[derive(Default)]
struct CompactionProgress {
    memories_written: Vec<String>,
    checkpoint: Vec<crate::conversation::RecordedMessage>,
    summarizer: Vec<crate::conversation::RecordedMessage>,
}

/// Cap a checkpoint tool result at the size a normal turn would allow inline.
///
/// A normal turn spills anything larger to the scratchpad
/// ([`crate::tools::scratchpad::persist_oversized_results`]), but that runs in `run_turn` and the
/// checkpoint loop is not a turn. Without a bound here the checkpoint would be the one place in
/// Meka where a tool result enters the conversation at unlimited size, and it would do so at the
/// worst possible moment: the window is near full, which is why compaction is running at all. A
/// single `file_read` could then overflow the request, and the only visible consequence would be a
/// warn line and a silent fall back to the summarizer.
///
/// Truncated rather than spilled, because spilling would create scratchpad entries nobody asked
/// for during an automatic operation, and a checkpoint needs enough of a result to decide what to
/// write down, not all of it.
pub(super) fn bound_checkpoint_result(
    content: Vec<crate::conversation::ToolResultContent>,
) -> Vec<crate::conversation::ToolResultContent> {
    use crate::conversation::ToolResultContent;

    let limit = crate::conversation::MAX_INLINE_RESULT_BYTES;
    content
        .into_iter()
        .map(|item| match item {
            ToolResultContent::Text { text } if text.len() > limit => {
                let end = text.floor_char_boundary(limit);
                ToolResultContent::Text {
                    text: format!(
                        "{}\n... (truncated: this result was too large to carry into a \
                         checkpoint)",
                        &text[..end]
                    ),
                }
            }
            other => other,
        })
        .collect()
}

/// Why `messages` cannot be compacted, when it cannot: what every door that compacts refuses
/// before it announces a compaction, and what the compaction itself refuses.
pub(crate) fn compaction_refusal(messages: &Conversation) -> Option<MekaError> {
    messages
        .is_empty()
        .then(|| MekaError::Config("no messages to compact".to_string()))
}

impl Agent {
    /// Replace the conversation's head with a summary of it, keeping a recent tail verbatim.
    ///
    /// Two strategies produce the summary. The checkpoint turn ([`Self::run_checkpoint_turn`]) is
    /// the agent summarizing itself, which is what lets it persist to memory on the way past;
    /// [`Self::summarize_via_provider`] is a standalone call that knows nothing but the transcript.
    /// Everything after the summary text is chosen is common to both.
    pub(crate) async fn compact_session(
        &self,
        messages: &mut Conversation,
        request: CompactRequest,
        cancellation: CancellationToken,
    ) -> Result<CompactionRecord> {
        self.compact(messages, request, cancellation, None, uuid::Uuid::new_v4())
            .await
    }

    /// [`Self::compact_session`] under an id the caller minted: the HTTP door announces the
    /// checkpoint turn under the id the compaction's own events carry, so a client files them
    /// together.
    ///
    /// A compaction run between turns is a turn of its own under that id, a row with
    /// [`TurnSource::Compaction`](crate::turn::TurnSource::Compaction) that its boundary names and
    /// its spend closes, so the session's turns account for everything it spent. One run inside a
    /// turn is that turn's, and its spend goes on that turn's row.
    pub(crate) async fn compact_session_under(
        &self,
        messages: &mut Conversation,
        request: CompactRequest,
        cancellation: &crate::agent::TurnCancellation,
        id: uuid::Uuid,
    ) -> Result<CompactionRecord> {
        self.compact(
            messages,
            request,
            cancellation.token().clone(),
            Some(cancellation),
            id,
        )
        .await
    }

    /// The compaction both doors run; `stopped_by`, when the caller has one, says why a stop
    /// came, for the row of a compaction that is its own turn.
    async fn compact(
        &self,
        messages: &mut Conversation,
        request: CompactRequest,
        cancellation: CancellationToken,
        stopped_by: Option<&crate::agent::TurnCancellation>,
        id: uuid::Uuid,
    ) -> Result<CompactionRecord> {
        let Some(session_id) = self.cells.session_id.get() else {
            return Err(MekaError::Config(
                "no active session to compact".to_string(),
            ));
        };
        let own_turn = self.current_turn().is_none();
        // The kept tail is written as copies of what memory holds, so a round the store failed to
        // take would be saved here after all, beside the inbox items its failure offered again.
        // Between turns alone: a turn's start has matched the two already, and the one write that
        // can fail ahead of a compaction inside a turn, its prompt's, is one this compaction makes.
        if own_turn {
            self.match_the_store_after_a_failed_save(session_id, messages)
                .await?;
        }
        if let Some(refusal) = compaction_refusal(messages) {
            return Err(refusal);
        }
        // Ahead of the turn it clears, so a run dropped while the row is written leaves none set.
        let _turn_scope = own_turn.then(|| super::turn::TurnScope { agent: self });
        if own_turn {
            self.open_compaction_turn(session_id, id).await;
        }
        let outcome = self
            .compact_announced(session_id, messages, request, cancellation, id)
            .await;
        // Every position a reload left known accepted up to is gone with the old shape.
        if outcome.is_ok() {
            let mut from = crate::sync::lock(&self.unaccepted_from);
            if from.is_some() {
                *from = Some(SUSPECT_FLOOR_AFTER_REWRITE);
            }
        }
        if own_turn {
            let reason = stopped_by.and_then(crate::agent::TurnCancellation::reason);
            self.close_compaction_turn(session_id, id, &outcome, reason)
                .await;
        }
        outcome
    }

    /// Open the row of a compaction run between turns, and make it the turn every row written
    /// until it ends names. Best-effort like every turn's row: one that could not be written costs
    /// the compaction its bookkeeping, not its run.
    async fn open_compaction_turn(&self, session_id: Uuid, id: uuid::Uuid) {
        *crate::sync::lock(&self.current_turn) = Some(id);
        *crate::sync::lock(&self.compaction_spend) = crate::stats::TokenUsage::default();
        if let Err(error) = self
            .store
            .turn_store()
            .open_turn(
                session_id,
                id,
                crate::turn::TurnSource::Compaction,
                self.cells.permission.get(),
                &self.store.clock().now().to_rfc3339(),
            )
            .await
        {
            tracing::warn!("failed to record the compaction's turn: {error}");
        }
    }

    /// Close the row [`Self::open_compaction_turn`] opened with how the compaction ended and what
    /// it spent, and say the spend as a turn that finished says its own.
    async fn close_compaction_turn(
        &self,
        session_id: Uuid,
        id: uuid::Uuid,
        outcome: &Result<CompactionRecord>,
        reason: Option<crate::turn::CancelReason>,
    ) {
        let spent = std::mem::take(&mut *crate::sync::lock(&self.compaction_spend));
        // As a turn's end persists them, so a resume's `/status` still counts what this spent.
        if !spent.is_empty()
            && self.role.is_root()
            && let Err(error) = self
                .store
                .save_session_stats(session_id, &self.session_stats.snapshot())
                .await
        {
            tracing::warn!("failed to persist session stats: {error}");
        }
        let usage = crate::turn::TurnUsage::from(&spent);
        let ending = match outcome {
            Ok(record) => crate::turn::TurnEnding::succeeded(record.last_stop(), usage),
            // A stop with no reason given is one asked for, as a turn's is.
            Err(MekaError::Interrupted) => crate::turn::TurnEnding::canceled(
                usage,
                reason.unwrap_or(crate::turn::CancelReason::Client),
            ),
            Err(error) => crate::turn::TurnEnding::failed(error, usage),
        }
        .served_by(self.serving_fallback());
        if let Err(error) = self.store.turn_store().close_turn(id, &ending).await {
            tracing::warn!("failed to record the compaction turn's ending: {error}");
        }
        if outcome.is_ok() {
            self.cells
                .frontend
                .emit(FrontendEvent::TokenUsage(spent))
                .await;
        }
    }

    /// Count what a compaction's call spent: in the session's totals, which take it without a
    /// turn, and toward the row of the turn it runs in.
    fn record_compaction_spend(&self, usage: &crate::stats::TokenUsage) {
        self.session_stats.record_untracked_tokens(usage);
        crate::sync::lock(&self.compaction_spend).add(usage);
    }

    /// The compaction itself, opened and closed on the frontend under `id`.
    async fn compact_announced(
        &self,
        session_id: Uuid,
        messages: &mut Conversation,
        request: CompactRequest,
        cancellation: CancellationToken,
        id: uuid::Uuid,
    ) -> Result<CompactionRecord> {
        // Opened on the frontend before any request is made, since the checkpoint turn is up to
        // eight round trips long and a client with a compaction entry shows it running; whichever
        // way this ends, the event that closes it names the same id.
        let id = id.to_string();
        let trigger = request.trigger;
        self.cells
            .frontend
            .emit(FrontendEvent::CompactionStarted {
                id: id.clone(),
                trigger,
            })
            .await;
        let mut progress = CompactionProgress::default();
        match self
            .replace_with_summary(
                session_id,
                messages,
                request,
                cancellation,
                &id,
                &mut progress,
            )
            .await
        {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                let interrupted = matches!(error, MekaError::Interrupted);
                let recorded = crate::error::RecordedFailure::of(&error);
                // On record whatever it did: its rounds ran and the memories they wrote stay
                // written. Not in the view, which it leaves as it was.
                let failure = crate::conversation::FailedCompaction {
                    trigger,
                    memories_written: progress.memories_written,
                    checkpoint: progress.checkpoint,
                    summarizer: progress.summarizer,
                    error: (!interrupted).then(|| recorded.clone()),
                };
                if let Err(save_error) = self
                    .save_event(
                        session_id,
                        &crate::conversation::Event::CompactionFailed(failure),
                    )
                    .await
                {
                    tracing::warn!("failed to record the compaction that failed: {save_error}");
                }
                self.cells
                    .frontend
                    .emit(FrontendEvent::CompactionFailed {
                        id,
                        trigger,
                        error: recorded,
                        interrupted,
                    })
                    .await;
                Err(error)
            }
        }
    }

    /// [`Self::compact_session`] past its opening: everything from the checkpoint turn to the
    /// persisted boundary, announced on the frontend under `compaction_id`.
    async fn replace_with_summary(
        &self,
        session_id: Uuid,
        messages: &mut Conversation,
        request: CompactRequest,
        cancellation: CancellationToken,
        compaction_id: &str,
        // Owned by the caller rather than returned, because a `memory_write` is durable the moment
        // it runs and the compaction can still fail or be canceled afterwards; returned by value
        // it would be dropped on exactly those paths, and the record would not say what was done.
        progress: &mut CompactionProgress,
    ) -> Result<CompactionRecord> {
        let compaction_kind = crate::provider::CompactionKind::from(request.trigger);
        // The checkpoint's own reads reserve on the session's gauge, and nothing they return enters
        // the conversation, so the charge is put back whatever the checkpoint's outcome; a failure
        // below would otherwise leave it counting against the next turn's headroom until the next
        // measurement.
        let reserved_before_checkpoint = self
            .cells
            .context_reserved
            .load(std::sync::atomic::Ordering::Relaxed);
        let checkpoint = if request.trigger == CompactionTrigger::Emergency
            || !self.options.compact_checkpoint
        {
            None
        } else {
            match self
                .run_checkpoint_turn(
                    session_id,
                    &request,
                    messages,
                    cancellation.clone(),
                    compaction_id,
                    &mut progress.memories_written,
                    &mut progress.checkpoint,
                )
                .await
            {
                Ok(result) => result,
                // Never fatal. Compaction is what keeps a session alive, and the summarizer
                // below can always do the job, so a checkpoint that fails costs fidelity and
                // nothing else.
                Err(error) => {
                    tracing::warn!("checkpoint turn failed; summarizing instead: {error}");
                    None
                }
            }
        };
        self.cells.context_reserved.store(
            reserved_before_checkpoint,
            std::sync::atomic::Ordering::Relaxed,
        );

        let keep_recent = match (request.person_keeps_recent(), &checkpoint) {
            // A person who asked for the compaction decided what is kept, whatever the checkpoint
            // answered and whether one ran: the record holds every turn the summary stands in for.
            (Some(keep), _) => keep,
            // `context_replace` decided last and knew most, having just read the conversation, so
            // its answer outranks the one the caller guessed at.
            (None, Some(checkpoint)) => checkpoint
                .keep_recent
                .or(request.keep_recent)
                .unwrap_or(true),
            // A `keep_recent: false` is a bet that the checkpoint captured everything worth
            // keeping, usually into memory. With no checkpoint the bet was never placed: nothing
            // was saved, and the summarizer works from a copy with every long block truncated.
            // Honoring the request here would discard the verbatim tail *and* summarize the rest
            // from an excerpt, compounding a failure into real data loss. Keep the tail instead.
            (None, None) => true,
        };

        // A trailing user message is one nobody has answered yet. `CompactionTrigger::Proactive`
        // fires after `run_turn` appends this turn's prompt and before the first request is
        // sent, so honoring `keep_recent: false` there would delete the request the model
        // is about to answer and have it answer the summary instead.
        //
        // Phrased as a property of the conversation rather than a check on the origin, so a future
        // call site cannot reintroduce it by picking a different one.
        let unanswered = messages
            .as_slice()
            .last()
            .is_some_and(|last| last.is_prompt());
        let kept = match request.person_keeps_recent() {
            // A person who asked for no tail starts the next stretch from the summary alone, which
            // is what lets a switch after it send the new provider none of what the old one
            // returned. No turn is in flight when a person compacts, so a trailing prompt is one a
            // failed or canceled turn left, and the summary covers it with the rest.
            Some(false) => Kept::Nothing,
            // A retention compaction exists so the sweep after it can take the turns the summary
            // stands in for. A tail kept verbatim is re-appended under this turn's id and dated
            // today, which would carry the oldest rounds past the window for one more cycle, so
            // none is kept, whatever the checkpoint answered; the split still quotes an
            // unanswered prompt.
            _ if request.trigger == CompactionTrigger::Retention => Kept::Nothing,
            _ if keep_recent || unanswered => Kept::Recent,
            _ => Kept::Nothing,
        };

        // Split into a head to summarize and a recent tail to keep verbatim, and copy the
        // messages received from the head alone: the tail is carried as it is, so a message there
        // is not copied a second time. The tail is the largest recent suffix that fits a token
        // budget (~10% of the window, capped), snapped back to a clean user boundary so
        // tool_use/tool_result pairs are never orphaned. Taken here, before the summarizer
        // consumes the head.
        let (to_summarize, to_keep, retained) = split_and_retain(
            messages.as_slice(),
            kept,
            request.trigger != CompactionTrigger::Retention,
            request.request_in_flight.as_deref(),
            self.context_window(),
        );
        // The list the boundary carries: as it stood before the kept tail. The replay that
        // recovers the list starts from the boundary and applies the tail's calls after it, so a
        // boundary holding the live list, which those calls already built, would have them
        // applied twice. Taken here, before the summarizer consumes the head.
        let checklist_snapshot = {
            let (baseline, _) = messages.checklist_baseline();
            crate::tools::checklist::replay_checklist_over(baseline, &to_summarize)
        };

        // The first of the places a fired token ends an automatic compaction; the summarizer's
        // call ends on one that fires during it, and the check after the summary is built catches
        // an interrupt that lands later. This one is for a token fired before or during the
        // checkpoint, which answers it with `Ok(None)` and would otherwise send the conversation
        // to the summarizer; past it, the token the summarizer's request goes out under has not
        // fired. Same exception for `Manual`, and for the same reason: `/compact` is itself the
        // thing asked for, so an interrupt there ends the checkpoint and falls back rather than
        // abandoning the request.
        if request.trigger != CompactionTrigger::Manual && cancellation.is_cancelled() {
            report_checkpoint_memories(&progress.memories_written);
            return Err(MekaError::Interrupted);
        }

        // `memories_written` is deliberately *not* re-read from the checkpoint here: the
        // accumulator above holds what actually ran, including on the fallback path where the
        // checkpoint half-completed and then failed.
        let (summary_text, source) = match checkpoint {
            Some(checkpoint) => (checkpoint.summary, CompactionSource::Checkpoint),
            None => (
                // Reported however the summary ends, as the checks around the checkpoint report
                // it: the memories the checkpoint wrote are durable, and this is their one trace.
                self.summarize_via_provider(
                    &request,
                    to_summarize,
                    &cancellation,
                    &mut progress.summarizer,
                )
                .await
                .inspect_err(|_| report_checkpoint_memories(&progress.memories_written))?,
                CompactionSource::Summarizer,
            ),
        };

        // Read once, so the world state's gates, the block and the guidance after it speak of
        // the same level.
        let permission = self.cells.permission.get();
        let world = self.read_world_snapshot(session_id, permission).await;
        let post_context = self
            .build_post_compact_context(session_id, &world, permission)
            .await;
        // The summary shows the list as it stands, from the cell; the boundary above carries it
        // as it stood before the tail.
        let live_checklist = self.cells.checklist.get();
        let reported =
            crate::tools::checklist::reported_tasks(&self.store, session_id, &live_checklist).await;

        let mut context_message = format!("{COMPACTION_SUMMARY_PREFIX}\n\n{}", summary_text.trim());
        // Before the request section, so the message reads in the order things happened: what was
        // received and handled, then the request still being answered.
        if !retained.is_empty() {
            context_message.push_str(&retained_section(&retained));
        }
        // The request the running turn is answering, when the split took it into the head: quoted
        // as the user wrote it, for the reason the split keeps a trailing prompt verbatim. A turn
        // that carries on against a paraphrase of its own task drifts from it, and the live case
        // was an agent spending rounds in the archive recovering the wording its own summary had
        // garbled. A tail that holds the prompt, or an earlier summary's quote of it, needs no
        // second copy; judged by the words themselves, since a kept tail can also open on a plain
        // user message that is neither, such as a nudge.
        if let Some(words) = request.request_in_flight.as_deref().filter(|words| {
            !to_keep
                .iter()
                .any(|message| carries_the_request(message, words))
        }) {
            context_message.push_str(&request_section(words));
        }
        // The open list, verbatim rather than through the summarizer, which paraphrases and can
        // drop an item. The one time the model is shown the list unasked: compaction is the one
        // event that takes the echoed list out of view in the middle of work, and the next time
        // it would see the list otherwise is when it tries to stop.
        if !live_checklist.items.is_empty() {
            context_message.push_str(&format!(
                "\n\n[Checklist]\n\n{}",
                crate::checklist::format_checklist(&live_checklist, &reported).trim_end()
            ));
        }
        if !post_context.is_empty() {
            context_message.push_str(&format!("\n\n[Post-compaction context]\n\n{post_context}"));
        }
        // Behavioral directive (always last, most salient): pick the work back up rather than
        // narrate the summary. Without it, the turn after an auto-compaction tends to open with
        // "Based on the summary, I'll continue..." preambles that waste output and add nothing.
        // The kept rounds, when there are any, come right after this message, and the sentence
        // that says so keeps the model from reading its own first kept call as an answer to the
        // summary.
        context_message.push_str(
            "\n\n[Continue the work directly from the summary above. Do not acknowledge or recap \
             this summary; resume as if the conversation had not been interrupted.",
        );
        if !retained.is_empty() {
            context_message.push_str(
                " The messages quoted above are there for their wording; the summary states which \
                 of them are still open.",
            );
        }
        if !to_keep.is_empty() {
            context_message.push_str(
                " Your most recent rounds follow, kept as they were. The post-compaction context \
                 is current and supersedes context blocks in those retained rounds.",
            );
        }
        context_message.push(']');

        // Snapshot the deferred-tool active set before compaction so the `CompactBoundary` event
        // carries it forward; otherwise tools the model loaded pre-compaction would silently drop
        // out of the active set on the next turn.
        //
        // Read from the events, like the per-turn active set, and not from the materialized slice:
        // a slice scan sees only `tool_load` exchanges still standing in the current view, and
        // `DegradeTier::ToolExchanges` empties a refused call in place while a previous compaction
        // replaces everything before it with a summary that names nothing. A short snapshot would
        // be made permanent by `prune_compacted_events`.
        //
        // Recorded as an appending wire reads the log whatever this profile's wire does: a reader
        // on a declaring wire forgets the snapshot at the boundary anyway, and a session moved
        // onto an appending profile later needs every load the log knows.
        let loaded_tools_snapshot: std::collections::BTreeSet<String> =
            crate::tools::load_tool::extract_loaded_tool_names_from_events(
                messages.events(),
                crate::provider::DeferredToolDelivery::Appended,
            )
            .into_iter()
            .collect();

        // The last point before the window is destroyed, and the one that catches an interrupt
        // arriving once the summary is written, past the checks before it and the summarizer's
        // own call: without it a stop that lands as the summary message is built still replaces
        // the conversation.
        //
        // Every origin but `Manual`: a compaction the turn asked for is incidental to work the user
        // has just stopped, whereas `/compact` is itself the thing asked for, so an interrupt there
        // ends the checkpoint and falls back to the summarizer rather than abandoning the request.
        //
        // Memories the checkpoint already wrote stay written; they are durable the moment they run
        // and are not this call's to undo.
        if request.trigger != CompactionTrigger::Manual && cancellation.is_cancelled() {
            // Reported before returning for the same reason the success path reports it: a
            // checkpoint that wrote memories and then hit the interrupt has left durable,
            // instance-scoped notes on disk, and every automatic path discards the outcome. The
            // `info!` below is unreachable from here, so without this the writes leave no trace at
            // any verbosity.
            report_checkpoint_memories(&progress.memories_written);
            return Err(MekaError::Interrupted);
        }

        let summary_user_message = Message {
            role: Role::User,
            content: vec![ContentBlock::Summary {
                text: context_message,
            }],
            provider_fields: None,
        };
        let record = CompactionRecord {
            trigger: request.trigger,
            source,
            memories_written: progress.memories_written.clone(),
            // A prompt nobody answered yet is kept as the request, not as a recent turn.
            kept_recent: to_keep.len() > usize::from(unanswered),
            person_keeps_recent: request.person_keeps_recent(),
            written_summary: summary_text,
            checkpoint: std::mem::take(&mut progress.checkpoint),
            summarizer: std::mem::take(&mut progress.summarizer),
        };
        messages.replace_for_compaction(
            summary_user_message,
            to_keep.clone(),
            loaded_tools_snapshot,
            checklist_snapshot,
            record.clone(),
        );

        // Persist the new compaction-boundary event and the re-appended tail. Pre-compaction rows
        // stay in the DB unchanged: the log on disk grows append-only until the turn sweep of
        // `[session].turn_retention` takes what a boundary has superseded.
        let boundary_event = messages
            .events()
            .iter()
            .rev()
            .find(|e| matches!(e, crate::conversation::Event::CompactBoundary { .. }))
            .cloned()
            .ok_or_else(|| {
                MekaError::Internal(
                    "compact boundary missing after replace_for_compaction".to_string(),
                )
            })?;
        // One transaction, for the reason `save_events_atomic` exists: a boundary that commits and
        // a tail write that then fails leaves the database holding a valid boundary with a
        // truncated tail, which puts those messages permanently outside the materialized view of
        // every future load.
        if let Err(error) = self
            .store
            .save_compaction(session_id, &boundary_event, &to_keep, self.current_turn())
            .await
        {
            // Put the conversation back: the rewrite above already happened in memory, so without
            // this the caller is told the compaction failed while the model goes on reasoning from
            // a summary the database has never heard of. `POST /rewind` guards the same hazard
            // with `pop_repair`. The rounds go back to `progress`, where the failure's record
            // reads them.
            messages.pop_compaction();
            progress.checkpoint = record.checkpoint;
            progress.summarizer = record.summarizer;
            return Err(error);
        }

        // Pre-boundary events are now fully superseded and already persisted; drop them so the
        // in-memory log doesn't grow unbounded across repeated compactions.
        messages.prune_compacted_events();

        // The conversation was rewritten under the agent: every marker indexed by its old shape
        // goes, here rather than at the call sites so `/compact` and both auto-compact paths are
        // covered by construction. Since `context_compact` began draining mid-turn this also
        // forgets reads the *current* turn made, so a `file_edit` after a compaction it asked for
        // is refused until the file is read again. Kept deliberately: whether the read survived
        // depends on where the kept tail was cut, and re-reading costs a call where trusting a
        // read that fell out of the window costs a blind edit.
        //
        // The reset forgets what an earlier compaction armed, which this one carries forward when
        // no response has come since, so it is taken first.
        let response_before_compaction = self.take_response_before_compaction();
        self.reset_conversation_markers(messages).await;

        // Publish only after persistence, so a failed compaction cannot suppress a later update
        // about facts it never delivered. The continuing loop already has the full picture.
        *self.last_rendered_world.write().await = Some(world);

        report_checkpoint_memories(&progress.memories_written);

        // One more generation of remove from the original turns. Left alone when the count has not
        // been read yet, so the lazy seed below still picks up the true figure including this one.
        let generation = self
            .compaction_generation
            .load(std::sync::atomic::Ordering::Relaxed);
        if generation != GENERATION_UNKNOWN {
            self.compaction_generation.store(
                generation.saturating_add(1),
                std::sync::atomic::Ordering::Relaxed,
            );
        }

        // Announced after everything is persisted and the counters are settled, so a frontend
        // acting on it (an SSE client reading the context again) cannot observe a half-applied
        // compaction. Every trigger reaches here, including the automatic ones nobody asked for,
        // which are exactly the ones a remote client would otherwise never learn about.
        // Read back rather than reusing the counter above: when the cache was `GENERATION_UNKNOWN`
        // the bump was skipped, and only this call goes to the database for the true figure, which
        // now includes the boundary just saved.
        let reported_generation = self.compaction_generation(session_id).await;
        self.cells
            .frontend
            .emit(FrontendEvent::Compacted {
                id: compaction_id.to_string(),
                record: record.clone(),
                generation: reported_generation,
            })
            .await;
        if self.role.is_root() {
            *crate::sync::lock(&self.context_compacted) = Some(compaction_kind);
        }
        self.arm_response_before_compaction(response_before_compaction);

        Ok(record)
    }

    /// Who a compaction's requests are for. Claude Code's compaction names the request and the
    /// response it follows, as a turn's request does, and the kind of compaction it is, and
    /// nothing about the prompt: its summary request is the last user message the header reads,
    /// and that one carries no prompt id, origin or position.
    ///
    /// The two ids ride in copies of the conversation's slots rather than the slots themselves. A
    /// compaction is a side query, not a message of the conversation, so what it is answered with
    /// must not become the conversation's previous request or message: the turn after it names
    /// the response the kept tail still ends on, or nothing, which `replace_with_summary` settles.
    fn compaction_attribution(&self, request: &CompactRequest) -> crate::provider::Attribution {
        let copy_of = |slot: &Arc<std::sync::Mutex<Option<String>>>| {
            Some(Arc::new(std::sync::Mutex::new(
                crate::sync::lock(slot).clone(),
            )))
        };
        crate::provider::Attribution {
            worker: self.worker_identity(),
            previous_request: copy_of(&self.previous_request),
            previous_message: copy_of(&self.previous_message),
            session_id: self.cells.session_id.get(),
            root_session_id: self.root_session_id(),
            compaction: Some(crate::provider::CompactionKind::from(request.trigger)),
            tools_used: self.session_stats.tools_used(),
            ..Default::default()
        }
    }

    /// Let the agent summarize itself, saving anything durable on the way past.
    ///
    /// Returns `None` when the turn ended without calling `context_replace`, which is the caller's
    /// cue to fall back to [`Self::summarize_via_provider`].
    ///
    /// Three things make this better than the standalone summarizer, and all three come from it
    /// being an ordinary turn rather than a special one:
    ///
    /// - It runs on the agent's *real* system prompt, so its persona, user instructions and memory
    ///   index are all present. The checkpoint instruction rides an appended user message rather
    ///   than replacing that prompt.
    /// - It has tools, so the moment information is about to be destroyed is finally a moment the
    ///   agent can act in. `memory_write` is the point of the exercise.
    /// - It sees the conversation as the turn sends it, images included, so it judges what actually
    ///   happened rather than a head-and-tail excerpt of it.
    /// - It carries the turn's own tool list, so the request shares the turn's cached prefix and
    ///   the summary costs a cache read of the conversation rather than a rewrite of it. What it
    ///   may call is narrower than what it carries, and the rest is refused at dispatch.
    ///
    /// Cancelable through the caller's token. A bare `CancellationToken::new()` here would be a
    /// token with no signal source, and the checkpoint is the longest thing compaction does: up to
    /// `CHECKPOINT_MAX_ITERATIONS` full-conversation calls, plus a prompt, with approvals on, that
    /// blocks until a human answers.
    #[allow(
        clippy::too_many_arguments,
        reason = "each is a fact the checkpoint runs under, or a buffer its caller keeps"
    )]
    pub(super) async fn run_checkpoint_turn(
        &self,
        // The session the compaction is for, whose scratchpad a call's output is saved to.
        session_id: Uuid,
        request: &CompactRequest,
        messages: &Conversation,
        cancellation: CancellationToken,
        // The compaction the checkpoint is for, which names each call a frontend is shown.
        compaction_id: &str,
        // Accumulated in the caller's buffer rather than returned, so a checkpoint that writes a
        // memory and *then* fails or is canceled still reports what landed on disk.
        memories_written: &mut Vec<String>,
        // Accumulated the same way, so the rounds a checkpoint ran before it failed are shown
        // with the compaction the summarizer then completed.
        rounds: &mut Vec<crate::conversation::RecordedMessage>,
    ) -> Result<Option<Checkpoint>> {
        let attribution = self.compaction_attribution(request);
        // The request carries what the turn's own builder sends from the same loaded set, so its
        // prefix is the turn's and the prompt cache holds. The checkpoint's allow-list is narrower
        // and is enforced at dispatch, through `admitted`.
        let rebuild = || self.request_tools(messages.events()).1;
        let admitted: std::collections::HashMap<String, Arc<dyn crate::tools::Tool>> = self
            .tool_registry
            .checkpoint_tools(
                self.cells.permission.get(),
                self.cells.permission.approvals(),
            )
            .into_iter()
            .map(|tool| (tool.definition().name, tool))
            .collect();
        let armed = self.tool_registry.arm_checkpoint();

        let system_prompt = match &self.options.system_prompt_override {
            Some(prompt) => prompt.clone(),
            None => prompt::build_system_prompt(self.system_prompt_inputs()),
        };

        let mut checkpoint_messages: Vec<Message> = messages.as_slice().to_vec();

        // Deliver the instruction as a trailing text block on an existing user message when the
        // conversation already ends with one, and only otherwise as a message of its own.
        //
        // `CompactionTrigger::Proactive` is why: it fires after this turn's user message is
        // appended, so blindly pushing would produce two consecutive user turns. The
        // Messages API merges those into one today; a provider that did not would reject
        // the request near-silently, because `compact_session` falls back to the
        // summarizer, and the instruction reads as part of the message it follows either
        // way.
        let available = prompt::AvailableTools::new(admitted.keys().cloned());
        let instruction = checkpoint_instruction(request, &available);
        match checkpoint_messages.last_mut() {
            Some(last) if last.role == Role::User => {
                last.content.push(ContentBlock::Text {
                    text: instruction,
                    provider_fields: None,
                });
            }
            _ => checkpoint_messages.push(Message::user(instruction)),
        }

        let mut thinking_removed = false;
        let mut place = 0;
        for _ in 0..CHECKPOINT_MAX_ITERATIONS {
            // Checked per round as well as inside the tools, so an interrupt ends the checkpoint at
            // the next boundary instead of running out the whole iteration budget. Returning `None`
            // hands the caller to the summarizer, which is the right outcome: the user asked for
            // this to stop, not for the compaction to fail the turn.
            if cancellation.is_cancelled() {
                tracing::warn!("checkpoint turn interrupted; summarizing instead");
                return Ok(None);
            }
            // Read per round, so a round after a fallback carries what the serving wire does.
            let (loaded, active) = self.request_tools(messages.events());
            let completed = loop {
                match self
                    .complete_with_retry(
                        "the checkpoint's provider call",
                        CompletionRequest::new(
                            &system_prompt,
                            &checkpoint_messages,
                            &active.definitions,
                        )
                        .declaring(&active.deferred_definitions)
                        .attributed(crate::provider::Attribution {
                            tools_used: self.session_stats.tools_used(),
                            ..attribution.clone()
                        }),
                        Some(&rebuild),
                        &cancellation,
                        &cancellation,
                    )
                    .await
                {
                    Ok(completed) => break completed,
                    // A stop that landed on the reply itself rather than between rounds: the same
                    // outcome as the check above, for the same reason.
                    Err(MekaError::Interrupted) => {
                        tracing::warn!("checkpoint turn interrupted; summarizing instead");
                        return Ok(None);
                    }
                    // Answered as the turn answers it, on this copy: the summarizer the caller
                    // falls back to writes no memory and reads truncated text, so a rejection the
                    // copy without its thinking would take costs more than the thinking.
                    Err(error)
                        if error.rejects_thinking_signature()
                            && !thinking_removed
                            && remove_claude_thinking(&mut checkpoint_messages) =>
                    {
                        thinking_removed = true;
                        tracing::warn!(
                            "provider rejected a thinking block's signature; continuing the \
                             checkpoint without the thinking"
                        );
                    }
                    Err(error) => return Err(error),
                }
            };
            let crate::provider::Completion {
                message: assistant_message,
                stop,
                model,
                usage,
                response_fields,
                notices,
            } = completed;
            tracing::debug!(
                "checkpoint round usage: input={input} cache_creation={cache_creation} \
                 cache_read={cache_read} output={output}",
                input = usage.input_tokens,
                cache_creation = usage.cache_creation_input_tokens,
                cache_read = usage.cache_read_input_tokens,
                output = usage.output_tokens
            );
            self.record_compaction_spend(&usage);
            for notice in notices {
                self.forward_notice(notice).await;
            }
            rounds.push(crate::conversation::RecordedMessage {
                message: assistant_message.clone(),
                reply: Some(self.reply_record(Some(stop), None, model, &usage, response_fields)),
            });

            type CheckpointCall = (
                String,
                String,
                serde_json::Value,
                Option<crate::conversation::UnparsedArguments>,
            );
            let tool_uses: Vec<CheckpointCall> = assistant_message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse {
                        id,
                        name,
                        input,
                        unparsed,
                        ..
                    } => Some((id.clone(), name.clone(), input.clone(), unparsed.clone())),
                    _ => None,
                })
                .collect();
            if tool_uses.is_empty() {
                break;
            }

            checkpoint_messages.push(assistant_message);
            let mut results = Vec::with_capacity(tool_uses.len());
            for (tool_use_id, name, input, unparsed) in tool_uses {
                // The call that hands the summary in is the compaction's own: it comes through a
                // door of its own, is shown under no id, and what it is answered with is neither
                // told to a frontend nor put aside.
                let hands_in_the_summary = name == "context_replace";
                // The id a frontend shows the call under, counted over the calls it shows.
                let shown_as = if hands_in_the_summary {
                    tool_use_id.clone()
                } else {
                    place += 1;
                    crate::frontend::checkpoint_call_id(compaction_id, place)
                };
                let output = match admitted.get(&name) {
                    // Approvals put a call above the level to the user, and a checkpoint's writes
                    // are actions: `memory_write` overwrites an existing note in place, durably and
                    // instance-wide. Dispatching straight to `run_tool` would make the checkpoint
                    // the one place that silently ignores the level, and invisibly, since the loop
                    // emits no tool-call indicators either. The doors are dispatch's own, through
                    // `run_admitted_call`, so the approvals switch is honored here too; the level
                    // is read there, at each call, since the checkpoint is up to eight round trips
                    // long and a user who cycles the permission during it means the next call.
                    // `context_replace` comes through its own door, for the reason it bypasses the
                    // permission filter in `checkpoint_tools`.
                    Some(tool) => {
                        let door = if hands_in_the_summary {
                            super::dispatch::CallDoor::CheckpointSubmission
                        } else {
                            super::dispatch::CallDoor::Checkpoint
                        };
                        self.run_admitted_call(
                            tool,
                            super::dispatch::ResolvedCall {
                                tool_call_id: &shown_as,
                                name: &name,
                                input: &input,
                                unparsed: unparsed.as_ref(),
                            },
                            &loaded,
                            &attribution,
                            cancellation.clone(),
                            door,
                        )
                        .await
                    }
                    // Names the constraint rather than reporting the tool as missing, which would
                    // read as "Meka has no such tool" and invite the model to look for a synonym.
                    None => crate::tools::ToolOutput::text(
                        format!(
                            "'{name}' is not available during a checkpoint. A checkpoint can save what \
                             already happened, not do more work. Save what must last, then call \
                             `context_replace`."
                        ),
                        true,
                    ),
                };
                // Observed, never self-reported: a derived list cannot disagree with what landed on
                // disk. Only successful writes count.
                if (name == "memory_write" || name == "memory_edit")
                    && !output.is_error
                    && let Some(memory) = input.get("name").and_then(serde_json::Value::as_str)
                    && !memories_written.iter().any(|written| written == memory)
                {
                    memories_written.push(memory.to_string());
                }
                let display = self.result_display(&name, &output).await;
                // Saved where the call named, as a round's call's output is: the request offers the
                // parameter, and the checkpoint is where material is put aside to outlast the
                // window it replaces. Ahead of the bound, which is for what stays inline, so the
                // entry holds the output whole.
                let mut content = output.content;
                if output.is_output
                    && let Some(entry) = crate::tools::scratchpad::requested_entry(&input)
                    && let Err(error) = crate::tools::scratchpad::save_to_named_entry(
                        &self.store,
                        session_id,
                        &self.tool_registry.inherited_scratchpad_names(),
                        entry,
                        &mut content,
                    )
                    .await
                {
                    tracing::warn!(
                        "failed to save a checkpoint call's output to the scratchpad: {error}"
                    );
                }
                let content = bound_checkpoint_result(content);
                if !hands_in_the_summary {
                    self.cells
                        .frontend
                        .emit(FrontendEvent::CheckpointCallCompleted {
                            id: shown_as,
                            name: name.clone(),
                            input,
                            content: content.clone(),
                            is_error: output.is_error,
                            display: display.clone(),
                        })
                        .await;
                }
                results.push(ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error: output.is_error,
                    display,
                });
            }
            let results = Message {
                role: Role::User,
                content: results,
                provider_fields: None,
            };
            rounds.push(crate::conversation::RecordedMessage::unrecorded(
                results.clone(),
            ));
            checkpoint_messages.push(results);

            if armed.is_submitted() {
                break;
            }
        }

        let submission = armed.finish();

        // The tool was called, or the summarizer writes the summary. There is deliberately no
        // rung in between that takes the turn's closing text: `Provider::complete` carries no
        // `tool_choice`, so a model can end the turn on prose, but that prose is as often an
        // answer to the conversation or a sentence cut off at the iteration cap as it is a
        // summary, and nothing here can tell which. The summarizer always can.
        if let Some(submission) = submission {
            return Ok(Some(Checkpoint {
                summary: submission.summary,
                keep_recent: submission.keep_recent,
            }));
        }

        tracing::warn!(
            "checkpoint turn ended without calling context_replace; summarizing instead"
        );
        Ok(None)
    }

    /// Summarize `to_summarize` in a standalone call that carries no tools and none of the
    /// agent's own identity, asked once more when its answer holds no text.
    ///
    /// This is the original compaction mechanism, kept for the two cases the checkpoint turn cannot
    /// serve: [`CompactionTrigger::Emergency`], where the provider has already rejected a request
    /// this size, and any checkpoint that fails or comes back empty. Both want the same thing,
    /// a call deliberately smaller than the conversation, which is what stripping images and
    /// truncating long blocks buys.
    pub(super) async fn summarize_via_provider(
        &self,
        request: &CompactRequest,
        to_summarize: Vec<Message>,
        // The caller's: it ends the wait between attempts, for the same reason the checkpoint's
        // rounds are interruptible, and the call itself unless a person asked for the compaction.
        cancellation: &CancellationToken,
        // Each reply as returned, with what its provider said about it, kept by the caller
        // whatever the summary's outcome.
        replies: &mut Vec<crate::conversation::RecordedMessage>,
    ) -> Result<String> {
        let mut system_prompt = format!(
            "Summarize this conversation for the agent continuing the work. Write in second person. \
             {SUMMARY_SHAPE}"
        );
        if let Some(instructions) = &request.instructions {
            system_prompt.push_str(&format!("\n\n{FOCUS_HEADER}\n{instructions}"));
        }

        // Clone and preprocess messages for the summarizer: strip images and truncate large text
        // blocks to avoid overwhelming the summary call.
        let mut compact_messages = to_summarize;
        for message in &mut compact_messages {
            strip_images_and_truncate(&mut message.content);
        }

        // Append a user message so the conversation ends with a user turn.
        compact_messages.push(Message::user(
            "Summarize this conversation into a concise context message.",
        ));

        // Under the profile's thinking, as every request is: the profile is what the user chose for
        // this model, and some models answer far worse without it.
        //
        // A stop ends the call unless a person asked for the compaction: for theirs the caller's
        // token may have fired on the checkpoint already, and the summary is the one thing a stop
        // must not deny (see `complete_with_retry`); any other compaction is incidental to the
        // work the stop ended, and a summary waited out would be thrown away after.
        let unfired = CancellationToken::new();
        let attempt_cancellation = if request.trigger == CompactionTrigger::Manual {
            &unfired
        } else {
            cancellation
        };
        let mut thinking_removed = false;
        let mut asked_again = false;
        loop {
            let completed = loop {
                let completed = self
                    .complete_with_retry(
                        "the summarizer's provider call",
                        CompletionRequest::new(&system_prompt, &compact_messages, &[])
                            .attributed(self.compaction_attribution(request)),
                        None,
                        cancellation,
                        attempt_cancellation,
                    )
                    .await;
                // The thinking goes out with the rest, since leaving it out unasked would cost the
                // summary whatever the model reads from it. This request has its own system prompt
                // and no tools, though, so every block in it is bound to another conversation, and
                // an account that enforces Claude's check rejects it. The copy is thrown away
                // after, so retrying without the thinking costs this one summary alone.
                match completed {
                    Err(error)
                        if error.rejects_thinking_signature()
                            && !thinking_removed
                            && remove_claude_thinking(&mut compact_messages) =>
                    {
                        thinking_removed = true;
                        tracing::warn!(
                            "provider rejected a thinking block's signature; summarizing without the \
                             thinking"
                        );
                    }
                    completed => break completed,
                }
            };
            let crate::provider::Completion {
                message: summary_message,
                stop,
                model,
                usage,
                response_fields,
                notices,
            } = completed?;
            tracing::debug!(
                "summary usage: input={input} cache_creation={cache_creation} \
                 cache_read={cache_read} output={output}",
                input = usage.input_tokens,
                cache_creation = usage.cache_creation_input_tokens,
                cache_read = usage.cache_read_input_tokens,
                output = usage.output_tokens
            );
            self.record_compaction_spend(&usage);
            // Provider notices from the summary call (image redaction on a very large window),
            // emitted before the conversation is mutated so the user-facing order stays stable.
            for notice in notices {
                self.forward_notice(notice).await;
            }

            // The reply's parts a blank line apart, as a reader reads them.
            let summary_text = summary_message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text, .. } if !text.is_empty() => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            let stop_reason = stop.reason;
            replies.push(crate::conversation::RecordedMessage {
                message: summary_message.clone(),
                reply: Some(self.reply_record(Some(stop), None, model, &usage, response_fields)),
            });
            if !summary_text.is_empty() {
                // The profile's thinking shares the output cap with the summary, so a cap that
                // leaves little room past the thinking ends the summary early.
                if stop_reason == crate::conversation::StopReason::MaxTokens {
                    tracing::warn!(
                        "the compaction summary reached the profile's output cap and may be cut short"
                    );
                }
                return Ok(summary_text);
            }
            // A stop that landed as the call ended ends an automatic compaction here rather than
            // after a second whole request or as a failure, as the checks around the checkpoint
            // end it; one that landed during the call ended the call.
            if request.trigger != CompactionTrigger::Manual && cancellation.is_cancelled() {
                return Err(MekaError::Interrupted);
            }
            if asked_again {
                return Err(MekaError::Provider(
                    "provider returned an empty summary".to_string(),
                ));
            }
            // A reply that is all thinking ended before its answer, as a turn's can; it is asked
            // again once, with the nudge a turn gets, before the compaction fails.
            asked_again = true;
            tracing::warn!("the summarizer answered with no text; asking again");
            if !summary_message.content.is_empty() {
                compact_messages.push(summary_message);
            }
            compact_messages.push(Message::nudge_message(
                NudgeKind::VisibleReply,
                THINKING_ONLY_NUDGE,
            ));
        }
    }

    /// How many compactions this session has been through, reading the database once and caching.
    ///
    /// A read that fails reports zero rather than propagating: an unknown generation is a missing
    /// line in a context block, not a reason to fail a turn.
    pub(super) async fn compaction_generation(&self, session_id: Uuid) -> u64 {
        let cached = self
            .compaction_generation
            .load(std::sync::atomic::Ordering::Relaxed);
        if cached != GENERATION_UNKNOWN {
            return cached;
        }
        let counted = match self.store.count_compactions(session_id).await {
            Ok(counted) => counted,
            // Zero for this read alone. Cached, it would have `/status` and the context block count
            // up from zero for the life of the process while the store holds the true figure.
            Err(error) => {
                tracing::warn!("failed to count compactions: {error}");
                return 0;
            }
        };
        self.compaction_generation
            .store(counted, std::sync::atomic::Ordering::Relaxed);
        counted
    }

    /// Restore current guidance before a continuing request, without replaying delivered outcomes:
    /// the block and the guidance after it at `permission`, the level `world` was read at.
    pub(super) async fn build_post_compact_context(
        &self,
        session_id: Uuid,
        world: &prompt::WorldSnapshot,
        permission: crate::permission::Permission,
    ) -> String {
        let world_state = prompt::render_world_state(world, None);
        // Occupancy is remeasured after the replacement is assembled; the pre-compaction gauge
        // would describe the window being discarded.
        let live = self
            .build_live_context(session_id, &world_state, None, false, permission)
            .await;
        // Degrades rather than fails, since the summary is what keeps the session alive, but not
        // silently: an empty inventory tells the model it saved nothing, and it re-derives work it
        // already wrote down.
        let entries = match self.store.list_scratchpad_entries(session_id).await {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(
                    "failed to list scratchpad entries for the post-compaction context: {error}"
                );
                Vec::new()
            }
        };
        prompt::build_post_compact_context(
            &live,
            permission,
            &entries,
            &prompt::AvailableTools::new(self.tool_registry.registered_tool_names()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::tests::{
            agent_for_test, agent_with_registry_for_test, alternating_turns, assistant_message,
            assistant_tool_use, tool_result_message, user_message,
        },
        permission::SharedPermission,
        provider::mock::{MockEvent, MockProvider, MockStopReason, text_round},
        session::CompactRequest,
    };

    /// A compaction's message as the boundary records it.
    fn summary_message(text: String) -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::Summary { text }],
            provider_fields: None,
        }
    }

    /// The attempt cap binds, and the counter that enforces it counts up: the cancellation test
    /// never reaches `retries += 1`, and a counter stuck at zero would retry until
    /// [`crate::provider::retry::RETRY_BUDGET`] runs out, with up to a completion billed per
    /// attempt.
    ///
    /// Four rounds against a cap of three attempts: the fourth would succeed, so a run that reaches
    /// it is exactly the runaway being guarded against, and `completions()` says which happened.
    /// Virtual time keeps the backoff free, and `should_retry_provider_error` measures its budget
    /// on tokio's clock, which moves only by the backoff's own few seconds of waiting, far inside
    /// the budget, so the budget cannot fire first and steal the assertion.
    #[tokio::test(start_paused = true)]
    async fn compaction_stops_retrying_at_the_attempt_cap() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let failure = || {
            vec![MockEvent::FailRetryable {
                message: "529 overloaded".to_string(),
                retry_after_secs: None,
            }]
        };
        let mock = Arc::new(MockProvider::from_rounds(vec![
            failure(),
            failure(),
            failure(),
            vec![
                MockEvent::Text {
                    text: "a summary the cap should never let us reach".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let provider: Arc<dyn Provider> = mock.clone();
        let (agent, _store) = agent_for_test(provider).await;

        let error = agent
            .complete_with_retry(
                "a test call",
                CompletionRequest::new("system", &[], &[]),
                None,
                &CancellationToken::new(),
                &CancellationToken::new(),
            )
            .await
            .expect_err("three failures spend the cap, so the fourth round is never asked for");
        assert!(
            matches!(error, MekaError::RetryableProvider { .. }),
            "the provider's own last failure is what the caller has to see: {error}"
        );
        assert_eq!(
            mock.completions().len(),
            usize::try_from(crate::provider::retry::MAX_PROVIDER_RETRIES).unwrap_or(usize::MAX) + 1,
            "one initial attempt plus MAX_PROVIDER_RETRIES, and not one more"
        );
    }

    /// The wait between compaction's retries races the caller's token: a bare `tokio::time::sleep`
    /// inside the round would sit out a `Retry-After` of up to
    /// [`crate::provider::retry::RETRY_AFTER_CAP`] once per attempt, once per iteration, making
    /// compaction the one provider call the user cannot stop.
    ///
    /// The hint is five seconds and the cancel lands a tenth of a second in, so a neutered
    /// `select!` takes the full five and then answers `Ok` from the second round, failing both
    /// assertions rather than hanging.
    ///
    /// Canceled during the wait rather than before the call: `compact_session` reaches this helper
    /// with an already-canceled token on its ordinary interrupt path, and that call is meant to go
    /// through.
    #[tokio::test]
    async fn a_retry_wait_ends_when_the_turn_is_canceled() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider: Arc<dyn Provider> = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::FailRetryable {
                message: "overloaded".to_string(),
                retry_after_secs: Some(5),
            }],
            vec![
                MockEvent::Text {
                    text: "a summary nobody asked for any more".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));

        let cancellation = CancellationToken::new();
        tokio::spawn({
            let cancellation = cancellation.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                cancellation.cancel();
            }
        });
        let (agent, _store) = agent_for_test(provider).await;
        let started = std::time::Instant::now();
        let error = agent
            .complete_with_retry(
                "a test call",
                CompletionRequest::new("system", &[], &[]),
                None,
                &cancellation,
                &cancellation,
            )
            .await
            .expect_err("a canceled turn does not wait out the provider's hint");

        assert!(
            matches!(error, MekaError::Interrupted),
            "the user stopped it, so that is what the caller has to hear rather than the \
             provider's complaint: {error}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the wait has to end on the token, not run to the hint: {:?}",
            started.elapsed()
        );
    }

    /// A conversation too short to be worth a boundary is summarized whole, except for the
    /// request the model is about to answer: `compact_session` forces `keep_recent` for a trailing
    /// prompt, and the split has to honor that below `MIN_SUMMARIZE` too, or the model answers a
    /// paraphrase of the user's words.
    #[test]
    fn compaction_split_small_summarizes_all_but_a_trailing_prompt() {
        let messages = vec![user_message("a"), assistant_message("b"), user_message("c")];
        let (head, tail) = compute_compaction_split(&messages, 10_000);
        assert_eq!(head.len(), 2);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].text_content(), "c");

        // Answered, so nothing is owed verbatim.
        let messages = vec![
            user_message("a"),
            assistant_message("b"),
            user_message("c"),
            assistant_message("d"),
        ];
        let (head, tail) = compute_compaction_split(&messages, 10_000);
        assert_eq!(head.len(), 4);
        assert!(tail.is_empty());

        // A trailing tool result belongs to the call before it; alone it would be an orphan.
        let messages = vec![
            user_message("a"),
            assistant_tool_use(),
            tool_result_message(),
        ];
        let (head, tail) = compute_compaction_split(&messages, 10_000);
        assert_eq!(head.len(), 3);
        assert!(tail.is_empty());
    }

    #[test]
    fn compaction_split_keeps_recent_tail_within_budget() {
        let mut messages = Vec::new();
        for i in 0..6 {
            messages.push(user_message(&format!("user {i}")));
            messages.push(assistant_message(&format!("assistant {i}")));
        }
        let (head, tail) = compute_compaction_split(&messages, 30);
        // The split partitions the whole conversation.
        assert_eq!(head.len() + tail.len(), messages.len());
        // A small budget keeps only a recent slice, leaving a real head to summarize.
        assert!(head.len() >= 4);
        assert!(!tail.is_empty() && tail.len() < messages.len());
        // The kept window starts on a clean user boundary.
        assert!(
            tail[0].opens_turn(),
            "the tail opens on a turn, never on a result envelope"
        );
    }

    #[test]
    fn compaction_split_does_not_orphan_tool_results() {
        let messages = vec![
            user_message("first"),
            assistant_message("r1"),
            user_message("second"),
            assistant_message("r2"),
            user_message("third"),
            assistant_tool_use(),
            tool_result_message(),
            assistant_message("final"),
        ];
        // A budget that naively cuts inside the assistant(tool_use)->user(tool_result) chain must
        // snap back to the call that opens it, so the pair stays together in the tail.
        let (head, tail) = compute_compaction_split(&messages, 20);
        assert_eq!(head.len() + tail.len(), messages.len());
        assert!(opens_a_boundary(&tail[0]), "{:?}", tail[0]);
        assert!(
            tail[0].role == Role::Assistant || tail[0].opens_turn(),
            "the tail opens on a call or on a turn, never on a result envelope"
        );
        if tail[0].role == Role::Assistant {
            assert!(
                tail[1].role == Role::User && !tail[1].opens_turn(),
                "a tail opened by a call carries the call's result next"
            );
        }
    }

    /// A compaction inside a turn keeps that turn's latest rounds and summarizes the earlier ones
    /// with the history. A boundary only at plain user messages had two outcomes here, neither of
    /// them this: the whole turn kept, or none of it.
    #[test]
    fn a_compaction_inside_a_turn_keeps_its_latest_rounds() {
        let mut messages = vec![
            user_message("earlier question"),
            assistant_message("earlier answer"),
            user_message("another question"),
            assistant_message("another answer"),
            user_message("the task this turn is on"),
        ];
        for _ in 0..6 {
            messages.push(assistant_tool_use());
            messages.push(tool_result_message());
        }
        // Room for the last two rounds and not a third.
        let budget: u64 = messages[messages.len() - 4..]
            .iter()
            .map(crate::tokens::estimate_message)
            .sum();
        let (head, tail) = compute_compaction_split(&messages, budget);
        assert_eq!(tail.len(), 4, "two rounds, each a call and its result");
        assert_eq!(tail[0].role, Role::Assistant);
        assert!(tail[1].role == Role::User && !tail[1].opens_turn());
        assert_eq!(head.len(), messages.len() - 4);
        assert!(
            head.iter()
                .any(|message| message.text_content() == "the task this turn is on"),
            "the turn's prompt and earlier rounds go into the summary"
        );
    }

    // Compaction strategy selection and the fallback.
    //
    // The fallback exists because `Provider::complete` carries no `tool_choice` on any backend, so
    // `context_replace` cannot be forced. Both outcomes are reachable in production and so are
    // asserted here.
    fn replace_round(summary: &str, keep_recent: Option<bool>) -> Vec<MockEvent> {
        let mut input = serde_json::json!({ "summary": summary });
        if let Some(keep_recent) = keep_recent {
            input["keep_recent"] = serde_json::json!(keep_recent);
        }
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "context_replace".to_string(),
            },
            MockEvent::ToolUseEnd { input },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]
    }

    /// Ten alternating turns, each large enough that the whole conversation overruns the tail
    /// budget.
    ///
    /// Size is load-bearing, not incidental: `compute_compaction_split` grows the tail until the
    /// budget stops it, so a conversation that fits entirely inside the budget is summarized whole
    /// with *no* tail at all. A small fixture would make every `keep_recent` assertion below pass
    /// for the wrong reason.
    fn conversation() -> Conversation {
        let body = "x".repeat(4_000);
        let mut conversation = Conversation::new();
        for index in 0..5 {
            conversation.append(Message::user(format!("user {index} {body}")));
            conversation.append(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: format!("assistant {index} {body}"),
                    provider_fields: None,
                }],
                provider_fields: None,
            });
        }
        conversation
    }

    /// A tool that exists only to be found by name, so a checkpoint call resolves and reaches
    /// the dispatch path under test. It records what each call was told: the session it
    /// serves and the arguments that reached it.
    type SeenCall = (Option<Uuid>, serde_json::Value);

    struct StubTool {
        name: String,
        calls: Arc<std::sync::Mutex<Vec<SeenCall>>>,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for StubTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.clone(),
                description: "stub".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                title: None,
                annotations: None,
                meta: None,
            }
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            input: serde_json::Value,
            context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            self.calls
                .lock()
                .expect("calls")
                .push((context.session_id, input));
            Ok(crate::tools::ToolOutput::text(
                "stub ran".to_string(),
                false,
            ))
        }
    }

    /// A checkpoint tool is told which session it serves and receives its arguments through the
    /// same admission as an inline call: an MCP tool called from a checkpoint carries
    /// `meka/sessionId`, and a `background: true` does not reach a tool that never advertised the
    /// key, nor detaches one that could run in the background.
    #[tokio::test]
    async fn a_checkpoint_tool_is_told_its_session_and_gets_admitted_arguments() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "memory_write".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "note", "background": true}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            replace_round("summary", None),
        ]));
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(crate::tools::DetachableForTest(Arc::new(
                StubTool {
                    name: "memory_write".to_string(),
                    calls: calls.clone(),
                },
            ))))
            .expect("register stub");
        let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        let mut messages = conversation();
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );

        agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect("compaction");

        let session_id = agent.session_id();
        let calls = calls.lock().expect("calls");
        assert_eq!(calls.len(), 1, "the checkpoint dispatched the stub once");
        assert_eq!(
            calls[0].0, session_id,
            "the tool is told the session it serves"
        );
        assert_eq!(
            calls[0].1,
            serde_json::json!({"name": "note"}),
            "Meka's own parameter is taken out at the checkpoint door too"
        );
    }

    /// A tool the checkpoint calls is the session's from the checkpoint's next round on, as a
    /// turn's call is from its next request: each round names the tools as they stand.
    #[tokio::test]
    async fn a_checkpoint_round_names_the_tools_its_earlier_rounds_called() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "memory_write".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "note"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            replace_round("summary", None),
        ]));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(StubTool {
                name: "memory_write".to_string(),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }))
            .expect("register stub");
        let (agent, store) = agent_with_registry_and_checkpoint(provider.clone(), registry).await;
        let mut messages = conversation();
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );
        agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect("compaction");
        let written = crate::stats::ToolUsed {
            name: "memory_write".to_string(),
            mcp: false,
        };
        assert_eq!(provider.completion_tools_used(), vec![Vec::new(), vec![
            written
        ]]);
    }

    /// A compaction records the rounds its checkpoint ran, without what a provider needs back to
    /// carry reasoning on, so a screen can show them under the compaction's row, and the summary
    /// as written; the boundary records what the announcement carried, so a resumed session shows
    /// what the live one did.
    #[tokio::test]
    async fn a_compaction_records_its_checkpoint_and_its_summary_as_announced() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ThinkingDelta {
                    text: "saving the note first".to_string(),
                },
                MockEvent::ThinkingComplete {
                    opaque: Some(crate::conversation::OpaqueReasoning::Signed {
                        signature: "sealed".to_string(),
                    }),
                },
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "memory_write".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "note"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            replace_round("what I was doing", None),
        ]));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(StubTool {
                name: "memory_write".to_string(),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }))
            .expect("register stub");
        let (mut agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn crate::frontend::Frontend>;
        let mut messages = conversation();
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );

        agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect("compaction");

        let announced = frontend
            .events()
            .into_iter()
            .find_map(|event| match event {
                FrontendEvent::Compacted { record, .. } => Some(record),
                _ => None,
            })
            .expect("the compaction was announced");
        let Some(crate::conversation::Event::CompactBoundary { record, .. }) = messages
            .events()
            .iter()
            .find(|event| matches!(event, crate::conversation::Event::CompactBoundary { .. }))
        else {
            panic!("a boundary");
        };
        assert_eq!(
            *record, announced,
            "the boundary records what was announced"
        );
        assert_eq!(record.written_summary, "what I was doing");
        let blocks: Vec<&ContentBlock> = record
            .checkpoint
            .iter()
            .flat_map(|round| &round.message.content)
            .collect();
        assert!(
            blocks.iter().any(|block| matches!(
                block,
                ContentBlock::Thinking { parts, opaque: Some(_), .. }
                    if crate::conversation::reasoning_text(parts) == "saving the note first"
            )),
            "the reasoning is kept as returned: {blocks:?}"
        );
        assert!(
            record
                .checkpoint
                .iter()
                .filter(|round| round.message.role == Role::Assistant)
                .all(|round| round.reply.is_some()),
            "each reply keeps what its provider said about it"
        );
        assert!(
            blocks.iter().any(
                |block| matches!(block, ContentBlock::ToolUse { name, .. } if name == "memory_write")
            ) && blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "call-1")),
            "the call and its result are recorded: {blocks:?}"
        );
    }

    /// A compaction that fails leaves its rounds on record: the checkpoint's, with each reply's
    /// record, the memories they wrote, the summarizer's replies and what it failed on, in a row
    /// of its own that changes nothing the model sees.
    #[tokio::test]
    async fn a_compaction_that_fails_leaves_its_rounds_on_record() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "memory_write".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "note"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("done, without handing anything in"),
            vec![MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            }],
            vec![MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            }],
        ]));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(StubTool {
                name: "memory_write".to_string(),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }))
            .expect("register stub");
        let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = conversation();
        let before = messages.as_slice().to_vec();
        let outcome = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert_eq!(
            messages.as_slice(),
            before.as_slice(),
            "the window is as it was"
        );
        let failure = store
            .load_events_with_timestamps(session_id)
            .await
            .expect("load")
            .into_iter()
            .find_map(|(_, event)| match event {
                crate::conversation::Event::CompactionFailed(failure) => Some(failure),
                _ => None,
            })
            .expect("the failure is on record");
        assert_eq!(failure.memories_written, ["note"]);
        assert_eq!(failure.checkpoint.len(), 3, "{failure:?}");
        assert!(failure.checkpoint[0].reply.is_some());
        assert_eq!(failure.summarizer.len(), 2, "{failure:?}");
        assert!(failure.error.is_some());
        assert_eq!(failure.trigger, CompactionTrigger::Manual);
    }

    /// A compaction whose boundary the store cannot save fails, and the failure the store does
    /// save keeps its rounds, as every other failure's does.
    #[tokio::test]
    async fn a_compaction_whose_boundary_cannot_be_saved_keeps_its_rounds() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "context_replace".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"summary": "done"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]]));
        let (mut agent, store) = crate::agent::tests::agent_at_for_test(provider, &path).await;
        agent.options.compact_checkpoint = true;
        agent.set_context_window_for_test(40_000);
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        // A real failure on the real write path: the boundary's row alone is refused.
        rusqlite::Connection::open(&path)
            .expect("second connection")
            .execute_batch(
                "CREATE TRIGGER no_boundary BEFORE INSERT ON messages \
                 WHEN NEW.kind = 'compact_boundary' BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .expect("the trigger");
        let mut messages = conversation();
        let outcome = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await;
        assert!(outcome.is_err(), "{outcome:?}");
        let failure = store
            .load_events_with_timestamps(session_id)
            .await
            .expect("load")
            .into_iter()
            .find_map(|(_, event)| match event {
                crate::conversation::Event::CompactionFailed(failure) => Some(failure),
                _ => None,
            })
            .expect("the failure is on record");
        assert!(
            failure.checkpoint.iter().any(|round| round.reply.is_some()),
            "{failure:?}"
        );
    }

    /// The record keeps every call as the model made it, the one that hands the summary in
    /// included, and every result Meka sent back, by its place, so a provider that numbers the
    /// calls of a round alike keeps each call's result.
    #[tokio::test]
    async fn a_checkpoint_record_keeps_every_call_and_result_as_they_happened() {
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "memory_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "note"}),
            },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "context_replace".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"summary": "done"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]]));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(StubTool {
                name: "memory_write".to_string(),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }))
            .expect("register stub");
        let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        let mut messages = conversation();
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );
        agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect("compaction");
        let Some(crate::conversation::Event::CompactBoundary { record, .. }) = messages
            .events()
            .iter()
            .find(|event| matches!(event, crate::conversation::Event::CompactBoundary { .. }))
        else {
            panic!("a boundary");
        };
        let blocks: Vec<&ContentBlock> = record
            .checkpoint
            .iter()
            .flat_map(|round| &round.message.content)
            .collect();
        let calls: Vec<&str> = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        let results: Vec<String> = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => Some(
                    content
                        .iter()
                        .filter_map(|part| match part {
                            ToolResultContent::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect();
        assert_eq!(calls, vec!["memory_write", "context_replace"], "{blocks:?}");
        assert_eq!(results.len(), 2, "{blocks:?}");
        assert_eq!(results[0], "stub ran", "{blocks:?}");
    }

    /// The checkpoint's request is the turn's: the whole catalog, tools outside its allow-list
    /// included, and the images the conversation holds. That is what lets the provider answer it
    /// from the turn's cached prefix rather than re-read the conversation; what the checkpoint may
    /// call is decided at dispatch.
    #[tokio::test]
    async fn the_checkpoint_request_carries_the_turns_catalog_and_images() {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
            "summary", None,
        )]));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(StubTool {
                name: "shell_execute".to_string(),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }))
            .expect("register stub");
        let (agent, store) = agent_with_registry_and_checkpoint(provider.clone(), registry).await;
        let mut messages = conversation();
        messages.append(Message::user_with_images("and this", vec![
            crate::image::ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "QUJD".to_string(),
            },
        ]));
        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;
        assert_eq!(outcome.source, CompactionSource::Checkpoint);

        let expected: Vec<String> = agent
            .tool_registry
            .active_tools(&[])
            .definitions
            .into_iter()
            .map(|definition| definition.name)
            .collect();
        assert!(
            expected.iter().any(|name| name == "shell_execute"),
            "the catalog holds a tool outside the allow-list, or the test proves nothing"
        );
        assert_eq!(
            provider.completion_tools()[0],
            expected,
            "the checkpoint's catalog is the turn's"
        );
        let sent = &provider.completions()[0];
        assert!(
            sent.iter()
                .flat_map(|message| message.content.iter())
                .any(|block| matches!(block, ContentBlock::Image { .. })),
            "the images go as they are"
        );
    }

    /// A tool the request carries but the checkpoint does not admit is refused with a result the
    /// model can read, and the checkpoint goes on to its submission: the catalog is the turn's for
    /// the cache's sake, and the allow-list holds at dispatch.
    #[tokio::test]
    async fn a_call_outside_the_allow_list_is_refused_at_dispatch() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "shell_execute".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            replace_round("summary", None),
        ]));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(StubTool {
                name: "shell_execute".to_string(),
                calls: calls.clone(),
            }))
            .expect("register stub");
        let (agent, store) = agent_with_registry_and_checkpoint(provider.clone(), registry).await;
        let mut messages = conversation();
        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;
        assert_eq!(outcome.source, CompactionSource::Checkpoint);
        assert!(
            calls.lock().expect("calls").is_empty(),
            "the refused tool never ran"
        );

        let completions = provider.completions();
        let answer = completions[1]
            .last()
            .expect("the refusal went back to the model");
        let (is_error, content) = answer
            .content
            .iter()
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    is_error, content, ..
                } => Some((*is_error, content.clone())),
                _ => None,
            })
            .expect("a tool result");
        assert!(is_error);
        let text: String = content
            .iter()
            .filter_map(|item| match item {
                crate::conversation::ToolResultContent::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(text.contains("not available during a checkpoint"), "{text}");
    }

    /// A checkpoint whose one call, `id` to the tool `name`, sends `input`, then hands in its
    /// summary.
    fn a_checkpoint_calling(id: &str, name: &str, input: serde_json::Value) -> MockProvider {
        MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: id.to_string(),
                    name: name.to_string(),
                },
                MockEvent::ToolUseEnd { input },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            replace_round("what was found is kept", None),
        ])
    }

    /// The results a compaction's checkpoint recorded for the call `id`.
    fn checkpoint_results<'a>(
        record: &'a CompactionRecord,
        id: &str,
    ) -> Vec<&'a [crate::conversation::ToolResultContent]> {
        record
            .checkpoint
            .iter()
            .flat_map(|round| round.message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == id => Some(content.as_slice()),
                _ => None,
            })
            .collect()
    }

    /// A checkpoint call that names an entry has its output saved there and reads the reference to
    /// it, as a round's call does: the request offers the parameter, and the checkpoint is where
    /// material is saved to outlive the window it replaces.
    #[tokio::test]
    async fn a_checkpoint_call_that_names_an_entry_saves_its_output_there() {
        let provider = Arc::new(a_checkpoint_calling(
            "search-1",
            "file_search",
            serde_json::json!({"regex": "TODO", "scratchpad": "kept"}),
        ));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(StubTool {
                name: "file_search".to_string(),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }))
            .expect("register stub");
        let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        let mut messages = conversation();

        let record = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Requested),
        )
        .await;

        assert_eq!(record.source, CompactionSource::Checkpoint);
        let session_id = agent.session_id().expect("a session");
        assert_eq!(
            store
                .load_scratchpad_entry(session_id, "kept")
                .await
                .expect("read")
                .as_deref(),
            Some("stub ran"),
            "the output went to the entry the call named"
        );
        let results = checkpoint_results(&record, "search-1");
        let [content] = results.as_slice() else {
            panic!("one result for the call: {results:?}");
        };
        let text = ContentBlock::tool_result_text_content(content);
        assert!(
            text.contains("scratchpad entry 'kept'") && !text.contains("stub ran"),
            "{text}"
        );
    }

    /// A checkpoint call that names an entry a parent lent read-only is refused as a round's call
    /// is: nothing is written under the parent's name, and the output stays with the refusal
    /// beside it.
    #[tokio::test]
    async fn a_checkpoint_call_that_names_a_lent_entry_keeps_its_output_and_says_why() {
        let provider = Arc::new(a_checkpoint_calling(
            "search-1",
            "memory_search",
            serde_json::json!({"query": "notes", "scratchpad": "lent"}),
        ));
        // A sub-agent's registry, the one kind a parent lends entries to. It holds no memory tools
        // at this level, so the stub takes the name.
        let registry = crate::tools::ToolRegistry::build_for_subagent(
            &crate::session::SessionMaterials::for_test(Store::for_test().await),
            &crate::session::SessionCells::for_test(
                crate::permission::SharedPermission::new(
                    crate::permission::Permission::Read,
                    crate::permission::EnabledPermissions::ALL,
                ),
                crate::workspace::cwd_for_test(),
                crate::workspace::roots_for_test(),
                Arc::new(crate::frontend::SilentFrontend),
            ),
            crate::tools::RegistryScope {
                tool_scope: crate::tools::ToolScope::default(),
                memory_access: crate::config::MemoryAccess::None,
                parent_session_id: None,
                inherited_scratchpad_names: vec!["lent".to_string()],
                context_ceiling_percent: 80,
                auto_compact: false,
            },
        )
        .expect("a sub-agent's registry");
        registry
            .register(Arc::new(StubTool {
                name: "memory_search".to_string(),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }))
            .expect("register stub");
        let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        let mut messages = conversation();

        let record = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Requested),
        )
        .await;

        let session_id = agent.session_id().expect("a session");
        assert_eq!(
            store
                .load_scratchpad_entry(session_id, "lent")
                .await
                .expect("read"),
            None,
            "nothing is written under the lent name"
        );
        let results = checkpoint_results(&record, "search-1");
        let [content] = results.as_slice() else {
            panic!("one result for the call: {results:?}");
        };
        let text = ContentBlock::tool_result_text_content(content);
        assert!(
            text.contains("stub ran") && text.contains("inherited read-only"),
            "{text}"
        );
    }

    /// A checkpoint call whose tool keeps its result inline reads it inline whatever entry it
    /// names: `scratchpad_write` leaves what it wrote in the entry it named and reads its own
    /// acknowledgement.
    #[tokio::test]
    async fn a_checkpoint_call_whose_tool_keeps_its_result_inline_is_not_redirected() {
        let provider = Arc::new(a_checkpoint_calling(
            "write-1",
            "scratchpad_write",
            serde_json::json!({"name": "x", "content": "the real content", "scratchpad": "x"}),
        ));
        let (mut agent, store) =
            agent_with_registry_and_checkpoint(provider, crate::tools::ToolRegistry::new()).await;
        agent.tool_registry = crate::tools::ToolRegistry::build_default(
            &crate::session::SessionMaterials {
                skills: crate::skills::SkillCache::disabled(),
                memories: crate::store::memory::MemoryStore::disabled(),
                ..crate::session::SessionMaterials::for_test(store.clone())
            },
            agent.cells(),
            &agent.options,
            crate::tools::subagent::no_children_for_test(),
        )
        .expect("the production registry");
        let mut messages = conversation();

        let record = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Requested),
        )
        .await;

        assert_eq!(record.source, CompactionSource::Checkpoint);
        let session_id = agent.session_id().expect("a session");
        assert_eq!(
            store
                .load_scratchpad_entry(session_id, "x")
                .await
                .expect("read")
                .as_deref(),
            Some("the real content")
        );
        let results = checkpoint_results(&record, "write-1");
        let [content] = results.as_slice() else {
            panic!("one result for the call: {results:?}");
        };
        let text = ContentBlock::tool_result_text_content(content);
        assert!(
            text.contains("Stored 16 bytes") && !text.contains("Output saved"),
            "{text}"
        );
    }

    /// The checkpoint's own `context_replace` hands the summary in, and its acknowledgement is no
    /// output to put aside: a `scratchpad` argument on it writes nothing, so the entry of that
    /// name keeps what it held and the summary is taken as written.
    #[tokio::test]
    async fn a_summary_handed_in_with_a_scratchpad_argument_overwrites_no_entry() {
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "context_replace".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"summary": "the summary itself", "scratchpad": "notes"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]]));
        let (agent, store) =
            agent_with_registry_and_checkpoint(provider, crate::tools::ToolRegistry::new()).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        store
            .save_scratchpad_entry(session_id, "notes", "what the model kept")
            .await
            .expect("seed the entry");
        let mut messages = conversation();

        let record = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Requested),
                CancellationToken::new(),
            )
            .await
            .expect("the compaction lands");

        assert_eq!(record.source, CompactionSource::Checkpoint);
        assert!(the_summary_message(&messages).contains("the summary itself"));
        assert_eq!(
            store
                .load_scratchpad_entry(session_id, "notes")
                .await
                .expect("read")
                .as_deref(),
            Some("what the model kept"),
            "the acknowledgement was saved over the entry"
        );
    }

    async fn agent_with_registry_and_checkpoint(
        provider: Arc<dyn Provider>,
        registry: crate::tools::ToolRegistry,
    ) -> (Agent, Store) {
        let (mut agent, store) = agent_with_registry_for_test(provider, registry).await;
        agent.options.compact_checkpoint = true;
        agent.set_context_window_for_test(40_000);
        (agent, store)
    }

    async fn agent_with_checkpoint(
        provider: Arc<dyn Provider>,
        checkpoint: bool,
    ) -> (Agent, Store) {
        let (mut agent, store) = agent_for_test(provider).await;
        agent.options.compact_checkpoint = checkpoint;
        agent.set_context_window_for_test(40_000);
        (agent, store)
    }

    async fn compact(
        agent: &Agent,
        store: &Store,
        messages: &mut Conversation,
        request: CompactRequest,
    ) -> CompactionRecord {
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );
        agent
            .compact_session(messages, request, CancellationToken::new())
            .await
            .expect("compaction")
    }

    /// A running turn's rounds, each large enough that the tail budget holds only a few.
    fn a_turn_in_progress(prompt: &str, rounds: usize) -> Conversation {
        let mut messages = Conversation::new();
        for round in 0..2 {
            messages.append(Message::user(format!("earlier question {round}")));
            messages.append(Message::assistant_text(format!("earlier answer {round}")));
        }
        messages.append(Message::user(prompt));
        for _ in 0..rounds {
            messages.append(assistant_tool_use());
            messages.append(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call-1".to_string(),
                    content: vec![crate::conversation::ToolResultContent::Text {
                        text: "x".repeat(5_000),
                    }],
                    is_error: false,
                    display: None,
                }],
                provider_fields: None,
            });
        }
        messages
    }

    /// The summary message a compaction left at the head of the window.
    fn the_summary_message(messages: &Conversation) -> String {
        messages
            .as_slice()
            .first()
            .expect("a compacted conversation opens on its summary")
            .wire_text()
    }

    /// A compaction inside a turn cuts it at a round, and the prompt then sits in the head. The
    /// summary message carries it as the user wrote it, and says the kept rounds follow, so the
    /// turn continues against the request rather than a paraphrase of it.
    #[tokio::test]
    async fn a_compaction_inside_a_turn_quotes_the_request_it_is_answering() {
        let provider: Arc<dyn Provider> =
            Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
        let (agent, store) = agent_with_checkpoint(provider, false).await;
        let prompt = "Read the entry to the end, then reply with exactly two lines.";
        let mut messages = a_turn_in_progress(prompt, 6);

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive).answering(Some(prompt.to_string())),
        )
        .await;

        let summary = the_summary_message(&messages);
        assert!(
            summary.contains("[The request this turn is answering, as the user wrote it]"),
            "{summary}"
        );
        assert!(summary.contains(prompt), "{summary}");
        assert!(
            summary.contains("Your most recent rounds follow, kept as they were."),
            "{summary}"
        );
        assert_eq!(
            messages.as_slice()[1].role,
            Role::Assistant,
            "the kept tail opens on a call, so the prompt was the summary's to carry"
        );
    }

    /// A kept tail can open on a plain user message that is not the prompt: the nudge the loop
    /// appends after a thinking-only reply. The request is still in the head then, and judging
    /// "the prompt survived" by the tail's first role would drop the quote exactly where it is
    /// needed.
    #[tokio::test]
    async fn a_nudge_at_the_head_of_the_tail_does_not_stand_in_for_the_request() {
        let provider: Arc<dyn Provider> =
            Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
        let (agent, store) = agent_with_checkpoint(provider, false).await;
        let prompt = "Read the entry to the end, then reply with exactly two lines.";
        let mut messages = a_turn_in_progress(prompt, 2);
        messages.append(Message::nudge_message(
            crate::conversation::NudgeKind::VisibleReply,
            crate::conversation::THINKING_ONLY_NUDGE,
        ));
        // Large enough that the nudge plus these two rounds clear the tail budget's floor, so the
        // window below sets the budget exactly.
        for _ in 0..2 {
            messages.append(assistant_tool_use());
            messages.append(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call-1".to_string(),
                    content: vec![crate::conversation::ToolResultContent::Text {
                        text: "x".repeat(10_000),
                    }],
                    is_error: false,
                    display: None,
                }],
                provider_fields: None,
            });
        }
        // Room for the nudge and the two rounds after it, and not the round before.
        let budget: u64 = messages.as_slice()[messages.len() - 5..]
            .iter()
            .map(crate::tokens::estimate_message)
            .sum();
        // The tail takes two thirds of a tenth of the window, with integer division at each step,
        // so the window that reproduces the budget exactly is found rather than computed.
        let window = (budget * 15 - 30..=budget * 15 + 30)
            .find(|window| compaction_tail_budget(*window) == budget)
            .expect("a window whose tail budget is exactly this one");
        let (_, tail) = compute_compaction_split(messages.as_slice(), budget);
        assert!(
            tail.first().is_some_and(Message::is_nudge),
            "the fixture must put the nudge at the head of the tail"
        );
        agent.set_context_window_for_test(window);

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive).answering(Some(prompt.to_string())),
        )
        .await;

        let summary = the_summary_message(&messages);
        assert!(
            summary.contains("[The request this turn is answering, as the user wrote it]")
                && summary.contains(prompt),
            "{summary}"
        );
    }

    /// The same turn compacted at its start, with no request in flight, quotes nothing: the
    /// previous turn's request is finished and the summary's to tell.
    #[tokio::test]
    async fn a_compaction_between_turns_quotes_no_request() {
        let provider: Arc<dyn Provider> =
            Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
        let (agent, store) = agent_with_checkpoint(provider, false).await;
        let mut messages = a_turn_in_progress("a request that has been answered", 6);
        messages.append(Message::assistant_text("done"));

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        let summary = the_summary_message(&messages);
        assert!(
            !summary.contains("[The request this turn is answering"),
            "{summary}"
        );
    }

    /// The open checklist goes into the summary verbatim, from the cell, since the calls that
    /// built it are what the summary replaces, and onto the boundary, which is where a replay
    /// starts after it, with what a deferred item waits on, so a report arriving after the
    /// compaction still finds the item on its task; an empty list adds nothing to either.
    #[tokio::test]
    async fn a_compaction_copies_the_open_checklist_into_the_summary_and_onto_the_boundary() {
        use crate::checklist::ChecklistState;

        let provider: Arc<dyn Provider> = Arc::new(MockProvider::from_rounds(vec![
            text_round("the summary"),
            text_round("the summary again"),
        ]));
        let (agent, store) = agent_with_checkpoint(provider, false).await;
        let mut messages = a_turn_in_progress("a request that has been answered", 6);
        // The list as the model built it, recorded in the conversation the way every list is,
        // so the cell and the log agree as they do live.
        let call = |id: &str, name: &str, input: serde_json::Value| Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: name.to_string(),
                input,
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        };
        let result = |id: &str| Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.to_string(),
                content: vec![crate::conversation::ToolResultContent::Text {
                    text: "ok".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        };
        messages.append(call(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["finish the report", "read the build log"]}),
        ));
        messages.append(result("add-1"));
        messages.append(call(
            "edit-1",
            "checklist_edit",
            serde_json::json!({
                "id": 2, "status": "deferred", "reason": "building", "task": "1a2b3c4d"
            }),
        ));
        messages.append(result("edit-1"));
        messages.append(Message::assistant_text("done"));
        agent.hydrate_checklist(&messages).await;
        let live = agent.cells.checklist.get();
        assert_eq!(live.items.len(), 2);

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        let summary = the_summary_message(&messages);
        assert!(
            summary.contains(
                "[Checklist]\n\n- 1 (pending): finish the report\n- 2 (deferred until task \
                 1a2b3c4d reports: building): read the build log"
            ),
            "{summary}"
        );
        assert_eq!(
            crate::tools::checklist::replay_checklist(&messages),
            live,
            "the boundary and the kept tail replay to the list as it stood, task included"
        );
        assert_eq!(agent.cells.checklist.get(), live);
        assert_eq!(live.items[1].reason.as_deref(), Some("building"));
        assert_eq!(live.items[1].task.as_deref(), Some("1a2b3c4d"));

        agent.cells.checklist.replace(ChecklistState::default());
        messages.append(Message::user("and then"));
        messages.append(Message::assistant_text("ok"));
        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;
        assert!(
            !the_summary_message(&messages).contains("[Checklist]"),
            "{}",
            the_summary_message(&messages)
        );
    }

    /// The summary's copy is a list the model reads like any other, so an item deferred on a task
    /// that has reported is copied open again, as the turn's end holds it.
    #[tokio::test]
    async fn a_compaction_copies_an_item_whose_task_has_reported_as_open_again() {
        use crate::task::{BackgroundTask, TaskStatus};

        let provider: Arc<dyn Provider> =
            Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
        let (agent, store) = agent_with_checkpoint(provider, false).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("a session");
        agent.cells().session_id.set(session_id);
        let task_id = "1a2b3c4d-0000-4000-8000-000000000000";
        store
            .background_store()
            .start_background_task(&BackgroundTask {
                id: task_id.to_string(),
                session_id,
                tool: "shell_execute".to_string(),
                label: "make".to_string(),
                status: TaskStatus::Running,
                outcome: None,
                scratchpad_entry: None,
                started_at: chrono::Utc::now(),
                finished_at: None,
                announced_at: None,
                delivered_at: None,
                subagent_id: None,
            })
            .await
            .expect("a task");
        let mut messages = a_turn_in_progress("a request that has been answered", 6);
        for (id, name, input) in [
            (
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["read the build log"]}),
            ),
            (
                "edit-1",
                "checklist_edit",
                serde_json::json!({
                    "id": 1, "status": "deferred", "reason": "building", "task": "1a2b3c4d"
                }),
            ),
        ] {
            messages.append(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: id.to_string(),
                    name: name.to_string(),
                    input,
                    unparsed: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            });
            messages.append(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: id.to_string(),
                    content: vec![crate::conversation::ToolResultContent::Text {
                        text: "ok".to_string(),
                    }],
                    is_error: false,
                    display: None,
                }],
                provider_fields: None,
            });
        }
        messages.append(Message::assistant_text("done"));
        agent.hydrate_checklist(&messages).await;
        store
            .background_store()
            .finish_background_task(task_id, TaskStatus::Completed, None, None)
            .await
            .expect("the task ends");
        store
            .background_store()
            .mark_background_tasks_delivered(&[task_id.to_string()])
            .await
            .expect("the task reports");

        agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Reactive),
                CancellationToken::new(),
            )
            .await
            .expect("compaction");

        let summary = the_summary_message(&messages);
        assert!(
            summary.contains(
                "[Checklist]\n\n- 1 (task 1a2b3c4d finished, so this item is open again; was \
                 deferred: building): read the build log"
            ),
            "{summary}"
        );
    }

    /// The boundary carries the list as it stood before the kept tail, because the replay that
    /// recovers the list starts there and applies the tail's calls after it. A boundary holding
    /// the live list, which those calls already built, has the tail's add applied twice and its
    /// edit refused: items the model never saw ids for, and a turn held open for them.
    #[tokio::test]
    async fn a_compaction_whose_kept_tail_holds_checklist_calls_does_not_apply_them_twice() {
        let provider: Arc<dyn Provider> =
            Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
        let (agent, store) = agent_with_checkpoint(provider, false).await;
        let mut messages = Conversation::new();
        // A head of rounds each wider than the tail budget at its floor, then a tail of two
        // checklist rounds and a reply, so the kept tail is exactly those five messages.
        for round in 0..4 {
            messages.append(Message::user("q ".repeat(20_000)));
            messages.append(Message::assistant_text(format!(
                "earlier answer {round} {}",
                "a ".repeat(20_000)
            )));
        }
        let call = |id: &str, name: &str, input: serde_json::Value| Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: id.to_string(),
                name: name.to_string(),
                input,
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        };
        let result = |id: &str| Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.to_string(),
                content: vec![crate::conversation::ToolResultContent::Text {
                    text: "ok".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        };
        messages.append(call(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["a", "b"]}),
        ));
        messages.append(result("add-1"));
        messages.append(call(
            "edit-1",
            "checklist_edit",
            serde_json::json!({"id": 1, "status": "completed"}),
        ));
        messages.append(result("edit-1"));
        messages.append(Message::assistant_text("a is done"));
        agent.hydrate_checklist(&messages).await;
        let before = agent.cells.checklist.get();
        assert_eq!(
            before
                .items
                .iter()
                .map(|item| (item.id, item.text.as_str()))
                .collect::<Vec<_>>(),
            vec![(2, "b")]
        );
        // The smallest window: its tail budget is the floor, which holds the five small tail
        // messages and not the round before them.
        let window = 40_000;
        let (_, tail) =
            compute_compaction_split(messages.as_slice(), compaction_tail_budget(window));
        assert_eq!(tail.len(), 5, "the fixture keeps both checklist rounds");
        agent.set_context_window_for_test(window);

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        let (boundary, _) = messages.checklist_baseline();
        assert!(
            boundary.items.is_empty(),
            "the boundary holds the list as of the head, before the tail's add: {boundary:?}"
        );
        assert_eq!(
            crate::tools::checklist::replay_checklist(&messages),
            before,
            "the replay from the boundary over the kept tail is the live list"
        );
        assert_eq!(agent.cells.checklist.get(), before);
        assert!(
            the_summary_message(&messages).contains("[Checklist]\n\n- 2 (pending): b"),
            "and the summary shows the list as it stands"
        );
    }

    /// When the kept tail opens on the prompt itself, the request is already in the window and is
    /// not quoted a second time.
    #[tokio::test]
    async fn a_request_kept_in_the_tail_is_not_quoted_again() {
        let provider: Arc<dyn Provider> =
            Arc::new(MockProvider::from_rounds(vec![text_round("the summary")]));
        let (agent, store) = agent_with_checkpoint(provider, false).await;
        // A long history the budget cannot hold, then a short turn it can, whole.
        let mut messages = Conversation::new();
        for round in 0..8 {
            messages.append(Message::user("q ".repeat(2_500)));
            messages.append(Message::assistant_text(format!("earlier answer {round}")));
        }
        let prompt = "Reply with exactly two lines.";
        messages.append(Message::user(prompt));
        messages.append(assistant_tool_use());
        messages.append(tool_result_message());

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive).answering(Some(prompt.to_string())),
        )
        .await;

        let summary = the_summary_message(&messages);
        assert!(
            !summary.contains("[The request this turn is answering"),
            "{summary}"
        );
        assert!(
            messages
                .as_slice()
                .iter()
                .skip(1)
                .any(|message| message.role == Role::User && message.text_content() == prompt),
            "the prompt is in the kept tail: {:?}",
            messages.as_slice()
        );
    }

    /// A request longer than any single tool result may carry inline is quoted from both ends,
    /// so a pasted document with the question at either end keeps the question.
    #[test]
    fn a_long_request_is_quoted_from_both_ends() {
        let short = "a short request";
        assert_eq!(quote_request(short), short);

        let long = format!("HEAD{}TAIL", "x".repeat(100_000));
        let quoted = quote_request(&long);
        assert!(quoted.starts_with("HEAD"), "{}", &quoted[..40]);
        assert!(quoted.ends_with("TAIL"), "{}", &quoted[quoted.len() - 40..]);
        assert!(
            quoted.contains("bytes of the request omitted here"),
            "{quoted}"
        );
        assert!(
            quoted.len() < crate::conversation::MAX_INLINE_RESULT_BYTES + 200,
            "{}",
            quoted.len()
        );
    }

    /// A checkpoint's `scratchpad_read` reserves on the session's gauge for a result that lands in
    /// the checkpoint's own messages, never in the conversation. Whatever the compaction's outcome,
    /// the charge must not survive it, or the next turn's headroom and its check against the
    /// ceiling read a read that never happened.
    #[tokio::test]
    async fn a_checkpoints_reads_leave_no_reservation_behind() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            // The checkpoint turn reads a whole entry, then the checkpoint dies.
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "scratchpad_read".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "big"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            vec![MockEvent::Fail {
                message: "the checkpoint dies".to_string(),
            }],
            // So does the summarizer it falls back to, so the compaction fails outright.
            vec![MockEvent::Fail {
                message: "the summarizer dies".to_string(),
            }],
        ]));
        let (mut agent, store) =
            agent_with_checkpoint(Arc::clone(&provider) as Arc<dyn Provider>, true).await;
        agent.tool_registry = crate::tools::ToolRegistry::build_default(
            &crate::session::SessionMaterials {
                skills: crate::skills::SkillCache::disabled(),
                memories: crate::store::memory::MemoryStore::disabled(),
                ..crate::session::SessionMaterials::for_test(store.clone())
            },
            agent.cells(),
            &agent.options,
            crate::tools::subagent::no_children_for_test(),
        )
        .expect("registry");
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        store
            .save_scratchpad_entry(session_id, "big", &"x".repeat(100_000))
            .await
            .expect("save");
        let mut messages = Conversation::new();
        for round in 0..4 {
            messages.append(Message::user(format!("question {round}")));
            messages.append(Message::assistant_text(format!("answer {round}")));
        }

        agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect_err("both the checkpoint and the summarizer failed");
        assert_eq!(
            provider.completions().len(),
            3,
            "the read ran inside the checkpoint before anything failed"
        );
        assert_eq!(
            agent
                .cells()
                .context_reserved
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the checkpoint's read must not stay charged to the conversation"
        );
    }

    /// An automatic compaction stopped while its summary was being written does not ask again
    /// when the summary comes back with no text: the second request would be paid for and thrown
    /// away.
    #[tokio::test]
    async fn a_stopped_compaction_does_not_ask_again_for_an_empty_summary() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Sleep { ms: 300 },
                MockEvent::ThinkingDelta {
                    text: "considering".to_string(),
                },
                MockEvent::ThinkingComplete { opaque: None },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            vec![
                MockEvent::Text {
                    text: "the summary".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );
        let mut messages = conversation();
        let token = CancellationToken::new();
        // Fired once the summary has been asked for, so the stop lands inside the call however
        // long the way there takes.
        let stopper = tokio::spawn({
            let token = token.clone();
            let provider = provider.clone();
            async move {
                while provider.completions().is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                token.cancel();
            }
        });
        let outcome = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Reactive),
                token,
            )
            .await;
        stopper.await.expect("stopper");
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "{outcome:?}"
        );
        assert_eq!(provider.completions().len(), 1);
    }

    /// A compaction after a failed save compacts what the store holds: the message memory kept and
    /// the store never took is neither summarized nor kept, so the compaction does not save it
    /// after all beside the inbox items its failure offered again.
    #[tokio::test]
    async fn a_compaction_after_a_failed_save_compacts_what_the_store_holds() {
        use crate::conversation::Event;
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Text {
                text: "the summary".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
        let session = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session);
        let mut messages = conversation();
        for message in messages.as_slice() {
            store
                .save_event(session, &Event::Append(message.clone()), None)
                .await
                .expect("save");
        }
        messages.append(Message::user("never saved"));
        let noted: Result<()> = agent.note_save(Err(MekaError::Database("full".to_string())));
        assert!(noted.is_err());
        agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect("compacts");
        let summarized = provider.completions();
        assert!(
            !summarized
                .iter()
                .flatten()
                .any(|message| message.text_content() == "never saved"),
            "not summarized"
        );
        let rows = store.load_events(session).await.expect("rows");
        assert!(
            !rows.iter().any(|event| matches!(
                event,
                Event::Append(message) if message.text_content() == "never saved"
            )),
            "not kept"
        );
    }

    /// A stop that lands while the summary is asked for the second time ends the compaction as
    /// stopped, not as one whose summary came back empty.
    #[tokio::test]
    async fn a_compaction_stopped_while_asking_again_is_stopped_not_failed() {
        let thinking_only = |sleep: u64| {
            vec![
                MockEvent::Sleep { ms: sleep },
                MockEvent::ThinkingDelta {
                    text: "considering".to_string(),
                },
                MockEvent::ThinkingComplete { opaque: None },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ]
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            thinking_only(0),
            thinking_only(300),
        ]));
        let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );
        let mut messages = conversation();
        let token = CancellationToken::new();
        // Fired once the second request has been made, so the stop lands inside it.
        let stopper = tokio::spawn({
            let token = token.clone();
            let provider = provider.clone();
            async move {
                while provider.completions().len() < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                token.cancel();
            }
        });
        let outcome = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Reactive),
                token,
            )
            .await;
        stopper.await.expect("stopper");
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "{outcome:?}"
        );
        assert_eq!(provider.completions().len(), 2);
    }

    /// A summary that comes back with no text, all of it thinking, is asked for once more with
    /// the nudge a turn gets, its reply carried ahead of it; a second empty one fails the
    /// compaction rather than writing an empty summary.
    #[tokio::test]
    async fn a_summary_with_no_text_is_asked_for_once_more() {
        let thinking_only = || {
            vec![
                MockEvent::ThinkingDelta {
                    text: "considering".to_string(),
                },
                MockEvent::ThinkingComplete { opaque: None },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ]
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![thinking_only(), vec![
            MockEvent::Text {
                text: "the summary".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
        let mut messages = conversation();
        let record = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;
        assert!(record.written_summary.contains("the summary"), "{record:?}");
        let completions = provider.completions();
        assert_eq!(completions.len(), 2, "asked once more");
        let again = &completions[1];
        assert_eq!(
            again.last().and_then(Message::nudge).map(|(kind, _)| kind),
            Some(NudgeKind::VisibleReply),
            "the second request ends on the nudge: {again:?}"
        );
        assert!(
            again
                .iter()
                .rev()
                .nth(1)
                .is_some_and(|reply| reply.role == Role::Assistant),
            "the empty reply goes ahead of the nudge"
        );

        let provider = Arc::new(MockProvider::from_rounds(vec![
            thinking_only(),
            thinking_only(),
        ]));
        let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );
        let mut messages = conversation();
        let error = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect_err("two empty summaries fail it");
        assert!(error.to_string().contains("empty summary"), "{error}");
        assert_eq!(
            provider.completions().len(),
            2,
            "asked no more than once more"
        );
    }

    /// The summary goes out with the conversation's thinking, and only a rejection of a thinking
    /// block's signature, which Claude answers wherever it enforces its check since the summary
    /// has its own system prompt and no tools, sends it again without.
    #[tokio::test]
    async fn a_summary_rejected_over_a_thinking_signature_is_asked_again_without_the_thinking() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::FailInvalidRequest {
                message: crate::error::THINKING_BINDING_REJECTION_FOR_TEST.to_string(),
            }],
            vec![
                MockEvent::Text {
                    text: "the summary".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
        let mut messages = Conversation::new();
        for round in 0..6 {
            messages.append(Message::user(format!("question {round}")));
            messages.append(Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        parts: vec![crate::conversation::ReasoningPart::reasoning(format!(
                            "reasoning {round}"
                        ))],
                        opaque: Some(crate::conversation::OpaqueReasoning::Signed {
                            signature: format!("sig {round}"),
                        }),
                        provider_fields: None,
                    },
                    ContentBlock::Text {
                        text: format!("answer {round}"),
                        provider_fields: None,
                    },
                ],
                provider_fields: None,
            });
        }

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;
        assert_eq!(outcome.source, CompactionSource::Summarizer);
        assert!(the_summary_message(&messages).contains("the summary"));

        let sent = provider.completions();
        let carries_signed = |messages: &[Message]| {
            messages
                .iter()
                .any(|message| message.without_claude_thinking().is_some())
        };
        assert_eq!(sent.len(), 2, "the rejected summary and the one after it");
        assert!(carries_signed(&sent[0]), "sent with the thinking first");
        assert!(!carries_signed(&sent[1]), "and again without it");
    }

    /// A checkpoint rejected over a thinking block's signature carries on without the thinking
    /// rather than falling back to the summarizer, which writes no memory: its copy is its own, so
    /// the conversation is untouched.
    #[tokio::test]
    async fn a_checkpoint_rejected_over_a_thinking_signature_carries_on_without_the_thinking() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::FailInvalidRequest {
                message: crate::error::THINKING_BINDING_REJECTION_FOR_TEST.to_string(),
            }],
            replace_round("what I was doing", None),
        ]));
        let (agent, store) = agent_with_checkpoint(provider.clone(), true).await;
        let mut messages = Conversation::new();
        for round in 0..6 {
            messages.append(Message::user(format!("question {round}")));
            messages.append(Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        parts: vec![crate::conversation::ReasoningPart::reasoning(format!(
                            "reasoning {round}"
                        ))],
                        opaque: Some(crate::conversation::OpaqueReasoning::Signed {
                            signature: format!("sig {round}"),
                        }),
                        provider_fields: None,
                    },
                    ContentBlock::Text {
                        text: format!("answer {round}"),
                        provider_fields: None,
                    },
                ],
                provider_fields: None,
            });
        }

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;
        assert_eq!(outcome.source, CompactionSource::Checkpoint);
        assert!(the_summary_message(&messages).contains("what I was doing"));

        let sent = provider.completions();
        assert_eq!(sent.len(), 2, "the rejected round and the one after it");
        assert!(sent[0].iter().any(Message::carries_claude_thinking));
        assert!(!sent[1].iter().any(Message::carries_claude_thinking));
    }

    /// A summary rejected for another reason is not sent again without the thinking: that would
    /// cost the summary the reasoning for a rejection the thinking did not earn.
    #[tokio::test]
    async fn a_summary_rejected_for_another_reason_keeps_its_thinking() {
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::FailInvalidRequest {
                message: "API returned status 400 Bad Request: max_tokens too large".to_string(),
            },
        ]]));
        let (agent, store) = agent_with_checkpoint(provider.clone(), false).await;
        let mut messages = Conversation::new();
        messages.append(Message::user("a question"));
        messages.append(Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    parts: vec![crate::conversation::ReasoningPart::reasoning("reasoning")],
                    opaque: Some(crate::conversation::OpaqueReasoning::Signed {
                        signature: "sig".to_string(),
                    }),
                    provider_fields: None,
                },
                ContentBlock::Text {
                    text: "an answer".to_string(),
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        });
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );
        let error = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect_err("rejected");
        assert!(!error.rejects_thinking_signature(), "{error}");
        assert_eq!(provider.completions().len(), 1, "not sent again");
    }

    #[tokio::test]
    async fn checkpoint_summary_comes_from_the_tool_call() {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
            "what I was doing",
            None,
        )]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        assert_eq!(outcome.source, CompactionSource::Checkpoint);
        assert!(outcome.kept_recent);
        assert!(
            messages.len() > 1,
            "a tail should survive when keep_recent is left unset"
        );
        // The tail is written as copies the model reads after the boundary. This conversation
        // was never saved, so no row holds what they hold, and history says them as the only
        // record there is.
        let session = agent.cells().session_id.get().expect("a session");
        assert_eq!(
            store.load_view_events(session).await.expect("view").len(),
            messages.len()
        );
        assert_eq!(
            store.load_history(session).await.expect("history").len(),
            messages.len(),
            "the boundary and the copies"
        );
        assert!(
            messages.as_slice()[0]
                .wire_text()
                .contains("what I was doing"),
            "summary should be the tool argument, got {:?}",
            messages.as_slice()[0].wire_text()
        );
    }

    /// A checkpoint that ends on prose instead of a `context_replace` call is not trusted to have
    /// written a summary: the prose was an answer to the conversation as often as a summary when
    /// this was measured, and nothing can tell the two apart. The summarizer writes it instead.
    #[tokio::test]
    async fn a_checkpoint_that_never_submits_falls_back_to_the_summarizer() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("here is the state of things"),
            text_round("the summarizer's account"),
        ]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        assert_eq!(outcome.source, CompactionSource::Summarizer);
        let summary = messages.as_slice()[0].wire_text();
        assert!(summary.contains("the summarizer's account"), "{summary}");
        assert!(
            !summary.contains("here is the state of things"),
            "{summary}"
        );
    }

    /// A checkpoint that produces neither a call nor text must not lose the conversation; the
    /// standalone summarizer takes the next round.
    #[tokio::test]
    async fn checkpoint_producing_nothing_falls_back_to_the_summarizer() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            }],
            text_round("summarized separately"),
        ]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        assert_eq!(outcome.source, CompactionSource::Summarizer);
        assert!(
            messages.as_slice()[0]
                .wire_text()
                .contains("summarized separately")
        );
    }

    /// The emergency path runs after the provider rejected the request for being too large. A
    /// checkpoint turn re-sends that same conversation, so it would be rejected identically; the
    /// degraded summarizer is the only call that can still get through.
    #[tokio::test]
    async fn emergency_skips_the_checkpoint_even_when_it_is_enabled() {
        let provider = Arc::new(MockProvider::from_rounds(vec![text_round(
            "emergency summary",
        )]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Emergency),
        )
        .await;

        assert_eq!(outcome.source, CompactionSource::Summarizer);
    }

    #[tokio::test]
    async fn disabled_checkpoint_uses_the_summarizer_on_every_origin() {
        for origin in [
            CompactionTrigger::Reactive,
            CompactionTrigger::Proactive,
            CompactionTrigger::Manual,
            CompactionTrigger::Requested,
            CompactionTrigger::Retention,
        ] {
            let provider = Arc::new(MockProvider::from_rounds(vec![text_round("plain summary")]));
            let (agent, store) = agent_with_checkpoint(provider, false).await;
            let mut messages = conversation();

            let outcome = compact(&agent, &store, &mut messages, CompactRequest::new(origin)).await;

            assert_eq!(outcome.source, CompactionSource::Summarizer, "{origin:?}");
        }
    }

    /// Turning the page: the summary is all that is left, with no verbatim tail behind it.
    #[tokio::test]
    async fn keep_recent_false_leaves_only_the_summary() {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
            "the whole day",
            Some(false),
        )]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Requested),
        )
        .await;

        assert!(!outcome.kept_recent);
        assert_eq!(messages.len(), 1, "only the summary should remain");
    }

    /// A retention compaction keeps nothing verbatim whatever the checkpoint answers, and quotes
    /// no received message, where the same answer on any other origin keeps both.
    #[tokio::test]
    async fn a_retention_compaction_keeps_no_tail_and_no_quotes_whatever_the_checkpoint_says() {
        let mut outcomes = Vec::new();
        for origin in [CompactionTrigger::Retention, CompactionTrigger::Requested] {
            let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
                "the whole day",
                Some(true),
            )]));
            let (agent, store) = agent_with_checkpoint(provider, true).await;
            let mut messages = conversation();
            let outcome = compact(&agent, &store, &mut messages, CompactRequest {
                trigger: origin,
                instructions: None,
                keep_recent: Some(true),
                request_in_flight: None,
            })
            .await;
            assert_eq!(outcome.source, CompactionSource::Checkpoint, "{origin:?}");
            let summary = messages.as_slice()[0].wire_text();
            outcomes.push((
                outcome.kept_recent,
                messages.len(),
                summary.contains("[Messages received"),
            ));
        }
        let [retention, requested] = outcomes[..] else {
            unreachable!("two origins");
        };
        assert_eq!(
            retention,
            (false, 1, false),
            "summary alone, nothing quoted"
        );
        assert!(
            requested.0 && requested.1 > 1 && requested.2,
            "{requested:?}"
        );
    }

    /// The first request after a compaction says what set it going, and only that one: Claude
    /// Code clears its flag as it reads it.
    #[tokio::test]
    async fn the_request_after_a_compaction_reports_it_once() {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
            "summary", None,
        )]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();
        assert_eq!(agent.take_context_compacted(), None);

        compact(&agent, &store, &mut messages, CompactRequest {
            trigger: CompactionTrigger::Proactive,
            instructions: None,
            keep_recent: None,
            request_in_flight: None,
        })
        .await;

        assert_eq!(
            agent.take_context_compacted(),
            Some(crate::provider::CompactionKind::Auto)
        );
        assert_eq!(agent.take_context_compacted(), None);
    }

    /// A compaction arms the response the main thread last received for the main requests after
    /// it, a second compaction before any response opens carries the same one, and the turn's
    /// request after them names it, as Claude Code arms its own.
    #[tokio::test]
    async fn a_compaction_arms_the_response_before_it_for_the_main_requests_after() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            replace_round("first", None),
            replace_round("second", None),
            text_round("after"),
        ]));
        let (agent, store) = agent_with_checkpoint(provider.clone(), true).await;
        let before = crate::provider::MainResponse {
            message_id: Some("msg_01before".to_string()),
            turn_position: Some(crate::stats::TurnPosition {
                prompt_index: 2,
                turn_index: 2,
            }),
        };
        *crate::sync::lock(&agent.main_thread.last) = Some(before.clone());
        let armed = || crate::sync::lock(&agent.main_thread.before_compaction).clone();
        let mut messages = conversation();
        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;
        assert_eq!(armed(), Some(before.clone()));
        assert_eq!(*crate::sync::lock(&agent.main_thread.last), None, "taken");

        for message in conversation().as_slice() {
            messages.append(message.clone());
        }
        agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect("a second compaction");
        assert_eq!(
            armed(),
            Some(before.clone()),
            "no response came between the two"
        );

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("after".into(), Vec::new()).expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        let last = provider.streams().pop().expect("the turn's request");
        assert_eq!(last.response_before_compaction, Some(before));
    }

    /// The checkpoint handing back its summary is the compaction's own output, not a tool the
    /// session called, so the session's list does not gain `context_replace`.
    #[tokio::test]
    async fn a_checkpoint_s_submission_is_not_a_tool_the_session_called() {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
            "summary", None,
        )]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();
        let record = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;
        assert!(!record.checkpoint.is_empty(), "the checkpoint ran");
        assert!(
            agent.session_stats_snapshot().tools_used.is_empty(),
            "{:?}",
            agent.session_stats_snapshot().tools_used
        );
    }

    /// A compaction a person asks for keeps nothing verbatim unless they ask for a tail, whatever
    /// the checkpoint answers and whether one runs: they are starting the next stretch from the
    /// summary, which is what lets a switch to another provider send it nothing of the old one.
    /// Its record keeps their answer, which decides whether keeping none is a departure.
    #[tokio::test]
    async fn a_compaction_a_person_asks_for_keeps_a_tail_only_when_asked() {
        let summarized = || {
            vec![
                MockEvent::Text {
                    text: "summary".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ]
        };
        for (checkpoint, asked, kept) in [
            (true, None, false),
            (false, None, false),
            (true, Some(true), true),
        ] {
            let round = if checkpoint {
                replace_round("summary", Some(true))
            } else {
                summarized()
            };
            let provider = Arc::new(MockProvider::from_rounds(vec![round]));
            let (agent, store) = agent_with_checkpoint(provider, checkpoint).await;
            let mut messages = conversation();
            let outcome = compact(&agent, &store, &mut messages, CompactRequest {
                keep_recent: asked,
                ..CompactRequest::new(CompactionTrigger::Manual)
            })
            .await;
            assert_eq!(
                outcome.kept_recent, kept,
                "checkpoint {checkpoint}, asked {asked:?}"
            );
            assert_eq!(
                outcome.person_keeps_recent,
                Some(asked.unwrap_or(false)),
                "checkpoint {checkpoint}, asked {asked:?}"
            );
        }
    }

    /// A person's compaction after a turn that failed keeps nothing verbatim, the prompt that went
    /// unanswered included: whoever writes the summary reads that prompt with the rest, and the
    /// summary alone is what the next request carries.
    #[tokio::test]
    async fn a_compaction_a_person_asks_for_keeps_not_even_an_unanswered_prompt() {
        for checkpoint in [true, false] {
            let round = if checkpoint {
                replace_round("summary", Some(true))
            } else {
                text_round("summary")
            };
            let provider = Arc::new(MockProvider::from_rounds(vec![round]));
            let (agent, store) = agent_with_checkpoint(provider.clone(), checkpoint).await;
            let mut messages = conversation();
            messages.append(Message::user("the request that failed"));
            let outcome = compact(
                &agent,
                &store,
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
            )
            .await;
            assert!(!outcome.kept_recent, "checkpoint {checkpoint}");
            assert_eq!(messages.len(), 1, "checkpoint {checkpoint}");
            assert!(
                matches!(messages.as_slice()[0].content.as_slice(), [
                    ContentBlock::Summary { .. }
                ]),
                "checkpoint {checkpoint}: {:?}",
                messages.as_slice()
            );
            let read: Vec<Message> = provider
                .streams()
                .into_iter()
                .flat_map(|request| request.messages)
                .chain(provider.completions().into_iter().flatten())
                .collect();
            assert!(
                read.iter()
                    .any(|message| message.text_content().contains("the request that failed")),
                "checkpoint {checkpoint}: the summary covers the unanswered prompt: {read:?}"
            );
        }
    }

    /// The previous message and request ids name a response the request still carries.
    /// Summarizing it away clears both, the way a first request has neither; a kept tail keeps
    /// both.
    #[tokio::test]
    async fn a_compaction_that_summarizes_the_last_reply_forgets_its_ids() {
        for keep_recent in [false, true] {
            let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
                "summary",
                Some(keep_recent),
            )]));
            let (agent, store) = agent_with_checkpoint(provider, true).await;
            *crate::sync::lock(&agent.previous_message) = Some("msg_01last".to_string());
            *crate::sync::lock(&agent.previous_request) = Some("req_011last".to_string());
            let mut messages = conversation();

            let outcome = compact(&agent, &store, &mut messages, CompactRequest {
                trigger: CompactionTrigger::Requested,
                instructions: None,
                keep_recent: None,
                request_in_flight: None,
            })
            .await;

            assert_eq!(outcome.kept_recent, keep_recent);
            let expected = |id: &str| keep_recent.then(|| id.to_string());
            assert_eq!(
                *crate::sync::lock(&agent.previous_message),
                expected("msg_01last"),
                "keep_recent {keep_recent}"
            );
            assert_eq!(
                *crate::sync::lock(&agent.previous_request),
                expected("req_011last"),
                "keep_recent {keep_recent}"
            );
        }
    }

    /// A compaction's requests name the conversation's previous request and response, as a
    /// turn's do, through copies: what answers them moves neither of the conversation's slots.
    #[tokio::test]
    async fn a_compaction_s_requests_name_the_conversation_s_ids_without_moving_them() {
        let provider = Arc::new(MockProvider::from_rounds(vec![]));
        let (agent, _store) = agent_with_checkpoint(provider, true).await;
        *crate::sync::lock(&agent.previous_message) = Some("msg_01last".to_string());
        *crate::sync::lock(&agent.previous_request) = Some("req_011last".to_string());

        let attribution =
            agent.compaction_attribution(&CompactRequest::new(CompactionTrigger::Manual));
        assert_eq!(attribution.request_class(), Some("compaction"));
        assert!(
            attribution.is_conversation_turn(),
            "the compaction reports `diagnostics`"
        );
        assert_eq!(
            attribution.previous_message_id().as_deref(),
            Some("msg_01last")
        );
        assert_eq!(
            attribution.previous_request_id().as_deref(),
            Some("req_011last")
        );

        attribution.record_request_id("req_011compaction");
        crate::provider::record_message_id(
            attribution.previous_message.as_ref().expect("a copy"),
            "msg_01compaction",
        );
        assert_eq!(
            attribution.previous_request_id().as_deref(),
            Some("req_011compaction"),
            "the copy took the compaction's own answer"
        );
        assert_eq!(
            attribution.previous_message_id().as_deref(),
            Some("msg_01compaction")
        );
        assert_eq!(
            crate::sync::lock(&agent.previous_request).as_deref(),
            Some("req_011last"),
            "the conversation's request slot is untouched"
        );
        assert_eq!(
            crate::sync::lock(&agent.previous_message).as_deref(),
            Some("msg_01last"),
            "the conversation's message slot is untouched"
        );
    }

    /// A compaction's requests name the session of their conversation, as its turns' do, so the
    /// Claude subscription sees them as part of that session.
    #[tokio::test]
    async fn a_compaction_s_requests_name_the_session_of_their_conversation() {
        let provider = Arc::new(MockProvider::from_rounds(vec![]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let session = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session);

        let attribution =
            agent.compaction_attribution(&CompactRequest::new(CompactionTrigger::Manual));
        assert_eq!(attribution.root_session_id, Some(session));
    }

    /// `context_replace` knows more than the caller did, because it ran after reading the
    /// conversation, so its answer wins over the request's.
    #[tokio::test]
    async fn the_tools_tail_decision_overrides_the_requests() {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
            "still need the recent turns",
            Some(true),
        )]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();

        let outcome = compact(&agent, &store, &mut messages, CompactRequest {
            trigger: CompactionTrigger::Requested,
            instructions: None,
            keep_recent: Some(false),
            request_in_flight: None,
        })
        .await;

        assert!(outcome.kept_recent);
        assert!(messages.len() > 1);
    }

    /// The proactive trigger fires *after* this turn's user message is appended, so a
    /// checkpoint that blindly pushed its instruction would send two consecutive user turns.
    /// Anthropic rejects that, and `compact_session` swallows the error into the summarizer
    /// fallback, so the damage would be a permanently-degraded trigger and one warn line.
    #[tokio::test]
    async fn the_checkpoint_instruction_never_creates_two_user_turns() {
        let recorded = Arc::new(MockProvider::from_rounds(vec![replace_round("ok", None)]));
        let (agent, store) =
            agent_with_checkpoint(Arc::clone(&recorded) as Arc<dyn Provider>, true).await;
        let mut messages = conversation();
        // Exactly the shape the proactive path compacts in: a user message on the end.
        messages.append(Message::user("the request that pushed us over"));

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Proactive),
        )
        .await;

        // What the provider was actually handed, not a local reconstruction of it: an
        // assertion built from the test's own arithmetic passes just as happily when the
        // production path is reverted.
        let sent = recorded.completions();
        let sent = sent.first().expect("the checkpoint made a call");
        for pair in sent.windows(2) {
            assert!(
                !(pair[0].role == Role::User && pair[1].role == Role::User),
                "two consecutive user messages would be rejected by the provider"
            );
        }
        let last = sent.last().expect("non-empty");
        assert!(
            last.text_content().contains("Checkpoint"),
            "the instruction must be the last thing the model reads"
        );
        assert!(
            last.text_content()
                .contains("the request that pushed us over"),
            "merging must not drop the message it merged into"
        );
    }

    /// `keep_recent: false` is a bet that the checkpoint saved what mattered. When the
    /// checkpoint never ran, the bet was never placed, so discarding the tail on top of a
    /// truncated summary would turn one failure into permanent data loss.
    #[tokio::test]
    async fn a_failed_checkpoint_does_not_honor_keep_recent_false() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::Fail {
                message: "checkpoint call failed".to_string(),
            }],
            text_round("fallback summary"),
        ]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();

        let outcome = compact(&agent, &store, &mut messages, CompactRequest {
            trigger: CompactionTrigger::Requested,
            instructions: None,
            keep_recent: Some(false),
            request_in_flight: None,
        })
        .await;

        assert_eq!(outcome.source, CompactionSource::Summarizer);
        assert!(
            outcome.kept_recent,
            "a failed checkpoint must not also cost the verbatim tail"
        );
        assert!(messages.len() > 1);
    }

    /// The checkpoint runs when the window is nearly full, so an unbounded tool result would
    /// overflow the very request that is supposed to shrink it. A normal turn spills oversized
    /// results to the scratchpad; the checkpoint loop is not a turn, so it truncates instead.
    #[test]
    fn checkpoint_tool_results_are_bounded_like_a_normal_turn() {
        use crate::conversation::ToolResultContent;

        let limit = crate::conversation::MAX_INLINE_RESULT_BYTES;
        let bounded = bound_checkpoint_result(vec![ToolResultContent::Text {
            text: "x".repeat(limit * 3),
        }]);
        let ToolResultContent::Text { text } = &bounded[0] else {
            panic!("text in, text out");
        };
        assert!(text.len() < limit * 2, "still {} bytes", text.len());
        assert!(
            text.contains("truncated"),
            "the cut has to be visible to the model"
        );

        // Anything already within the limit is passed through untouched, so the common case
        // costs nothing and reads exactly as the tool wrote it.
        let small = bound_checkpoint_result(vec![ToolResultContent::Text {
            text: "short".to_string(),
        }]);
        let ToolResultContent::Text { text } = &small[0] else {
            panic!("text in, text out");
        };
        assert_eq!(text, "short");
    }

    /// A compaction must not inflate the turn count `/status` reports: it is work Meka did on
    /// its own, not a turn the user asked for. The matching "the tokens *are* billed" half
    /// lives in `crate::stats`, which can observe a non-zero usage the mock cannot produce.
    #[tokio::test]
    async fn compaction_is_not_counted_as_a_turn() {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round("done", None)]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();

        let before = agent.session_stats.snapshot();
        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;
        let after = agent.session_stats.snapshot();

        assert_eq!(
            after.turns, before.turns,
            "a compaction is not a turn the user asked for"
        );
        // The token half is asserted in `crate::stats`: `MockProvider` reports
        // `TokenUsage::default()`, so there is nothing here for a total to grow by.
    }

    /// The proactive trigger fires after this turn's user message is appended and before the
    /// first request is sent, so a `keep_recent: false` there would delete the request the model
    /// is about to answer, and it would answer the summary instead.
    #[tokio::test]
    async fn a_trailing_unanswered_request_is_never_discarded() {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
            "everything is covered",
            Some(false),
        )]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();
        messages.append(Message::user("refactor this to async"));

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Proactive),
        )
        .await;

        assert!(outcome.kept_recent, "the pending request must survive");
        let survived = messages
            .as_slice()
            .iter()
            .any(|message| message.text_content().contains("refactor this to async"));
        assert!(survived, "the user's unanswered request was compacted away");
    }

    /// A checkpoint that never called `context_replace` cannot have judged whether the tail is
    /// covered, so a `context_compact(keep_recent: false)` is not honored on its account: the
    /// summarizer's summary works from an excerpt, and discarding the tail on its strength would
    /// compound a fallback into data loss.
    #[tokio::test]
    async fn a_checkpoint_that_never_submits_keeps_the_tail_even_when_the_caller_asked_not_to() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("now let me save the last one"),
            text_round("the summarizer's account"),
        ]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();

        let outcome = compact(&agent, &store, &mut messages, CompactRequest {
            trigger: CompactionTrigger::Requested,
            instructions: None,
            keep_recent: Some(false),
            request_in_flight: None,
        })
        .await;

        assert_eq!(outcome.source, CompactionSource::Summarizer);
        assert!(
            outcome.kept_recent,
            "a stray sentence must not become the whole context"
        );
        assert!(messages.len() > 1);
    }

    // What compaction copies as it was written, and what it leaves to the summary.

    /// The newest that fit the budget, oldest first when read.
    #[test]
    fn retained_messages_are_the_newest_that_fit_returned_oldest_first() {
        let head = vec![
            Message::user("first rule: stay polite"),
            Message::assistant_text("noted"),
            Message::user("second rule: answer in French"),
            Message::assistant_text("noted"),
            Message::user("third rule: no acronyms"),
            Message::assistant_text("noted"),
        ];
        // The section's own frame is paid for first, then the entries as rendered.
        let two_messages = crate::tokens::estimate_text(&retained_section(&[]))
            + crate::tokens::estimate_text("> second rule: answer in French")
            + crate::tokens::estimate_text("> third rule: no acronyms");

        let retained = retained_messages(&head, None, two_messages);

        assert_eq!(retained, vec![
            "> second rule: answer in French".to_string(),
            "> third rule: no acronyms".to_string(),
        ]);
    }

    /// The one that overflows the budget keeps its beginning and says where it was cut.
    #[test]
    fn the_message_that_overflows_the_budget_keeps_its_head() {
        let head = vec![
            Message::user("a".repeat(400)),
            Message::assistant_text("ok"),
            Message::user("the newest"),
        ];
        let budget = crate::tokens::estimate_text(&retained_section(&[]))
            + crate::tokens::estimate_text("> the newest")
            + 40;

        let retained = retained_messages(&head, None, budget);

        assert_eq!(retained.len(), 2, "{retained:?}");
        assert!(retained[0].starts_with("> aaaa"), "{}", retained[0]);
        assert!(
            retained[0].ends_with("> [... cut here; the archive holds all of it ...]"),
            "{}",
            retained[0]
        );
        assert!(retained[0].len() < 400, "{}", retained[0]);
        assert_eq!(retained[1], "> the newest");
    }

    /// Blank lines around a message are quoted as nothing, since a quote mark on an empty line
    /// carries nothing, and a cut keeps what it has when it lands on one.
    #[test]
    fn blank_lines_around_a_message_are_not_quoted() {
        assert_eq!(quote_lines("a line\n\n\n"), "> a line");
        assert_eq!(quote_lines("\n\na line"), "> a line");
        let head = vec![Message::user(format!("\n\n{}", "b".repeat(400)))];
        let budget = crate::tokens::estimate_text(&retained_section(&[])) + 40;

        let retained = retained_messages(&head, None, budget);

        assert_eq!(retained.len(), 1, "{retained:?}");
        assert!(retained[0].starts_with("> bbbb"), "{}", retained[0]);
        assert!(
            retained[0].ends_with("> [... cut here; the archive holds all of it ...]"),
            "{}",
            retained[0]
        );
    }

    /// A first split that fell under the split's minimum summarizes everything but the trailing
    /// prompt, and the cut second split can then land on a boundary whose head holds no received
    /// message. An empty section costs nothing, so the first split stands and the late message is
    /// still copied.
    #[test]
    fn the_first_split_stands_when_the_cut_one_would_copy_nothing() {
        let mut messages = Conversation::new();
        messages.append(summary_message(format!(
            "{COMPACTION_SUMMARY_PREFIX}\n\nan old summary"
        )));
        for _ in 0..3 {
            messages.append(assistant_tool_use());
            messages.append(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call-1".to_string(),
                    content: vec![crate::conversation::ToolResultContent::Text {
                        text: "x".repeat(6_000),
                    }],
                    is_error: false,
                    display: None,
                }],
                provider_fields: None,
            });
        }
        messages.append(Message::user("a rule stated late"));
        messages.append(Message::assistant_text("noted"));
        messages.append(Message::user("the trailing prompt"));
        let view = messages.as_slice();
        let window = 40_000;
        let (_, cut_tail) = compute_compaction_split(view, compaction_tail_budget(window));
        assert!(
            cut_tail.len() >= 4 && cut_tail.len() < view.len() - 1,
            "the fixture must make the cut split land above the minimum: {}",
            cut_tail.len()
        );

        let (head, tail, retained) = split_and_retain(
            view,
            Kept::Recent,
            true,
            Some("the trailing prompt"),
            window,
        );

        assert_eq!(retained, vec!["> a rule stated late".to_string()]);
        assert_eq!(tail.len(), 1, "everything but the prompt is summarized");
        assert_eq!(head.len() + tail.len(), view.len());
    }

    /// What enters the window is the quoted rendering, two bytes more per line than the words, so
    /// that is what the budget is spent on: a message of many short lines costed by its words
    /// alone would be admitted whole and overrun the budget by the quoting of every line.
    #[test]
    fn a_message_is_costed_as_rendered() {
        let many_lines = (0..80).map(|_| "a line").collect::<Vec<_>>().join("\n");
        let head = vec![Message::user(many_lines.clone())];
        let frame = crate::tokens::estimate_text(&retained_section(&[]));
        let as_rendered = crate::tokens::estimate_text(&quote_lines(&many_lines));
        let by_words = crate::tokens::estimate_text(&many_lines);
        assert!(as_rendered > by_words + 20, "{as_rendered} vs {by_words}");
        // Room for the words but not for the rendering.
        let budget = frame + by_words + 10;

        let retained = retained_messages(&head, None, budget);

        assert_eq!(retained.len(), 1, "{retained:?}");
        assert!(
            retained[0].ends_with("> [... cut here; the archive holds all of it ...]"),
            "costed by its words, the message was admitted whole: {}",
            retained[0]
        );
    }

    /// Text Meka wrote in a user message's place was not sent by anyone, and an earlier summary's
    /// quotes are not quoted again; an inbox item is kept with the header that says who sent it,
    /// even when it rode a tool-result message.
    #[test]
    fn only_what_a_person_sent_is_retained() {
        let relayed = "[Message from alice, arrived 10:00]\nplease call me".to_string();
        let head = vec![
            summary_message(format!(
                "{COMPACTION_SUMMARY_PREFIX}\n\nolder summary\n\n{RETAINED_MESSAGES_HEADER}\n> \
                 quoted before\n{RETAINED_MESSAGES_END}"
            )),
            Message::assistant_text("continuing"),
            Message {
                role: Role::User,
                content: vec![ContentBlock::HarnessNote {
                    note: "something Meka said".to_string(),
                }],
                provider_fields: None,
            },
            Message::assistant_text("ok"),
            Message::nudge_message(
                crate::conversation::NudgeKind::VisibleReply,
                crate::conversation::THINKING_ONLY_NUDGE,
            ),
            Message::assistant_text("sorry"),
            Message::user("   \n  "),
            Message::assistant_text("nothing to answer"),
            Message {
                role: Role::User,
                content: vec![
                    ContentBlock::ToolResult {
                        tool_use_id: "t1".to_string(),
                        content: Vec::new(),
                        is_error: false,
                        display: None,
                    },
                    ContentBlock::Text {
                        text: relayed.clone(),
                        provider_fields: None,
                    },
                ],
                provider_fields: None,
            },
            Message::assistant_text("will do"),
        ];

        let retained = retained_messages(&head, None, 10_000);

        assert_eq!(retained, vec![quote_lines(&relayed)]);
    }

    /// The request a running turn is answering is quoted by its own section, so it is not copied
    /// here as well.
    #[test]
    fn the_request_in_flight_is_not_retained_twice() {
        let head = vec![
            Message::user("an earlier question"),
            Message::assistant_text("an answer"),
            Message::user("the request being answered"),
        ];

        let retained = retained_messages(&head, Some("the request being answered"), 10_000);

        assert_eq!(retained, vec!["> an earlier question".to_string()]);
    }

    /// The live failure: a rule stated in a later turn that the summary left out. Whatever the
    /// summary says, the rule is in the summary message as written, quoted under the header the
    /// index knows, oldest first, and the directive says the quoted messages were handled.
    #[tokio::test]
    async fn a_rule_the_summary_left_out_is_still_in_the_summary_message_as_written() {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round(
            "a summary that forgot the rule",
            Some(false),
        )]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();
        let rule = "One more rule: the flag must be spelled --quiet with no -q short form.";
        messages.append(Message::user(rule));
        messages.append(Message::assistant_text("Noted."));

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        assert_eq!(outcome.source, CompactionSource::Checkpoint);
        let summary = messages.as_slice()[0].wire_text();
        assert!(summary.contains(&format!("> {rule}")), "{summary}");
        assert!(
            summary.contains("The messages quoted above are there for their wording"),
            "{summary}"
        );
        let start = summary.find(RETAINED_MESSAGES_HEADER).expect("header");
        let end = summary.find(RETAINED_MESSAGES_END).expect("end");
        let section = &summary[start..end];
        let earlier = section
            .find("user 4")
            .expect("the message before the rule fits too");
        let late = section.find(rule).expect("the rule");
        assert!(earlier < late, "oldest first: {section}");
        assert!(
            !summary[end..].contains(rule),
            "quoted once, in the section: {summary}"
        );
    }

    /// The next compaction copies from what was said since the last one, never from the summary
    /// it replaces: a summary's own quotes are not quoted again, so the section does not grow
    /// with each pass.
    #[tokio::test]
    async fn a_summary_s_own_quotes_are_not_quoted_again() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            replace_round("first summary", Some(false)),
            replace_round("second summary", Some(false)),
        ]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();
        messages.append(Message::user("a rule stated late"));
        messages.append(Message::assistant_text("noted"));
        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;
        messages.append(Message::user("a question after the first compaction"));
        messages.append(Message::assistant_text("an answer"));

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        let summary = messages.as_slice()[0].wire_text();
        assert_eq!(
            summary.matches(RETAINED_MESSAGES_HEADER).count(),
            1,
            "{summary}"
        );
        assert!(
            summary.contains("> a question after the first compaction"),
            "{summary}"
        );
        assert!(!summary.contains("> a rule stated late"), "{summary}");
        assert!(
            !summary.contains(&format!("> {COMPACTION_SUMMARY_PREFIX}")),
            "{summary}"
        );
    }

    /// A worker's brief is the request in flight and a long tool loop has no message of anyone's
    /// in its head, so there is nothing to copy; the tail then keeps the whole verbatim budget
    /// rather than paying for an empty section.
    #[test]
    fn the_tail_keeps_the_whole_verbatim_budget_when_there_is_nothing_to_copy() {
        let prompt = "the brief";
        // One brief, then rounds small enough that the two budgets keep different numbers of
        // them.
        let mut messages = Conversation::new();
        messages.append(Message::user(prompt));
        for round in 0..60 {
            messages.append(assistant_tool_use());
            messages.append(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "call-1".to_string(),
                    content: vec![crate::conversation::ToolResultContent::Text {
                        text: format!("result {round} {}", "x".repeat(300)),
                    }],
                    is_error: false,
                    display: None,
                }],
                provider_fields: None,
            });
        }
        let view = messages.as_slice();
        let window = 40_000;

        let (head, tail, retained) =
            split_and_retain(view, Kept::Recent, true, Some(prompt), window);

        assert!(retained.is_empty(), "{retained:?}");
        let (_, full_tail) =
            compute_compaction_split(view, crate::session::compaction_verbatim_budget(window));
        assert_eq!(tail.len(), full_tail.len());
        let (_, cut_tail) = compute_compaction_split(view, compaction_tail_budget(window));
        assert!(tail.len() > cut_tail.len(), "the tail was cut for nothing");
        assert_eq!(head.len() + tail.len(), view.len());
    }

    /// When there is something to copy, its share comes out of the tail, not on top of it, so
    /// what a compaction carries past the boundary stays the size it always was.
    #[test]
    fn copying_messages_takes_its_share_from_the_tail() {
        let mut messages = conversation();
        messages.append(Message::user("a rule stated late"));
        messages.append(Message::assistant_text("noted"));
        let view = messages.as_slice();
        let window = 40_000;

        let (head, tail, retained) = split_and_retain(view, Kept::Recent, true, None, window);

        assert!(!retained.is_empty());
        let (_, cut_tail) = compute_compaction_split(view, compaction_tail_budget(window));
        assert_eq!(tail.len(), cut_tail.len());
        assert_eq!(head.len() + tail.len(), view.len());
        assert_eq!(
            compaction_retained_budget(window) + compaction_tail_budget(window),
            crate::session::compaction_verbatim_budget(window)
        );
    }

    /// The checkpoint is the one moment the agent can save what is about to be destroyed, so it
    /// has to see all of it. A request cut to the newest messages would have the agent summarize
    /// a conversation whose opening brief it was never shown.
    #[tokio::test]
    async fn the_checkpoint_sees_the_whole_conversation() {
        let recorded = Arc::new(MockProvider::from_rounds(vec![replace_round("ok", None)]));
        let (agent, store) =
            agent_with_checkpoint(Arc::clone(&recorded) as Arc<dyn Provider>, true).await;
        let mut messages = alternating_turns(150);
        let full = messages.len();

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        let sent = recorded.completions();
        let sent = sent.first().expect("the checkpoint made a call");
        // Every message, plus the instruction as a message of its own since the conversation ends
        // on an assistant turn.
        assert_eq!(
            sent.len(),
            full + 1,
            "the checkpoint was handed a cut conversation"
        );
        assert_eq!(sent[0].text_content(), "question 0");
    }

    /// The seed that stands in for a measurement after a compaction has to count what the
    /// measurement counts. The summary alone reads as a few percent of the window while the system
    /// prompt and tool schemas still occupy what they did, and the model's next `context_check`
    /// would plan against room it does not have.
    #[tokio::test]
    async fn the_gauge_after_a_compaction_counts_the_fixed_overhead() {
        let provider = Arc::new(MockProvider::from_rounds(vec![replace_round("ok", None)]));
        let (agent, store) = agent_with_checkpoint(provider as Arc<dyn Provider>, true).await;
        agent
            .cells()
            .context_overhead
            .store(12_000, std::sync::atomic::Ordering::Relaxed);
        let mut messages = conversation();

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;

        let seeded = agent
            .cells()
            .context_tokens
            .load(std::sync::atomic::Ordering::Relaxed);
        let conversation_alone = crate::tokens::estimate_messages(messages.as_slice());
        assert_eq!(
            seeded,
            conversation_alone + 12_000,
            "the seed must carry the overhead the measurement it replaces carried"
        );
    }

    /// An edit changes a memory as durably as a write does, so a checkpoint's report names the
    /// memories it edited with the ones it wrote, each once however many calls touched it.
    #[tokio::test]
    async fn a_checkpoint_reports_each_memory_it_wrote_or_edited_once() {
        let call = |id: &str, name: &str, memory: &str| {
            vec![
                MockEvent::ToolUseStart {
                    id: id.to_string(),
                    name: name.to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": memory}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ]
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            call("call-1", "memory_write", "a"),
            call("call-2", "memory_edit", "a"),
            call("call-3", "memory_edit", "b"),
            replace_round("summary", None),
        ]));
        let registry = crate::tools::ToolRegistry::new();
        for name in ["memory_write", "memory_edit"] {
            registry
                .register(Arc::new(StubTool {
                    name: name.to_string(),
                    calls: Default::default(),
                }))
                .expect("register stub");
        }
        let (agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        let mut messages = conversation();

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;

        assert_eq!(outcome.source, CompactionSource::Checkpoint);
        assert_eq!(outcome.memories_written, ["a", "b"]);
    }

    /// A checkpoint runs unattended and can call `memory_write`, which overwrites a note in
    /// place, durably and instance-wide. With approvals on, a call above the level is a
    /// question for the user, and the checkpoint has to ask it the way dispatch does rather
    /// than run the write because nobody was watching. At `none` every tool is above the
    /// level, so every checkpoint write is a question.
    #[tokio::test]
    async fn approvals_are_honored_inside_the_checkpoint() {
        use crate::frontend::{PermissionOutcome, testing::RecordingFrontend};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "memory_write".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "note", "description": "d"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            replace_round("summary after a refusal", None),
        ]));
        let frontend = Arc::new(RecordingFrontend::with_permission(PermissionOutcome::Deny));
        // A registry that actually holds `memory_write`, so the call resolves and reaches the
        // gate. Against an empty registry it would fall through to "not available during a
        // checkpoint" and the test would assert nothing.
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(StubTool {
                name: "memory_write".to_string(),
                calls: Default::default(),
            }))
            .expect("register stub");
        let (mut agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        agent.cells.frontend = frontend.clone();
        agent.cells.permission = SharedPermission::new(
            crate::permission::Permission::None,
            crate::permission::EnabledPermissions::ALL,
        )
        .with_approvals(true);
        let mut messages = conversation();

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;

        // The denial is a tool error, not a dead end: the checkpoint carries on and still
        // submits, so a refused write costs a note rather than the whole summary.
        assert_eq!(outcome.source, CompactionSource::Checkpoint);
        assert_eq!(
            frontend.permission_requests(),
            vec!["memory_write".to_string()],
            "the write must be gated, and `context_replace` must not be"
        );
        assert!(
            outcome.memories_written.is_empty(),
            "a denied write must not be reported as written"
        );
    }

    /// The permission is read at each tool call, not once when the checkpoint began. A user
    /// who drops the level during the checkpoint means the next call, and a snapshot taken
    /// eight round trips earlier let `memory_write` run at `none`.
    #[tokio::test]
    async fn the_checkpoint_reads_the_permission_at_each_call() {
        let calls: Arc<std::sync::Mutex<Vec<SeenCall>>> = Default::default();
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                // Long enough for the level to drop while the round is in flight.
                MockEvent::Sleep { ms: 80 },
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "memory_write".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "note", "description": "d"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            replace_round("summary after a refusal", None),
        ]));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(StubTool {
                name: "memory_write".to_string(),
                calls: Arc::clone(&calls),
            }))
            .expect("register stub");
        let (mut agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        agent.cells.permission = SharedPermission::new(
            crate::permission::Permission::Read,
            crate::permission::EnabledPermissions::ALL,
        );
        let permission = agent.cells.permission.clone();
        let mut messages = conversation();

        let (outcome, ()) = tokio::join!(
            compact(
                &agent,
                &store,
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
            ),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                permission
                    .try_set(crate::permission::Permission::None)
                    .expect("none is enabled");
            }
        );

        assert_eq!(outcome.source, CompactionSource::Checkpoint);
        assert!(
            calls.lock().expect("calls").is_empty(),
            "a call admitted at `read` must not run once the level is `none`"
        );
    }

    /// The checkpoint door applies the rule dispatch does: a call the level alone refuses is not
    /// put to the user, whose yes could not matter, and the checkpoint carries on with the refusal
    /// as that call's result.
    #[tokio::test]
    async fn a_checkpoint_call_the_level_alone_refuses_is_not_asked_about() {
        use crate::frontend::{PermissionOutcome, testing::RecordingFrontend};

        struct RefusedAtLevel;

        #[async_trait::async_trait]
        impl crate::tools::Tool for RefusedAtLevel {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "memory_write".to_string(),
                    description: "fixture".to_string(),
                    parameters: serde_json::json!({"type": "object", "properties": {}}),
                    ..Default::default()
                }
            }

            fn required_permission(&self) -> crate::permission::Permission {
                crate::permission::Permission::Workspace
            }

            async fn refusal_at_level(
                &self,
                level: crate::permission::Permission,
                _input: &serde_json::Value,
            ) -> Option<crate::tools::ToolOutput> {
                (level != crate::permission::Permission::Unrestricted).then(|| {
                    crate::tools::ToolOutput::text("refused at this level".to_string(), true)
                })
            }

            async fn execute(
                &self,
                _input: serde_json::Value,
                _context: crate::tools::ToolContext,
            ) -> Result<crate::tools::ToolOutput> {
                panic!("a call refused at the level must not run");
            }
        }

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "memory_write".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "note"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            replace_round("summary after a refusal", None),
        ]));
        // Would allow, so a prompt that reached it would run the tool and hit the panic above.
        let frontend = Arc::new(RecordingFrontend::with_permission(PermissionOutcome::Allow));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(RefusedAtLevel))
            .expect("register fixture");
        let (mut agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        agent.cells.frontend = frontend.clone();
        agent.cells.permission = SharedPermission::new(
            crate::permission::Permission::Read,
            crate::permission::EnabledPermissions::ALL,
        )
        .with_approvals(true);
        let mut messages = conversation();

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Manual),
        )
        .await;

        assert_eq!(outcome.source, CompactionSource::Checkpoint);
        assert!(
            frontend.permission_requests().is_empty(),
            "nobody is asked about a call the level refuses anyway: {:?}",
            frontend.permission_requests()
        );
    }

    /// Each checkpoint call is told as it finishes, under the compaction's id and its place, ahead
    /// of the compaction's own end: what it wrote stays written whether or not the compaction
    /// lands, as here, where the summarizer the checkpoint fell back to fails.
    #[tokio::test]
    async fn a_checkpoint_tells_each_call_as_it_finishes() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "memory_write".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "note"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("noted"),
            vec![MockEvent::Fail {
                message: "the summarizer failed".to_string(),
            }],
        ]));
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(StubTool {
                name: "memory_write".to_string(),
                calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            }))
            .expect("register stub");
        let (mut agent, store) = agent_with_registry_and_checkpoint(provider, registry).await;
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn crate::frontend::Frontend>;
        let mut messages = conversation();
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );

        let result = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Requested),
                CancellationToken::new(),
            )
            .await;
        assert!(result.is_err(), "{result:?}");

        let events = frontend.events();
        let compaction = events
            .iter()
            .find_map(|event| match event {
                FrontendEvent::CompactionStarted { id, .. } => Some(id.clone()),
                _ => None,
            })
            .expect("the compaction opens");
        let told = events
            .iter()
            .position(|event| {
                matches!(event, FrontendEvent::CheckpointCallCompleted { id, name, is_error, .. }
                    if *id == crate::frontend::checkpoint_call_id(&compaction, 1)
                        && name == "memory_write"
                        && !is_error)
            })
            .unwrap_or_else(|| panic!("the write is told: {events:?}"));
        let failed = events
            .iter()
            .position(|event| matches!(event, FrontendEvent::CompactionFailed { .. }))
            .expect("the failure is announced");
        assert!(
            told < failed,
            "as it finishes, not when the compaction ends: {events:?}"
        );
    }

    /// The checkpoint is the longest thing compaction does, and with approvals on it can block
    /// on a human. A bare token with no signal source would make Ctrl+C a no-op, which
    /// `run_turn_interruptible` documents as the bug to avoid.
    #[tokio::test]
    async fn an_interrupt_ends_the_checkpoint_and_falls_back() {
        let provider = Arc::new(MockProvider::from_rounds(vec![text_round("fallback")]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );

        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let outcome = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                cancellation,
            )
            .await
            .expect("compaction still completes");

        // Interrupting the checkpoint must not fail the compaction: the user asked for the
        // checkpoint to stop, not for the window to stay full.
        assert_eq!(outcome.source, CompactionSource::Summarizer);
    }

    /// A stop that lands while the checkpoint's reply is still being generated drops that reply
    /// rather than waiting it out, and the summarizer then does the job, as it does for a stop
    /// that lands between rounds. The mock's slept reply stands in for one still being generated.
    #[tokio::test]
    async fn an_interrupt_drops_a_checkpoint_reply_still_being_generated() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Sleep { ms: 3000 },
                MockEvent::Text {
                    text: "never delivered".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("fallback"),
        ]));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );

        let cancellation = crate::agent::TurnCancellation::new();
        let stop = tokio::spawn({
            let cancellation = cancellation.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                cancellation.cancel(crate::turn::CancelReason::Client);
            }
        });
        let started = std::time::Instant::now();
        let outcome = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                cancellation.token().clone(),
            )
            .await
            .expect("compaction still completes");
        stop.await.expect("the stop landed");
        assert_eq!(outcome.source, CompactionSource::Summarizer);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "the stop must drop the checkpoint's reply, not wait for it: {:?}",
            started.elapsed()
        );
    }

    /// A stop during the summarizer's call of a compaction a person asked for does not cut it:
    /// the summary is what they asked for, so the call runs to its answer and the window shrinks.
    /// The reply is held on a gate the test opens only once the compaction has been polled after
    /// the stop, so a call the stop cut would have ended by then.
    #[tokio::test]
    async fn a_stop_during_the_summary_of_a_compaction_a_person_asked_for_does_not_cut_it() {
        let gate = CancellationToken::new();
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Hold { gate: gate.clone() },
            MockEvent::Text {
                text: "the summary".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let (agent, store) =
            agent_with_checkpoint(Arc::clone(&provider) as Arc<dyn Provider>, false).await;
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );
        let mut messages = conversation();
        let cancellation = CancellationToken::new();
        let stop = async {
            while provider.completions().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            cancellation.cancel();
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            gate.cancel();
        };
        let (outcome, ()) = tokio::join!(
            agent.compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Manual),
                cancellation.clone(),
            ),
            stop
        );
        let record = outcome.expect("the summary is still written");
        assert_eq!(record.source, CompactionSource::Summarizer);
        assert!(the_summary_message(&messages).contains("the summary"));
    }

    /// An automatic compaction that finds its token fired ends before the summarizer is asked.
    /// The checkpoint answers a fired token with `Ok(None)`, which must not hand the
    /// conversation to the summarizer: its request would go out under a token already fired.
    #[tokio::test]
    async fn an_interrupt_before_the_summarizer_costs_no_request() {
        let provider = Arc::new(MockProvider::from_rounds(vec![text_round("unwanted")]));
        let (agent, store) =
            agent_with_checkpoint(Arc::clone(&provider) as Arc<dyn Provider>, false).await;
        let mut messages = conversation();
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );

        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let error = agent
            .compact_session(
                &mut messages,
                CompactRequest::new(CompactionTrigger::Reactive),
                cancellation,
            )
            .await
            .expect_err("a fired token ends an automatic compaction");

        assert!(matches!(error, MekaError::Interrupted), "{error:?}");
        assert!(
            provider.completions().is_empty(),
            "the summarizer must not have been called"
        );
    }

    /// A redaction the summarizer's request reports is counted on the session like one during
    /// a turn, or `/status` under-reports on exactly the largest requests Meka sends.
    #[tokio::test]
    async fn a_redaction_during_compaction_is_counted() {
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Redaction {
                images: 3,
                bytes: 6_000_000,
                positions: Vec::new(),
            },
            MockEvent::Text {
                text: "summary".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let (agent, store) = agent_with_checkpoint(provider, false).await;
        let mut messages = conversation();

        compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        let snapshot = agent.session_stats_snapshot();
        assert_eq!(snapshot.redactions, 1);
        assert_eq!(snapshot.redacted_images, 3);
        assert_eq!(snapshot.redacted_bytes, 6_000_000);
    }

    /// A model that never submits must not compact forever. The cap ends the loop, and the run
    /// still yields a summary, from the summarizer, rather than failing. The text each round
    /// opened with is exactly what must not become the summary: it is a sentence about work in
    /// progress, cut off by the cap.
    #[tokio::test]
    async fn the_iteration_cap_ends_a_checkpoint_that_never_submits() {
        let mut rounds = Vec::new();
        for index in 0..CHECKPOINT_MAX_ITERATIONS {
            rounds.push(vec![
                MockEvent::Text {
                    text: format!("thinking {index}"),
                },
                MockEvent::ToolUseStart {
                    id: format!("call-{index}"),
                    name: "memory_write".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "note"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ]);
        }
        rounds.push(text_round("the summarizer's account"));
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let (agent, store) = agent_with_checkpoint(provider, true).await;
        let mut messages = conversation();

        let outcome = compact(
            &agent,
            &store,
            &mut messages,
            CompactRequest::new(CompactionTrigger::Reactive),
        )
        .await;

        assert_eq!(outcome.source, CompactionSource::Summarizer);
        let summary = messages.as_slice()[0].wire_text();
        assert!(!summary.contains("thinking 7"), "{summary}");
        // The registry here is empty, so `memory_write` was refused as unavailable and nothing
        // may be claimed as written.
        assert!(outcome.memories_written.is_empty());
    }

    /// Compaction rewrites the head of the conversation; every subsequent one summarizes the
    /// previous summary. The count is what tells the model how far from the original it is.
    #[tokio::test]
    async fn each_compaction_advances_the_generation() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("first"),
            text_round("second"),
        ]));
        let (agent, store) = agent_with_checkpoint(provider, false).await;
        agent.cells().session_id.set(
            store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create session"),
        );
        let mut messages = conversation();

        assert_eq!(
            agent
                .compaction_generation(agent.session_id().expect("session"))
                .await,
            0
        );
        for expected in 1..=2 {
            agent
                .compact_session(
                    &mut messages,
                    CompactRequest::new(CompactionTrigger::Manual),
                    CancellationToken::new(),
                )
                .await
                .expect("compaction");
            assert_eq!(
                agent
                    .compaction_generation(agent.session_id().expect("session"))
                    .await,
                expected
            );
        }

        // The database is the authority the in-memory counter is seeded from, and
        // `prune_compacted_events` has already dropped the earlier boundary from the log.
        assert_eq!(
            store
                .count_compactions(agent.session_id().expect("session"))
                .await
                .expect("count"),
            2
        );
    }

    #[test]
    fn a_checkpoint_recommends_only_the_tools_in_its_request() {
        let request = CompactRequest::new(CompactionTrigger::Manual);
        for names in [vec![], vec!["memory_write"], vec![
            "scratchpad_write",
            "conversation_search",
        ]] {
            let available =
                prompt::AvailableTools::new(names.iter().map(|name| (*name).to_string()));
            let text = checkpoint_instruction(&request, &available);
            assert!(text.contains("context_replace"));
            for name in [
                "memory_write",
                "scratchpad_write",
                "conversation_search",
                "conversation_read",
            ] {
                assert_eq!(text.contains(name), names.contains(&name), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn every_compaction_restores_live_state_only_after_its_save_succeeds() {
        for origin in [
            CompactionTrigger::Manual,
            CompactionTrigger::Requested,
            CompactionTrigger::Reactive,
            CompactionTrigger::Proactive,
            CompactionTrigger::Emergency,
        ] {
            let temporary = tempfile::tempdir().expect("tempdir");
            let path = temporary.path().join("meka.db");
            let body = "history ".repeat(600);
            let provider = Arc::new(MockProvider::from_rounds(
                (0..5)
                    .map(|_| text_round(&body))
                    .chain([
                        text_round("A task summary."),
                        text_round("A task summary."),
                        text_round("continued"),
                    ])
                    .collect(),
            ));
            let (mut agent, store) =
                crate::agent::tests::agent_at_for_test(provider.clone(), &path).await;
            agent
                .tool_registry
                .register(Arc::new(StubTool {
                    name: "memory_read".into(),
                    calls: Arc::new(std::sync::Mutex::new(Vec::new())),
                }))
                .expect("memory tool");
            agent.memories =
                store.memory_store(true, crate::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
            let note = |body: &str| crate::store::memory::WriteRequest {
                name: "standing-note".into(),
                description: Some("Current constraints".into()),
                priority: Some(0),
                tags: None,
                body: Some(body.into()),
                load: Some(crate::memory::Load::Inline),
                ..crate::store::memory::WriteRequest::default()
            };
            agent
                .memories
                .write(note("INITIAL CONSTRAINT"))
                .await
                .expect("memory");
            let mut messages = Conversation::new();
            for _ in 0..5 {
                agent
                    .run_turn(
                        &mut messages,
                        TurnInput::from_parts(body.clone(), Vec::new()).expect("prompt"),
                        crate::agent::TurnCancellation::new(),
                    )
                    .await
                    .expect("turn");
            }
            let session_id = agent.session_id().expect("session");
            let before_world = agent.last_rendered_world.read().await.clone();
            let before_events = serde_json::to_value(messages.events()).expect("events");
            agent
                .memories
                .write(note("CURRENT CONSTRAINT"))
                .await
                .expect("changed memory");
            store
                .save_scratchpad_entry(session_id, "working-notes", "saved work")
                .await
                .expect("scratchpad");
            agent.set_provider(crate::provider::ResolvedProfile {
                provider: provider.clone(),
                profile: "test-profile".into(),
                context_window: 40_000,
                vision: false,
                max_output_tokens: None,
            });
            // The write fails after context collection, so advancing the snapshot before
            // persistence would claim the model received the new constraint even though
            // the rewrite rolls back.
            let database = rusqlite::Connection::open(&path).expect("connection");
            database.execute_batch("CREATE TRIGGER refuse_boundary BEFORE INSERT ON messages
                WHEN NEW.kind = 'compact_boundary' BEGIN SELECT RAISE(FAIL, 'fixture refusal'); END;")
                .expect("trigger");
            agent
                .compact_session(
                    &mut messages,
                    CompactRequest {
                        // A person's compaction keeps a tail only when asked for one.
                        keep_recent: (origin == CompactionTrigger::Manual).then_some(true),
                        ..CompactRequest::new(origin)
                    },
                    CancellationToken::new(),
                )
                .await
                .expect_err("the boundary write fails");
            assert_eq!(*agent.last_rendered_world.read().await, before_world);
            assert_eq!(
                serde_json::to_value(messages.events()).expect("events"),
                before_events
            );
            database
                .execute_batch("DROP TRIGGER refuse_boundary")
                .expect("remove trigger");
            let outcome = agent
                .compact_session(
                    &mut messages,
                    CompactRequest {
                        // A person's compaction keeps a tail only when asked for one.
                        keep_recent: (origin == CompactionTrigger::Manual).then_some(true),
                        ..CompactRequest::new(origin)
                    },
                    CancellationToken::new(),
                )
                .await
                .expect("compaction");
            assert!(outcome.kept_recent, "the fixture exercises a retained tail");
            let summary = messages.as_slice()[0].wire_text();
            for text in [
                "CURRENT CONSTRAINT",
                "[Permission context]",
                "Image input: disabled",
                "working-notes",
            ] {
                assert!(
                    summary.contains(text),
                    "{origin:?}: missing {text}: {summary}"
                );
            }
            assert!(!summary.contains("INITIAL CONSTRAINT"), "{summary}");
            assert!(
                !summary.contains("[Context budget]"),
                "the old occupancy is not current"
            );
            let restored_world = agent
                .read_world_snapshot(session_id, agent.cells.permission.get())
                .await;
            assert_eq!(
                *agent.last_rendered_world.read().await,
                Some(restored_world)
            );
            agent
                .run_turn(
                    &mut messages,
                    TurnInput::from_parts("continue".into(), Vec::new()).expect("prompt"),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect("next turn");
            let requests = provider.streams();
            let opening = requests
                .last()
                .expect("next request")
                .messages
                .last()
                .expect("opening")
                .wire_text();
            assert!(
                !opening.contains("[Memory]"),
                "unchanged world state is not repeated: {opening}"
            );
        }
    }
}
