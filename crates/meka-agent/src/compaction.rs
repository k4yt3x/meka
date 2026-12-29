//! Compaction and the checkpoint turn that precedes it: what is summarized, where the split falls,
//! and what the model is asked to save first.

use meka_base::{
    conversation::{
        CompactionRecord, CompactionSource, CompactionTrigger, NudgeKind, THINKING_ONLY_NUDGE,
    },
    text::quote_lines,
};
use meka_tools::session::{
    CompactRequest, SUMMARY_SHAPE, compaction_retained_budget, compaction_tail_budget,
    compaction_verbatim_budget,
};

use super::*;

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
/// along with the history; a boundary only at user messages keeps a whole turn or none of it. The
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
        let candidate = tail_tokens.saturating_add(meka_base::tokens::estimate_message(message));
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

/// The section of a summary message that quotes the request a running turn is answering, every
/// line quoted as a received message's are, so a line of the request shaped like one of the
/// summary's headings cannot be read as one.
fn request_section(words: &str) -> String {
    format!(
        "\n\n[The request this turn is answering, as the user wrote it]\n\n{}",
        quote_lines(&quote_request(words))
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
    let limit = meka_base::conversation::MAX_INLINE_RESULT_BYTES;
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
    let mut remaining =
        budget.saturating_sub(meka_base::tokens::estimate_text(&retained_section(&[])));
    for message in head.iter().rev() {
        let blocks: Vec<&str> = received_blocks(message)
            .into_iter()
            .filter(|block| request != Some(*block))
            .collect();
        if blocks.is_empty() {
            continue;
        }
        let quoted = quote_lines(&blocks.join("\n\n"));
        let cost = meka_base::tokens::estimate_text(&quoted);
        if cost <= remaining {
            remaining -= cost;
            selected.push(quoted);
            continue;
        }
        // The one that overflows keeps its head: a rule is stated at the top of a pasted document
        // more often than at its end, and the archive keeps all of it either way. The archive
        // rather than a tool by name, since a worker may lack the tool that reads it.
        let cut_marker = "> [... cut here; the archive holds all of it ...]";
        let room = remaining.saturating_sub(meka_base::tokens::estimate_text(cut_marker));
        let end = meka_base::tokens::estimated_prefix_within(&quoted, room);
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
    checkpoint: Vec<meka_base::conversation::RecordedMessage>,
    summarizer: Vec<meka_base::conversation::RecordedMessage>,
}

/// Cap a checkpoint tool result at the size a normal turn would allow inline.
///
/// A normal turn spills anything larger to the scratchpad
/// ([`meka_tools::scratchpad::persist_oversized_results`]), but that runs in `run_turn` and the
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
    content: Vec<meka_base::conversation::ToolResultContent>,
) -> Vec<meka_base::conversation::ToolResultContent> {
    use meka_base::conversation::ToolResultContent;

    let limit = meka_base::conversation::MAX_INLINE_RESULT_BYTES;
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
        self.compact(
            messages,
            request,
            cancellation,
            None,
            uuid::Uuid::new_v4(),
            None,
            None,
        )
        .await
    }

    /// [`Self::compact_session`] run by a turn ahead of its opening, whose summary's context
    /// states `permission`, the level the turn's row records and its opening will state: the turn
    /// reads its level once, so no block of the turn's opening speaks of a newer level than the
    /// one that follows it.
    pub(super) async fn compact_ahead_of_the_opening(
        &self,
        messages: &mut Conversation,
        request: CompactRequest,
        cancellation: CancellationToken,
        permission: meka_base::permission::Permission,
    ) -> Result<CompactionRecord> {
        self.compact(
            messages,
            request,
            cancellation,
            None,
            uuid::Uuid::new_v4(),
            Some(permission),
            None,
        )
        .await
    }

    /// [`Self::compact_session`] under an id the caller minted, in a ledger the caller keeps: the
    /// runtime's session runs a compaction between turns as a turn of its own and settles one
    /// whose task died from that ledger, as it settles a turn ([`Self::settle_dead_turn`]).
    pub async fn compact_between_turns(
        &self,
        messages: &mut Conversation,
        request: CompactRequest,
        cancellation: &crate::TurnCancellation,
        id: uuid::Uuid,
        ledger: crate::ledger::TurnLedger,
    ) -> Result<CompactionRecord> {
        let compacted = self
            .compact(
                messages,
                request,
                cancellation.token().clone(),
                Some(cancellation),
                id,
                None,
                Some(ledger.clone()),
            )
            .await;
        // Only once the compaction has returned, as a turn's run marks it: a task aborted or
        // dropped mid-compaction leaves the ledger saying there is a turn to settle.
        ledger.mark_settled();
        compacted
    }

    /// The compaction every door runs; `stopped_by`, when the caller has one, says why a stop
    /// came, for the row of a compaction that is its own turn, `permission`, when the caller
    /// has read the level already, is the one the summary's context states, and `ledger`, when
    /// the caller keeps one, is where a compaction that is its own turn is recorded.
    #[allow(
        clippy::too_many_arguments,
        reason = "the compaction's conversation, request, stop and its reason, id, level and ledger"
    )]
    async fn compact(
        &self,
        messages: &mut Conversation,
        request: CompactRequest,
        cancellation: CancellationToken,
        stopped_by: Option<&crate::TurnCancellation>,
        id: uuid::Uuid,
        permission: Option<meka_base::permission::Permission>,
        ledger: Option<crate::ledger::TurnLedger>,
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
            self.open_compaction_turn(session_id, id, ledger).await;
        }
        let outcome = self
            .compact_announced(session_id, messages, request, cancellation, id, permission)
            .await;
        // Every position a reload left known accepted up to is gone with the old shape.
        if outcome.is_ok() {
            let mut from = meka_base::sync::lock(&self.unaccepted_from);
            if from.is_some() {
                *from = Some(SUSPECT_FLOOR_AFTER_REWRITE);
            }
        }
        if own_turn {
            let reason = stopped_by.and_then(crate::TurnCancellation::reason);
            self.close_compaction_turn(&outcome, reason).await;
        }
        outcome
    }

    /// Open the row of a compaction run between turns, and make it the turn every row written
    /// until it ends names. Best-effort like every turn's row: one that could not be written costs
    /// the compaction its bookkeeping, not its run. Recorded in `ledger` when the caller keeps
    /// one, else in a ledger of its own.
    async fn open_compaction_turn(
        &self,
        session_id: Uuid,
        id: uuid::Uuid,
        ledger: Option<crate::ledger::TurnLedger>,
    ) {
        *meka_base::sync::lock(&self.current_turn) = Some(id);
        let ledger = ledger.unwrap_or_default();
        ledger.begin(id, Vec::new());
        *meka_base::sync::lock(&self.ledger) = Some(ledger.clone());
        let permission = self.cells.permission.get();
        ledger.opening_the_row(
            session_id,
            meka_base::turn::TurnSource::Compaction,
            permission,
        );
        let recorded = match self
            .journal
            .open_turn(
                session_id,
                id,
                meka_base::turn::TurnSource::Compaction,
                permission,
                self.store.clock().now(),
            )
            .await
        {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!("failed to record the compaction's turn: {error}");
                false
            }
        };
        ledger.row_written(recorded);
    }

    /// Close the row [`Self::open_compaction_turn`] opened with how the compaction ended and what
    /// it spent, through the door every turn's ending goes through, and say the spend as a turn
    /// that finished says its own.
    async fn close_compaction_turn(
        &self,
        outcome: &Result<CompactionRecord>,
        reason: Option<meka_base::turn::CancelReason>,
    ) {
        let Some(ledger) = self.turn_ledger() else {
            tracing::warn!("a compaction's turn ended with no ledger to close it from");
            return;
        };
        let ended = outcome.as_ref().map(CompactionRecord::last_stop);
        let (_, spent) = self
            .close_from_ledger(&ledger, ended, reason, self.serving_fallback())
            .await;
        if outcome.is_ok() {
            self.cells.events.emit(EngineEvent::TokenUsage(spent)).await;
        }
    }

    /// Count what a compaction's call spent: in the session's totals, which take it without a
    /// turn, and toward the row of the turn it runs in.
    fn record_compaction_spend(&self, usage: &meka_base::stats::TokenUsage) {
        self.session_stats.record_untracked_tokens(usage);
        self.in_ledger(|ledger| ledger.add_compaction(usage));
    }

    /// The compaction itself, which the session's observers see open and close under `id`.
    async fn compact_announced(
        &self,
        session_id: Uuid,
        messages: &mut Conversation,
        request: CompactRequest,
        cancellation: CancellationToken,
        id: uuid::Uuid,
        permission: Option<meka_base::permission::Permission>,
    ) -> Result<CompactionRecord> {
        // Announced to the session's observers before any request is made, since the checkpoint
        // turn is up to eight round trips long and a client with a compaction entry shows it
        // running; whichever way this ends, the event that closes it names the same id.
        let id = id.to_string();
        let trigger = request.trigger;
        self.cells
            .events
            .emit(EngineEvent::CompactionStarted {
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
                permission,
                &mut progress,
            )
            .await
        {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                // A compaction given up because its turn has nothing left to open on was
                // stopped, as one a stop ends is: it failed at nothing.
                let interrupted = matches!(error, MekaError::Interrupted | MekaError::EmptyPrompt);
                let recorded = meka_base::error::RecordedFailure::of(&error);
                // On record whatever it did: its rounds ran and the memories they wrote stay
                // written. Not in the view, which it leaves as it was.
                let failure = meka_base::conversation::FailedCompaction {
                    trigger,
                    memories_written: progress.memories_written,
                    checkpoint: progress.checkpoint,
                    summarizer: progress.summarizer,
                    error: (!interrupted).then(|| recorded.clone()),
                };
                if let Err(save_error) = self
                    .save_event(
                        session_id,
                        &meka_base::conversation::Event::CompactionFailed(failure),
                    )
                    .await
                {
                    tracing::warn!("failed to record the compaction that failed: {save_error}");
                }
                self.cells
                    .events
                    .emit(EngineEvent::CompactionFailed {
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
    /// persisted boundary, announced to the session's observers under `compaction_id`.
    #[allow(
        clippy::too_many_arguments,
        reason = "the compaction's session, conversation, request, stop, id, level and progress"
    )]
    async fn replace_with_summary(
        &self,
        session_id: Uuid,
        messages: &mut Conversation,
        request: CompactRequest,
        cancellation: CancellationToken,
        compaction_id: &str,
        permission: Option<meka_base::permission::Permission>,
        // Owned by the caller rather than returned, because a `memory_write` is durable the moment
        // it runs and the compaction can still fail or be canceled afterwards; returned by value
        // it would be dropped on exactly those paths, and the record would not say what was done.
        progress: &mut CompactionProgress,
    ) -> Result<CompactionRecord> {
        let compaction_kind = meka_provider::CompactionKind::from(request.trigger);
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
        // call site cannot cause it by picking a different one.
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
            // none is kept, whatever the checkpoint answered, an unanswered prompt included.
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
            meka_tools::checklist::replay_checklist_over(baseline, &to_summarize)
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
        // the same level: the one the caller read already, when it has.
        let permission = permission.unwrap_or_else(|| self.cells.permission.get());
        let world = self.read_world_snapshot(session_id, permission).await;
        let post_context = self
            .build_post_compact_context(session_id, &world, permission)
            .await;
        // The summary shows the list as it stands, from the cell; the boundary above carries it
        // as it stood before the tail.
        let live_checklist = self.cells.checklist.get();
        let reported =
            meka_tools::checklist::reported_tasks(&self.store, session_id, &live_checklist).await;

        let mut context_message = format!("{COMPACTION_SUMMARY_PREFIX}\n\n{}", summary_text.trim());
        // Before the request section, so the message reads in the order things happened: what was
        // received and handled, then the request still being answered.
        if !retained.is_empty() {
            context_message.push_str(&retained_section(&retained));
        }
        // The request the running turn is answering, when the split took it into the head: quoted
        // as the user wrote it, for the reason the split keeps a trailing prompt verbatim. A turn
        // that carries on against a paraphrase of its own task drifts from it, and an agent then
        // spends rounds in the archive recovering the wording its own summary has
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
                meka_base::checklist::format_checklist(&live_checklist, &reported).trim_end()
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

        // Snapshot every load the log holds, so the `CompactBoundary` event carries them forward:
        // a wire that appends declares a loaded tool whatever became of its exchange, and after
        // the boundary the snapshot is all the log knows of the loads before it.
        //
        // Read from the events and not from the materialized slice: a slice scan sees only
        // `tool_load` exchanges still standing in the current view, and
        // `DegradeTier::ToolExchanges` empties a refused call in place while a previous compaction
        // replaces everything before it with a summary that names nothing. A short snapshot would
        // be made permanent by `prune_compacted_events`.
        //
        // Recorded whatever this profile's wire does: every other wire reads its loads off the
        // view and never asks for the snapshot, and a session moved onto an appending profile
        // later needs every load the log knows.
        let loaded_tools_snapshot: std::collections::BTreeSet<String> =
            meka_tools::load_tool::loaded_in_the_log(messages)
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

        // The write below is what carries to disk an opening no save of its own took, and with it
        // the words of the items the opening read. One taken back since is left out of the copy
        // the tail keeps: asked here, past the summary's request, where a turn waits longest.
        let to_keep = match self.kept_without_items_taken_back(to_keep).await {
            Ok(kept) => kept,
            Err(nothing_left) => {
                report_checkpoint_memories(&progress.memories_written);
                return Err(nothing_left);
            }
        };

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
            .find(|e| matches!(e, meka_base::conversation::Event::CompactBoundary { .. }))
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
        //
        // An opening no save of its own took reaches the disk here, in the summary or among what
        // is kept, and with it the report of the outcomes it carries: delivered in this write.
        let reported = self.outcomes_of_the_unsaved_prompt();
        if let Err(error) = self
            .journal
            .save_compaction(
                session_id,
                &boundary_event,
                &to_keep,
                &reported,
                self.current_turn(),
            )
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
        // In the same stretch as the rows' commit, ahead of every await that follows it, so a
        // task that dies after the rewrite reached the disk has its ledger say so.
        self.in_ledger(crate::ledger::TurnLedger::log_rewritten);

        // Pre-boundary events are now fully superseded and already persisted; drop them so the
        // in-memory log doesn't grow unbounded across repeated compactions.
        messages.prune_compacted_events();

        // The conversation was rewritten under the agent: every marker indexed by its old shape
        // goes, here rather than at the call sites so `/compact` and both auto-compact paths are
        // covered by construction. Since `context_compact` drains mid-turn this also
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

        // Announced after everything is persisted and the counters are settled, so an observer
        // acting on it (an SSE client reading the context again) cannot see a half-applied
        // compaction. Every trigger reaches here, including the automatic ones nobody asked for,
        // which are exactly the ones a remote client would otherwise never learn about.
        // Read back rather than reusing the counter above: when the cache was `GENERATION_UNKNOWN`
        // the bump was skipped, and only this call goes to the database for the true figure, which
        // now includes the boundary just saved.
        let reported_generation = self.compaction_generation(session_id).await;
        self.cells
            .events
            .emit(EngineEvent::Compacted {
                id: compaction_id.to_string(),
                record: record.clone(),
                generation: reported_generation,
            })
            .await;
        if self.role.is_root() {
            *meka_base::sync::lock(&self.context_compacted) = Some(compaction_kind);
        }
        self.arm_response_before_compaction(response_before_compaction);

        Ok(record)
    }

    /// `kept`, the tail a compaction is about to write, with the running turn's opening built
    /// again without the items taken back since the opening read them, when no save of its own
    /// took the opening: this compaction's write is then what carries it into the conversation,
    /// and what was taken back, a withdrawal answered as made, is not carried there. An opening a
    /// save took carries its items stamped, which a withdrawal refuses. [`MekaError::EmptyPrompt`]
    /// when nothing is left of the opening without them: its turn has nothing to open on, and
    /// writes no compaction for it. A read of an item that fails takes nothing back.
    async fn kept_without_items_taken_back(&self, mut kept: Vec<Message>) -> Result<Vec<Message>> {
        let Some(prompt) = self.turn_ledger().and_then(|ledger| ledger.prompt()) else {
            return Ok(kept);
        };
        if prompt.saved || prompt.inbox_ids.is_empty() {
            return Ok(kept);
        }
        // The opening as the turn appended it, which a kept tail ends on: its blocks are known
        // one for one only while it reads so.
        let Some(opening) = kept.last_mut().filter(|last| **last == prompt.message) else {
            return Ok(kept);
        };
        let inbox = self.store.inbox_store();
        let mut taken_back = Vec::new();
        for id in &prompt.inbox_ids {
            match inbox.get(*id).await {
                Ok(Some(item)) if item.withdrawn_at.is_some() && item.appended_at.is_none() => {
                    taken_back.push(*id);
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!("failed to read inbox item {id} ahead of a compaction: {error}");
                }
            }
        }
        if taken_back.is_empty() {
            return Ok(kept);
        }
        *opening =
            super::turn::opening_without_items(&prompt.message, &prompt.inbox_ids, &taken_back)
                .ok_or(MekaError::EmptyPrompt)?;
        Ok(kept)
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
    fn compaction_attribution(&self, request: &CompactRequest) -> meka_provider::Attribution {
        let copy_of = |slot: &Arc<std::sync::Mutex<Option<String>>>| {
            Some(Arc::new(std::sync::Mutex::new(
                meka_base::sync::lock(slot).clone(),
            )))
        };
        meka_provider::Attribution {
            worker: self.worker_identity(),
            previous_request: copy_of(&self.previous_request),
            previous_message: copy_of(&self.previous_message),
            session_id: self.cells.session_id.get(),
            root_session_id: self.root_session_id(),
            compaction: Some(meka_provider::CompactionKind::from(request.trigger)),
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
        // The compaction the checkpoint is for, which names each call the observers are shown.
        compaction_id: &str,
        // Accumulated in the caller's buffer rather than returned, so a checkpoint that writes a
        // memory and *then* fails or is canceled still reports what landed on disk.
        memories_written: &mut Vec<String>,
        // Accumulated the same way, so the rounds a checkpoint ran before it failed are shown
        // with the compaction the summarizer then completed.
        rounds: &mut Vec<meka_base::conversation::RecordedMessage>,
    ) -> Result<Option<Checkpoint>> {
        let attribution = self.compaction_attribution(request);
        // The request carries what the turn's own builder sends from the same loaded set, so its
        // prefix is the turn's and the prompt cache holds. The checkpoint's allow-list is narrower
        // and is enforced at dispatch, through `admitted`.
        let rebuild = || self.request_tools(messages);
        let admitted: std::collections::HashMap<String, Arc<dyn meka_tools::Tool>> = self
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
            let tools = self.request_tools(messages);
            let completed = loop {
                match self
                    .complete_with_retry(
                        "the checkpoint's provider call",
                        CompletionRequest::new(
                            &system_prompt,
                            &checkpoint_messages,
                            &tools.active.definitions,
                        )
                        .with_deferred_tools(&tools.active.deferred_definitions)
                        .attributed(meka_provider::Attribution {
                            tools_used: self.session_stats.tools_used(),
                            ..attribution.clone()
                        }),
                        Some(&rebuild),
                        &cancellation,
                        &cancellation,
                    )
                    .await
                {
                    // The tools a fallback was sent are not kept: a checkpoint's calls are of
                    // its own allow-list, which holds no deferred tool to be loaded first.
                    Ok((completed, _)) => break completed,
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
            let meka_provider::Completion {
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
            rounds.push(meka_base::conversation::RecordedMessage {
                message: assistant_message.clone(),
                reply: Some(self.reply_record(Some(stop), None, model, &usage, response_fields)),
            });

            type CheckpointCall = (
                String,
                String,
                serde_json::Value,
                Option<meka_base::conversation::UnparsedArguments>,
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
                // told to the observers nor put aside.
                let hands_in_the_summary = name == "context_replace";
                // The id a host shows the call under, counted over the calls it shows.
                let shown_as = if hands_in_the_summary {
                    tool_use_id.clone()
                } else {
                    place += 1;
                    meka_base::ports::checkpoint_call_id(compaction_id, place)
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
                        super::dispatch::catch_tool_panic(
                            &name,
                            self.run_admitted_call(
                                tool,
                                super::dispatch::ResolvedCall {
                                    tool_call_id: &shown_as,
                                    name: &name,
                                    input: &input,
                                    unparsed: unparsed.as_ref(),
                                },
                                &attribution,
                                cancellation.clone(),
                                door,
                            ),
                        )
                        .await
                    }
                    // Names the constraint rather than reporting the tool as missing, which would
                    // read as "Meka has no such tool" and invite the model to look for a synonym.
                    None => meka_tools::ToolOutput::failed(format!(
                        "'{name}' is not available during a checkpoint. A checkpoint can save what \
                         already happened, not do more work. Save what must last, then call \
                         `context_replace`."
                    )),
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
                    && let Some(entry) = meka_tools::scratchpad::requested_entry(&input)
                    && let Err(error) = meka_tools::scratchpad::save_to_named_entry(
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
                        .events
                        .emit(EngineEvent::CheckpointCallCompleted {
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
            rounds.push(meka_base::conversation::RecordedMessage::unrecorded(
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
    /// This is the compaction mechanism for the two cases the checkpoint turn cannot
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
        replies: &mut Vec<meka_base::conversation::RecordedMessage>,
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
                    completed => break completed.map(|(completed, _)| completed),
                }
            };
            let meka_provider::Completion {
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

            // The reply's parts a blank line apart, as a reader reads them. A part of whitespace
            // alone says nothing, as in a turn's reply, so a reply of nothing else is no summary.
            let summary_text = summary_message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text, .. } if !meka_base::text::is_blank(text) => {
                        Some(text.as_str())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            let stop_reason = stop.reason;
            let explanation = stop.said_explanation().map(str::to_string);
            replies.push(meka_base::conversation::RecordedMessage {
                message: summary_message.clone(),
                reply: Some(self.reply_record(Some(stop), None, model, &usage, response_fields)),
            });
            if !summary_text.is_empty() {
                // The profile's thinking shares the output cap with the summary, so a cap that
                // leaves little room past the thinking ends the summary early.
                if stop_reason == meka_base::conversation::StopReason::MaxTokens {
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
                // With what the provider said about the stop, when it said: a summary its
                // safeguards declined is empty for that reason.
                return Err(MekaError::Provider(match explanation {
                    Some(explanation) => {
                        format!("provider returned an empty summary: {explanation}")
                    }
                    None => "provider returned an empty summary".to_string(),
                }));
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
        permission: meka_base::permission::Permission,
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
            &prompt::AvailableTools::new(self.tool_registry.offered_tool_names()),
        )
    }
}

#[cfg(test)]
mod tests;
