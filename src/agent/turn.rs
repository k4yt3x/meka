//! One turn of the loop: admission, the streaming rounds against the provider, and what the turn
//! settles to. Everything here runs under a held session lock.

use super::*;
use crate::{conversation::PromptRetention, session::CompactRequest, turn::CancelReason};

/// How an [`Agent::run_turn`] invocation finished cleanly: the class of its last reply's stop, and
/// on a refusal the model's own words. A stop is `Err(MekaError::Interrupted)` instead, so the
/// success path holds only turns that ran to an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnOutcome {
    pub(crate) stop_reason: StopReason,
    /// On a refusal, the words the model refused in: the refusal it returned, else the text it
    /// wrote before the stop. `None` when it wrote nothing.
    pub(crate) refusal_text: Option<String>,
}

impl TurnOutcome {
    /// A turn whose last reply stopped as `stop_reason` and carried no refusal.
    pub(crate) const fn of(stop_reason: StopReason) -> Self {
        Self {
            stop_reason,
            refusal_text: None,
        }
    }

    /// A turn that ended on `reply`, which stopped as `stop_reason`.
    pub(crate) fn of_reply(stop_reason: StopReason, reply: &Message) -> Self {
        let refusal_text = (stop_reason == StopReason::Refusal)
            .then(|| reply.refusal_words())
            .flatten();
        Self {
            stop_reason,
            refusal_text,
        }
    }
}
/// The inbox items a turn's opening took, told to the driver that opened the turn. They are the
/// items it handed in as they are by then: a fire an occurrence joined meanwhile has another id.
/// What a stop or a failure deals with afterwards is what the opening took, not what the driver
/// read. Empty until the turn opens, and for one that ends before it does.
#[derive(Debug, Clone, Default)]
pub(crate) struct OpenedOn(Arc<std::sync::Mutex<Vec<Uuid>>>);

impl OpenedOn {
    /// The ids the opening took, in the order its message carries them.
    pub(crate) fn ids(&self) -> Vec<Uuid> {
        crate::sync::lock(&self.0).clone()
    }

    fn record(&self, ids: &[Uuid]) {
        *crate::sync::lock(&self.0) = ids.to_vec();
    }
}

/// Whether `item`, waiting now, is one of the items `handed_in` to a turn: the same item, or a fire
/// among them under the id an occurrence that joined it has given it since. A join keeps the item's
/// age, so the same schedule and the same `created_at` are the same fire; one queued after the fire
/// handed in was withdrawn is another fire, which the turn was not opened on.
pub(crate) fn stands_for_any(
    item: &crate::inbox::InboxItem,
    handed_in: &[crate::inbox::InboxItem],
) -> bool {
    use crate::inbox::InboxOrigin;
    handed_in.iter().any(|given| {
        given.id == item.id
            || (given.created_at == item.created_at
                && matches!(
                    (&given.origin, &item.origin),
                    (InboxOrigin::Fire(given), InboxOrigin::Fire(waiting))
                        if given.schedule_id == waiting.schedule_id
                ))
    })
}

/// What a turn is asked. Either a prompt somebody typed (a user, a spawning agent), the inbox
/// items a driver opens it on, or a batch of finished background work that earned a turn of its
/// own, with the images attached, whether the prompt is withdrawn if the turn fails, and the
/// outcomes riding ahead of it. Built by every host and every out-of-band driver alike, so the
/// join into one user message and the retention rule live here and nowhere else.
pub(crate) struct TurnInput {
    prompt: Prompt,
    images: Vec<ImageSource>,
    retention: PromptRetention,
    /// Finished background work folded in ahead of the prompt, already claimed.
    riding: Vec<crate::task::BackgroundTask>,
    /// Inbox items carried after the words. Empty from every host door, and the turn then reads
    /// what is waiting for itself once it knows its session, so no door can forget; a driver
    /// that opens a turn on items it already read hands them over here instead.
    inbox: Vec<crate::inbox::InboxItem>,
    /// Where the driver that handed items in is told which the opening took.
    opened_on: OpenedOn,
    /// Who opens the turn. Each door sets its own; a turn opened on fires alone is a schedule's,
    /// since its words are typed by nobody.
    origin: crate::turn::TurnSource,
    /// The id the turn's row and every event about it carry. Minted here, and replaced by a host
    /// that announces the turn under an id of its own, so the feed and the rows agree.
    turn_id: Uuid,
}

enum Prompt {
    /// What somebody sent, as the blocks the turn's message carries them in: typed words, an
    /// invocation, the resources an editor attached among the words, in the order sent. Empty
    /// for a turn opened on images or inbox items alone.
    Sent(Vec<ContentBlock>),
    Outcomes(Vec<crate::task::BackgroundTask>),
}

impl TurnInput {
    /// A typed prompt. Blank text with no image is refused with [`MekaError::EmptyPrompt`]: it
    /// costs a provider round-trip to produce nothing, and the model cannot tell it from a prompt
    /// whose content went missing. This is the one check; no host repeats it ahead of the call.
    pub(crate) fn from_parts(
        prompt: String,
        images: Vec<ImageSource>,
    ) -> crate::error::Result<Self> {
        if prompt.trim().is_empty() && images.is_empty() {
            return Err(MekaError::EmptyPrompt);
        }
        let words = if prompt.is_empty() {
            Vec::new()
        } else {
            vec![ContentBlock::Text {
                text: prompt,
                provider_fields: None,
            }]
        };
        Ok(Self {
            prompt: Prompt::Sent(words),
            images,
            retention: PromptRetention::Keep,
            riding: Vec::new(),
            inbox: Vec::new(),
            opened_on: OpenedOn::default(),
            origin: crate::turn::TurnSource::Client,
            turn_id: Uuid::new_v4(),
        })
    }

    /// What was sent as blocks: an editor's words and the resources attached among them in its
    /// order, an invocation from [`crate::skills::invocation`] or an MCP prompt. Refused when it
    /// holds nothing but blank words and no image, for the reason [`Self::from_parts`] refuses
    /// blank text.
    pub(crate) fn sent(
        parts: Vec<ContentBlock>,
        images: Vec<ImageSource>,
    ) -> crate::error::Result<Self> {
        let says_something = parts.iter().any(|part| match part {
            ContentBlock::Text { text, .. } => !crate::text::is_blank(text),
            _ => true,
        });
        if !says_something && images.is_empty() {
            return Err(MekaError::EmptyPrompt);
        }
        Ok(Self {
            prompt: Prompt::Sent(parts),
            images,
            retention: PromptRetention::Keep,
            riding: Vec::new(),
            inbox: Vec::new(),
            opened_on: OpenedOn::default(),
            origin: crate::turn::TurnSource::Client,
            turn_id: Uuid::new_v4(),
        })
    }

    /// A turn opened on inbox items alone, by a driver that found the session idle with them
    /// waiting: a schedule's turn when every item is a fire, a peer's otherwise. Refused empty for
    /// the reason [`Self::from_parts`] refuses blank words.
    pub(crate) fn inbox(items: Vec<crate::inbox::InboxItem>) -> crate::error::Result<Self> {
        if items.is_empty() {
            return Err(MekaError::EmptyPrompt);
        }
        let origin = match crate::inbox::fired_schedules(&items) {
            Some(_) => crate::turn::TurnSource::Schedule,
            None => crate::turn::TurnSource::Inbox,
        };
        Ok(Self {
            prompt: Prompt::Sent(Vec::new()),
            images: Vec::new(),
            retention: PromptRetention::Keep,
            riding: Vec::new(),
            inbox: items,
            opened_on: OpenedOn::default(),
            origin,
            turn_id: Uuid::new_v4(),
        })
    }

    /// What was sent after a host expanded a slash command in it. The prompt was admitted on what
    /// was sent, ahead of the session being taken, and an expansion only adds to it; nothing to
    /// replace on a batch of outcomes, which no host expands.
    pub(crate) fn expanded(mut self, parts: Vec<ContentBlock>) -> Self {
        if let Prompt::Sent(sent) = &mut self.prompt {
            *sent = parts;
        }
        self
    }

    /// A batch of outcomes that earned a turn of its own. Always kept: the rows are stamped
    /// delivered before the turn starts, and handed out again only if the turn is refused before
    /// it opens or cannot store them.
    pub(crate) fn outcomes(outcomes: Vec<crate::task::BackgroundTask>) -> Self {
        Self {
            prompt: Prompt::Outcomes(outcomes),
            images: Vec::new(),
            retention: PromptRetention::Keep,
            riding: Vec::new(),
            inbox: Vec::new(),
            opened_on: OpenedOn::default(),
            origin: crate::turn::TurnSource::Background,
            turn_id: Uuid::new_v4(),
        }
    }

    /// Run the turn under the id a host has already announced it by.
    pub(crate) fn identified(mut self, turn_id: Uuid) -> Self {
        self.turn_id = turn_id;
        self
    }

    /// Tell `opened_on` which inbox items the opening takes; see [`OpenedOn`].
    pub(crate) fn telling(mut self, opened_on: OpenedOn) -> Self {
        self.opened_on = opened_on;
        self
    }

    /// What becomes of the prompt if the turn ends unanswered: the inbox driver's answer for its
    /// items, the HTTP client's per turn; see [`PromptRetention`].
    pub(crate) fn retaining(mut self, retention: PromptRetention) -> Self {
        self.retention = retention;
        self
    }

    /// Fold claimed outcomes in ahead of the prompt. A prompt carrying outcomes is kept whatever
    /// its own retention says, because the rows exist nowhere else once stamped.
    pub(crate) fn riding(mut self, outcomes: Vec<crate::task::BackgroundTask>) -> Self {
        self.retention = crate::background::retention_carrying(&outcomes, self.retention);
        self.riding = outcomes;
        self
    }

    /// The words the turn answers, for a compaction to quote: what was sent as the model reads
    /// it, or nothing for a turn that only delivers background outcomes.
    fn words(&self) -> String {
        match &self.prompt {
            Prompt::Sent(parts) => Message {
                role: crate::conversation::Role::User,
                content: parts.clone(),
                provider_fields: None,
            }
            .text_paragraphs(),
            Prompt::Outcomes(_) => String::new(),
        }
    }

    /// The words as the blocks the turn's message carries: what was sent; none for a turn opened
    /// on a report, an image or inbox items alone.
    fn spoken(&self) -> Vec<ContentBlock> {
        match &self.prompt {
            Prompt::Sent(parts) => parts.clone(),
            Prompt::Outcomes(_) => Vec::new(),
        }
    }

    /// The rows behind the report block [`Self::report`] builds, for the announcement of the
    /// message that carries it.
    fn outcome_rows(&self) -> Vec<crate::task::BackgroundTask> {
        match &self.prompt {
            Prompt::Outcomes(outcomes) => outcomes.clone(),
            Prompt::Sent(_) => self.riding.clone(),
        }
    }

    /// The finished background work this turn delivers, as the block the turn's message carries,
    /// or `None`. It rides the one user message the turn appends rather than being sent as a
    /// message of its own, because `withdraw_unanswered_prompt` and `ends_on_a_turn_opening`
    /// assume a turn opens with exactly one.
    fn report(&self) -> Option<ContentBlock> {
        let (tasks, text) = match &self.prompt {
            Prompt::Outcomes(outcomes) => (outcomes, crate::background::render_outcomes(outcomes)),
            Prompt::Sent(_) if self.riding.is_empty() => return None,
            Prompt::Sent(_) => (
                &self.riding,
                crate::background::render_outcomes_riding(&self.riding),
            ),
        };
        Some(ContentBlock::BackgroundReport {
            task_ids: tasks.iter().map(|task| task.id.clone()).collect(),
            text,
        })
    }
}

/// The block an inbox item takes in the conversation: what the model reads, the header Meka
/// writes with the item's words under it, beside the item's own facts, so every reader shows the
/// words as the person's, or a fire's as its schedule's, without reading the header back.
fn inbox_block(item: &crate::inbox::InboxItem, mid_turn: bool) -> ContentBlock {
    let text = prompt::render_inbox_item(item, mid_turn);
    match &item.origin {
        crate::inbox::InboxOrigin::Sent { source } => ContentBlock::Inbox {
            item_id: Some(item.id),
            class: Some(item.class),
            source: source.clone(),
            body: item.body.clone(),
            text,
        },
        crate::inbox::InboxOrigin::Fire(fire) => ContentBlock::Scheduled {
            schedule_id: fire.schedule_id.clone(),
            prompt: item.body.clone(),
            text,
        },
    }
}

/// The fires among `items` whose lateness is worth saying, for the announcement of the blocks
/// they are read in, where the items' blocks start at `first`.
fn late_fires(items: &[crate::inbox::InboxItem], first: usize) -> Vec<crate::frontend::LateFire> {
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match &item.origin {
            crate::inbox::InboxOrigin::Fire(fire) => {
                crate::frontend::FireLateness::of(fire).map(|lateness| crate::frontend::LateFire {
                    block: first + index,
                    lateness,
                })
            }
            crate::inbox::InboxOrigin::Sent { .. } => None,
        })
        .collect()
}

/// How many times a single turn may emergency-compact-and-retry after the provider reports a
/// context-window overflow before giving up. One pass shrinks the request dramatically; if it still
/// overflows, looping won't help.
pub(super) const MAX_OVERFLOW_RETRIES: u32 = 1;
/// How often a provider call in flight asks the inbox whether an interrupt is waiting. A second is
/// below what a person notices of a chat reply and costs one indexed count per streaming session.
pub(super) const INTERRUPT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// A spawned task that is aborted when the handle is dropped, so it cannot outlive the scope
/// that needed it.
pub(super) struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Watch the inbox while a provider call is in flight, and cancel `round` the moment an
/// `interrupt` item is waiting, so the call returns the way a stop makes it return and the loop
/// can put the message in. Ends with the round: dropped once the call has returned.
///
/// `carried` is what the turn already holds, an item whose stamp waits on a prompt save that
/// failed: still pending in the store, and not news.
///
/// Polled rather than signaled, because the store is the one place every producer writes, a
/// parent's `agent_steer` on a running worker included: no registry of live turns is needed to
/// reach one, and an item is durable before anyone could be told of it. A read that fails ends the
/// watch for this round rather than warning once a second; the next round starts a fresh one.
pub(super) fn watch_for_interrupts(
    inbox: crate::store::inbox::InboxStore,
    session_id: uuid::Uuid,
    carried: Vec<uuid::Uuid>,
    round: CancellationToken,
) -> AbortOnDrop {
    AbortOnDrop(tokio::spawn(async move {
        loop {
            match inbox
                .has_pending(
                    session_id,
                    crate::store::inbox::InboxClass::Interrupt,
                    inbox.clock().now(),
                    &carried,
                )
                .await
            {
                Ok(true) => {
                    round.cancel();
                    return;
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!("failed to read the inbox for an interrupt: {error}");
                    return;
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(INTERRUPT_POLL_INTERVAL) => {}
                _ = round.cancelled() => return,
            }
        }
    }))
}
/// Split the unavailable MCP servers into the ones that stop the turn and the ones that don't.
///
/// Only `required` servers gate. Whether a missing server should halt work is a property of that
/// server, not of the installation (the same config runs on a workstation that has the binary and
/// in a container that does not), so a single installation-wide switch could only ever be right
/// for one of them. `[mcp].strict` survives as the default each server inherits.
///
/// A free function rather than a method because it reads nothing from the agent, which also makes
/// the gating decision directly testable.
pub(super) fn gate_on_required_servers(not_ready: Vec<crate::mcp::NotConnected>) -> Result<()> {
    let (required, optional): (Vec<_>, Vec<_>) =
        not_ready.into_iter().partition(|server| server.required);

    if !optional.is_empty() {
        let names: Vec<&str> = optional.iter().map(|s| s.name.as_str()).collect();
        // `debug!`, not `warn!`: this runs on *every* turn, and a server that is down stays down,
        // so at warn level a single unreachable server would print a line before every reply for
        // the life of the session. The connector already reports the failure once, and `/mcp list`
        // on the screen shows live state on demand; repeating it per turn is noise.
        let count = names.len();
        tracing::debug!("mcp: proceeding without {count} optional server(s): {names:?}");
    }

    if required.is_empty() {
        return Ok(());
    }
    Err(MekaError::McpTurnGated {
        servers: required
            .iter()
            .map(|server| {
                // Carry the cause, not just the label. This message is the only thing the user gets
                // when a required server blocks every turn, and the connector's warn fires once at
                // startup and then stays quiet, so "ida (failed)" on its own leaves them with
                // nothing to act on. The cause replaces the label rather than joining it: every
                // one of them already describes a failure ("failed to spawn process: …"), so
                // prefixing would render as "failed: failed to …".
                let detail = match &server.state {
                    crate::mcp::ServerState::Failed { error, .. } => error.clone(),
                    other => other.label().to_string(),
                };
                (server.name.clone(), detail)
            })
            .collect(),
    })
}
/// How many times in a row a turn is sent back to its open checklist items with no tool round in
/// between before it is allowed to end with them open. Three tells stuck from slow: a model that
/// answers the nudge three times without touching a tool is not going to touch one on the fourth.
pub(crate) const CHECKLIST_NUDGE_LIMIT: u32 = 3;

/// How many nudges one turn gets in all, tool rounds or not. A tool round resets the run the cap
/// above counts, because work between nudges is not the stall it exists for; but a round that
/// only reads the list, or lists the tasks, is not work either, and a model that slips one in
/// before every reply would otherwise be sent back to the list for as long as the session has a
/// budget. Three times the cap: a turn that has been nudged nine times with tool rounds between
/// them has had its chance.
pub(crate) const CHECKLIST_NUDGES_PER_TURN: u32 = 9;

/// Whether to send the model back to its checklist after a reply that would otherwise end the
/// turn: no tool call, a stop reason that means "done" rather than one with its own outcome, at
/// least one item that binds the turn, fewer than [`CHECKLIST_NUDGE_LIMIT`] nudges in a row
/// without a tool round, and fewer than [`CHECKLIST_NUDGES_PER_TURN`] in the turn. Pure, so the
/// rule can be read and tested on its own.
pub(super) fn should_nudge_checklist(
    has_tool_calls: bool,
    stop_reason: &StopReason,
    open_items: usize,
    consecutive_nudges: u32,
    nudges_this_turn: u32,
) -> bool {
    !has_tool_calls
        && open_items > 0
        && consecutive_nudges < CHECKLIST_NUDGE_LIMIT
        && nudges_this_turn < CHECKLIST_NUDGES_PER_TURN
        && matches!(stop_reason, StopReason::EndTurn | StopReason::Unknown)
}

/// Whether to nudge the model for a user-visible response after a turn that made no tool call and
/// produced no visible text (a thinking-only turn): at most once per turn, and only for a stop that
/// means done, since every other class is its own outcome and the turn ends on it as returned.
pub(super) fn should_nudge_thinking_only(
    has_tool_calls: bool,
    has_visible_text: bool,
    stop_reason: &StopReason,
    already_nudged: bool,
) -> bool {
    !has_tool_calls
        && !has_visible_text
        && !already_nudged
        && matches!(stop_reason, StopReason::EndTurn | StopReason::Unknown)
}
/// The rows that record `reply`, a reply cut before it ended or stopped before its round ran, as
/// it was returned, under `record`, and what the context keeps of it: with `kept`, the reply
/// without the calls it made, which never ran and so have no result to answer them, as long as it
/// holds words; otherwise nothing, since reasoning cut short carries nothing a provider takes back.
/// `None` when a cut came before anything arrived; a reply that ended is recorded even when it
/// holds nothing, as every reply that ends is. The second half is the messages a repair puts in its
/// place, `None` when the context keeps it whole.
fn cut_reply_rows(
    reply: &Message,
    record: crate::conversation::ReplyRecord,
    kept: bool,
) -> Option<(Vec<crate::store::RecordedEvent>, Option<Vec<Message>>)> {
    if reply.content.is_empty() && record.cut.is_some() {
        return None;
    }
    let without_calls = reply.without_tool_use();
    let view = if !kept || !without_calls.has_visible_text() {
        Some(Vec::new())
    } else if without_calls.content.len() == reply.content.len() {
        None
    } else {
        Some(vec![without_calls])
    };
    let mut rows = vec![crate::store::RecordedEvent::reply(reply.clone(), record)];
    if let Some(messages) = &view {
        rows.push(
            crate::conversation::Event::Repair {
                replaced_count: 1,
                messages: messages.clone(),
            }
            .into(),
        );
    }
    Some((rows, view))
}

/// Mirror in memory what [`cut_reply_rows`] wrote: the reply, then the repair over it.
fn apply_cut_reply(messages: &mut Conversation, reply: Message, view: Option<Vec<Message>>) {
    messages.append(reply);
    if let Some(view) = view {
        messages.replace_tail(1, view);
    }
}

/// Say that a compaction the turn ran on its own failed; a stop is the user's, said where the
/// turn ends, and not a failure of the compaction's.
fn warn_unless_interrupted(what: &str, error: &MekaError) {
    if matches!(error, MekaError::Interrupted) {
        tracing::debug!("{what} stopped by the turn's cancellation");
    } else {
        tracing::warn!("{what} failed: {error}");
    }
}

/// Preprocess message content blocks for the compaction summarizer: replace images with "[image]"
/// markers and truncate large text blocks, and the long strings of a tool call's arguments, which
/// on a session that wrote files are most of what it holds.
pub(super) fn strip_images_and_truncate(content: &mut [ContentBlock]) {
    use crate::conversation::ToolResultContent;

    for block in content.iter_mut() {
        match block {
            ContentBlock::ToolResult {
                content: tool_content,
                ..
            } => {
                for item in tool_content.iter_mut() {
                    match item {
                        ToolResultContent::Image { .. } => {
                            *item = ToolResultContent::Text {
                                text: "[image]".to_string(),
                            };
                        }
                        // A name, already as short as it gets, and a caption or a large output's
                        // reference, each a line or a bounded preview.
                        ToolResultContent::ToolReference { .. }
                        | ToolResultContent::ImageCaption { .. }
                        | ToolResultContent::LargeOutput { .. } => {}
                        ToolResultContent::Text { text } => truncate_for_compaction(text),
                        ToolResultContent::HarnessNote { note } => truncate_for_compaction(note),
                    }
                }
            }
            // The context block too: it is the larger of the two on most turns, and the summarizer
            // needs no more of it than it needs of a long prompt; what arrived for the model, a
            // relayed message or a report, the same.
            ContentBlock::Text { text, .. }
            | ContentBlock::TurnContext { text }
            | ContentBlock::Summary { text }
            | ContentBlock::Inbox { text, .. }
            | ContentBlock::Scheduled { text, .. }
            | ContentBlock::BackgroundReport { text, .. }
            | ContentBlock::Invocation { text, .. }
            | ContentBlock::Resource { text, .. } => truncate_for_compaction(text),
            ContentBlock::HarnessNote { note } => truncate_for_compaction(note),
            ContentBlock::Refusal { text, .. } => truncate_for_compaction(text),
            ContentBlock::ToolUse {
                input, unparsed, ..
            } => {
                truncate_strings_for_compaction(input);
                if let Some(text) = unparsed
                    .as_mut()
                    .and_then(|unparsed| unparsed.text.as_mut())
                {
                    truncate_for_compaction(text);
                }
            }
            ContentBlock::Nudge { .. }
            | ContentBlock::Image { .. }
            | ContentBlock::Unrecognized { .. }
            | ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. } => {}
        }
    }
}

/// Cut `text` to its head and tail when it is longer than the summarizer needs.
fn truncate_for_compaction(text: &mut String) {
    const MAX_TEXT_CHARS: usize = 2000;
    const HEAD_CHARS: usize = 1000;
    const TAIL_CHARS: usize = 500;
    if text.len() <= MAX_TEXT_CHARS {
        return;
    }
    let head_end = text.floor_char_boundary(HEAD_CHARS);
    let tail_start = text.floor_char_boundary(text.len().saturating_sub(TAIL_CHARS));
    *text = format!(
        "{}\n... (truncated for compaction) ...\n{}",
        &text[..head_end],
        &text[tail_start..],
    );
}

/// [`truncate_for_compaction`] on every string in a tool call's arguments, however deep.
fn truncate_strings_for_compaction(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => truncate_for_compaction(text),
        serde_json::Value::Array(items) => {
            items.iter_mut().for_each(truncate_strings_for_compaction)
        }
        serde_json::Value::Object(fields) => fields
            .values_mut()
            .for_each(truncate_strings_for_compaction),
        _ => {}
    }
}

/// What a turn opens on: the words, images, inbox items and delivered outcomes its input carried.
struct TurnMaterials {
    /// The words the turn answers, as the blocks the message carries; see [`TurnInput::spoken`].
    spoken: Vec<ContentBlock>,
    images: Vec<ImageSource>,
    inbox: Vec<crate::inbox::InboxItem>,
    /// Told which inbox items the opening takes; see [`OpenedOn`].
    opened_on: OpenedOn,
    /// The finished background work the turn delivers; see [`TurnInput::report`].
    report: Option<ContentBlock>,
    /// The rows behind `report`, for the announcement of the opening.
    outcomes: Vec<crate::task::BackgroundTask>,
    turn_id: Uuid,
    /// Who opened the turn, in the API's words, for its row.
    source: crate::turn::TurnSource,
}

/// Clears the agent's current turn on every exit of the run that set it, so a row written after
/// the turn, by the next host door, names no turn that has ended.
pub(super) struct TurnScope<'a> {
    pub(super) agent: &'a Agent,
}

impl Drop for TurnScope<'_> {
    fn drop(&mut self) {
        *crate::sync::lock(&self.agent.current_turn) = None;
        // A fallback serves one turn; the session's own profile is what the next one starts on.
        self.agent.restore_named_profile();
    }
}

impl Agent {
    /// Refuse a turn on a profile with `vision` off while the history holds an image, before any
    /// request leaves. The history is sent whole, so the alternative is a model answering about
    /// images it was never shown, or the provider's own 400 after the send. Reached by a switch
    /// onto such a profile, a resume or import that names one, or a config edit under a live
    /// session; never by a fallback, since a chain's profiles share their `vision`
    /// (`config::validate_fallback_chains`). Asked ahead of the session row and `TurnStarted`, as
    /// the MCP gate is, so the refusal leaves no trace.
    pub(crate) fn refuse_images_the_profile_cannot_read(
        &self,
        messages: &Conversation,
    ) -> Result<()> {
        let serving = self.cells.profile.current();
        if serving.vision {
            return Ok(());
        }
        let images = crate::conversation::count_images(messages.as_slice());
        if images == 0 {
            return Ok(());
        }
        Err(MekaError::Config(format!(
            "profile '{}' does not read images and this session holds {images} image{}; switch to \
             a profile with vision",
            serving.profile,
            if images == 1 { "" } else { "s" }
        )))
    }

    /// The turn this agent is running, or none between turns.
    pub(super) fn current_turn(&self) -> Option<Uuid> {
        *crate::sync::lock(&self.current_turn)
    }

    /// [`Store::save_event`] naming the turn this agent is running.
    pub(super) async fn save_event(
        &self,
        session_id: Uuid,
        event: &crate::conversation::Event,
    ) -> Result<()> {
        self.note_save(
            self.store
                .save_event(session_id, event, self.current_turn())
                .await,
        )
    }

    /// [`Store::save_event_marking_inbox`] naming the turn this agent is running.
    pub(super) async fn save_event_marking_inbox(
        &self,
        session_id: Uuid,
        event: &crate::conversation::Event,
        inbox_items: &[Uuid],
    ) -> Result<()> {
        self.note_save(
            self.store
                .save_event_marking_inbox(session_id, event, inbox_items, self.current_turn())
                .await,
        )
    }

    /// [`Store::save_event_resetting_inbox`] naming the turn this agent is running.
    pub(super) async fn save_event_resetting_inbox(
        &self,
        session_id: Uuid,
        event: &crate::conversation::Event,
        inbox_items: &[Uuid],
        not_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        self.note_save(
            self.store
                .save_event_resetting_inbox(
                    session_id,
                    event,
                    inbox_items,
                    not_before,
                    self.current_turn(),
                )
                .await,
        )
    }

    /// What the provider said about a reply that ended on `stop`, or was cut by `cut` before it
    /// said, for the reply's row: the model the response named, the profile that sent the request,
    /// what the response reported spending, and the rest of the response, `provider_fields`.
    pub(super) fn reply_record(
        &self,
        stop: Option<Stop>,
        cut: Option<crate::conversation::ReplyCut>,
        model: Option<String>,
        usage: &crate::stats::TokenUsage,
        provider_fields: Option<crate::conversation::ProviderFields>,
    ) -> crate::conversation::ReplyRecord {
        crate::conversation::ReplyRecord {
            stop,
            cut,
            model,
            profile: Some(self.cells.profile.current().profile),
            usage: (!usage.is_empty()).then(|| usage.clone()),
            provider_fields,
        }
    }

    /// [`Store::save_events_atomic`] naming the turn this agent is running.
    pub(super) async fn save_events_atomic(
        &self,
        session_id: Uuid,
        events: Vec<impl Into<crate::store::RecordedEvent>>,
    ) -> Result<()> {
        self.note_save(
            self.store
                .save_events_atomic(session_id, events, self.current_turn())
                .await,
        )
    }

    /// Save a round that carries `arrivals`, its items stamped with the round: the one door for
    /// a round [`Self::take_arrivals`] read for. The outcomes among them were claimed on reading,
    /// so a save that fails puts them back, where nothing else would offer them again; an item
    /// is unstamped then and is offered again the same way. A session that stays loaded may then
    /// read either twice, once from the round its memory kept and once from the next turn, which
    /// is the side to fail on: a restart reads the store, which lacks the round.
    pub(super) async fn save_carrying(
        &self,
        session_id: Uuid,
        events: Vec<impl Into<crate::store::RecordedEvent>>,
        arrivals: &Arrivals,
    ) -> Result<()> {
        let saved = self.note_save(
            self.store
                .save_events_atomic_marking_inbox(
                    session_id,
                    events,
                    &arrivals.item_ids(),
                    self.current_turn(),
                )
                .await,
        );
        if saved.is_err() {
            self.put_back(arrivals.outcomes()).await;
        }
        saved
    }

    /// Put `outcomes`, claimed for a message that will not carry them after all, back in the
    /// undelivered pool: a later turn then reads them, where otherwise nothing would.
    pub(super) async fn put_back(&self, outcomes: &[crate::task::BackgroundTask]) {
        if outcomes.is_empty() {
            return;
        }
        let ids: Vec<String> = outcomes.iter().map(|task| task.id.clone()).collect();
        if let Err(error) = self
            .store
            .background_store()
            .release_background_tasks(&ids)
            .await
        {
            tracing::warn!("failed to put background outcomes back: {error}");
        }
    }
}

/// What a round boundary carries behind the round's own blocks, as [`Agent::take_arrivals`] read
/// it: the finished background outcomes first, then the inbox items, so the person's words come
/// last. The outcomes are claimed already, by the compare-and-swap every claimer makes, and
/// rendered once, so the text the conversation holds is the text the frontend is shown; the items
/// are stamped with the round's save ([`Agent::save_carrying`]).
pub(super) struct Arrivals {
    items: Vec<crate::inbox::InboxItem>,
    outcomes: Vec<crate::task::BackgroundTask>,
    report: Option<String>,
}

impl Arrivals {
    fn new(
        items: Vec<crate::inbox::InboxItem>,
        outcomes: Vec<crate::task::BackgroundTask>,
    ) -> Self {
        let report =
            (!outcomes.is_empty()).then(|| crate::background::render_outcomes_mid_turn(&outcomes));
        Self {
            items,
            outcomes,
            report,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty() && self.outcomes.is_empty()
    }

    pub(super) fn items(&self) -> &[crate::inbox::InboxItem] {
        &self.items
    }

    pub(super) fn item_ids(&self) -> Vec<Uuid> {
        self.items.iter().map(|item| item.id).collect()
    }

    /// The outcomes among the blocks: each row is stamped, so the message that holds them is
    /// their only copy.
    pub(super) fn outcomes(&self) -> &[crate::task::BackgroundTask] {
        &self.outcomes
    }

    /// The blocks the boundary appends: one for the report, one per item.
    pub(super) fn blocks(&self) -> Vec<ContentBlock> {
        self.report
            .iter()
            .map(|text| ContentBlock::BackgroundReport {
                task_ids: self.outcomes.iter().map(|task| task.id.clone()).collect(),
                text: text.clone(),
            })
            .chain(self.items.iter().map(|item| inbox_block(item, true)))
            .collect()
    }

    /// Tell the frontend what arrived, once the blocks are in the conversation, in the order
    /// [`Self::blocks`] puts them there: what reported, then the items where they landed. That the
    /// items were read is announced when the provider reads them
    /// ([`FrontendEvent::InboxDelivered`]).
    pub(super) async fn announce(self, frontend: &Arc<dyn crate::frontend::Frontend>) {
        if let Some(text) = self.report {
            frontend
                .emit(FrontendEvent::BackgroundReported {
                    tasks: self.outcomes,
                    text,
                })
                .await;
        }
        if !self.items.is_empty() {
            frontend
                .emit(FrontendEvent::InboxAppended {
                    blocks: self
                        .items
                        .iter()
                        .map(|item| inbox_block(item, true))
                        .collect(),
                    late: late_fires(&self.items, 0),
                })
                .await;
        }
    }
}

/// A turn's opening as appended and persisted: the message, and what settling the turn needs to
/// know about it.
struct TurnOpening {
    user_message: Message,
    inbox_ids: Vec<Uuid>,
    /// The outcomes the message carries, claimed already, which a message that fails to save puts
    /// back, as a round's failed save does ([`Agent::save_carrying`]), on the same terms: a
    /// session that stays loaded may read them twice.
    outcomes: Vec<crate::task::BackgroundTask>,
    /// The world snapshot the model had seen before this turn rendered its own, for a turn that
    /// is withdrawn.
    world_state_rollback: Option<prompt::WorldSnapshot>,
    /// Whether the opening carried the resume notice, which a withdrawal puts back.
    resumed: bool,
    suspect_floor: usize,
    prompt_only_events: usize,
    user_eagerly_saved: bool,
}

/// The state a turn's rounds share, so the loop and the phases it calls read one thing.
/// A turn's stop signal and why it was pulled, which is what the turn's row and its terminal
/// event report. Firing takes a reason, so no site can stop a turn without saying why; a turn
/// stopped through a token it was derived from reports the reason that token stands for.
#[derive(Clone, Default)]
pub(crate) struct TurnCancellation {
    token: CancellationToken,
    reason: Arc<std::sync::OnceLock<CancelReason>>,
    /// What a stop that came down from the parent token means.
    inherited: Option<CancelReason>,
}

impl TurnCancellation {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A signal that fires with `parent` and then means `reason`: a sub-agent's turn stops with
    /// its parent's, a server's out-of-band turn with the server.
    pub(crate) fn child_of(parent: &CancellationToken, reason: CancelReason) -> Self {
        Self {
            token: parent.child_token(),
            reason: Arc::default(),
            inherited: Some(reason),
        }
    }

    /// Stop the turn, for `reason`. The first reason given is the one kept: a second stop on a
    /// turn already stopping changes nothing about why.
    pub(crate) fn cancel(&self, reason: CancelReason) {
        // A slot already taken is the earlier stop's; this one fires the same token.
        self.reason.get_or_init(|| reason);
        self.token.cancel();
    }

    /// The token itself, for the work the turn hands it to and the selects that race it.
    pub(crate) fn token(&self) -> &CancellationToken {
        &self.token
    }

    pub(crate) fn is_canceled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Why the turn was stopped, once it has been: the reason it was fired with, else the one its
    /// parent token stands for. `None` while it runs.
    pub(crate) fn reason(&self) -> Option<CancelReason> {
        self.reason
            .get()
            .copied()
            .or_else(|| self.inherited.filter(|_| self.token.is_cancelled()))
    }
}

struct TurnRun {
    session_id: Uuid,
    turn_id: Uuid,
    cancellation: TurnCancellation,
    attribution: crate::provider::Attribution,
    system_prompt: Arc<str>,
    user_message: Message,
    recovery: TurnRecovery,
    /// Token usage across every provider call within the turn.
    turn_usage: crate::stats::TokenUsage,
    /// What the previous round ran, for every request until the next round replaces it: a repair
    /// or a mid-turn compaction re-sends the same continuation, which Claude Code reports the
    /// same way.
    last_round_durations: Vec<crate::provider::ToolDuration>,
}

/// What a streaming attempt reported about itself while it ran, read back by the retry policy and
/// by the turn when the attempt fails.
#[derive(Debug, Default)]
pub(super) struct StreamProgress {
    /// Set the instant anything user-visible is forwarded to the frontend, so a failure after it
    /// is never retried: the user has seen output the retry would re-send.
    pub(crate) content_started: bool,
    /// What had streamed when the attempt failed, if anything had: what the provider returned,
    /// which the record keeps whatever the stream did afterwards.
    pub(crate) partial: Option<crate::provider::PartialReply>,
    /// The stream was stopped after the provider had answered, so the message returned is what
    /// had arrived by then and not the whole reply. Which token stopped it is the caller's to ask.
    pub(crate) cut: bool,
    /// The calls the stream announced, in order, from the `ToolCallComposing` that opens each,
    /// and whether a `ToolCallStarted` followed.
    pub(crate) announced: Vec<(String, bool)>,
}

impl StreamProgress {
    /// Mark the call composing under `id` as started, the newest such, or note one that arrived
    /// whole.
    fn started(&mut self, id: &str) {
        match self
            .announced
            .iter_mut()
            .rev()
            .find(|(call, started)| call == id && !started)
        {
            Some((_, started)) => *started = true,
            None => self.announced.push((id.to_string(), true)),
        }
    }
}

impl Agent {
    /// Collect current facts for both turn openings and compaction, without claiming they were
    /// delivered, under `permission`, the level the block they land in states.
    pub(super) async fn read_world_snapshot(
        &self,
        session_id: Uuid,
        permission: crate::permission::Permission,
    ) -> prompt::WorldSnapshot {
        let catalog = self.tool_registry.tool_catalog();
        let skills = self.skills.current().await;
        let (memories, memories_readable) = match prompt::memory_index_is_live(&catalog) {
            false => (Vec::new(), true),
            true => match self
                .memories
                .index(&crate::store::memory::MemoryView::for_session(
                    self.project().as_deref(),
                ))
                .await
            {
                Ok(memories) => (memories, true),
                Err(error) => {
                    tracing::warn!("failed to read the memory index: {error}");
                    (Vec::new(), false)
                }
            },
        };
        let tool_scope = self.tool_registry.tool_scope();
        let mcp_instructions = self
            .tool_registry
            .mcp_manager()
            .map(|manager| {
                manager
                    .server_instructions()
                    .into_iter()
                    .filter(|(server, _)| tool_scope.admits_server(server))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        // Schedules can be changed by another client, so a cached list would miss cancellations and
        // holds. Skipped when no tool opens the index, so `[schedule] enabled = false` pays no
        // round trip per turn for a section nothing would render.
        let scheduled = if prompt::schedule_index_is_live(&catalog) {
            self.store
                .schedule_store()
                .list_schedules(session_id)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!("failed to load schedules for context: {error}");
                    Vec::new()
                })
        } else {
            Vec::new()
        };
        let mut current = prompt::WorldSnapshot::new(
            &catalog,
            &skills,
            &memories,
            &mcp_instructions,
            &scheduled,
            self.store.clock().now(),
        )
        .with_inline_max_bytes(self.memories.inline_max_bytes())
        .with_gate_authority(
            self.store.scheduler_memory(),
            &scheduled,
            permission,
            self.options.gate_tools.as_deref(),
        )
        .loading_by_search(
            self.tool_registry.deferred_tool_delivery()
                == crate::provider::DeferredToolDelivery::Searched,
        )
        .with_project(self.project());
        // A failed read is not evidence of deletion. Preserve what was known, including across a
        // compaction that removes the messages carrying it.
        if !memories_readable && let Some(previous) = self.last_rendered_world.read().await.as_ref()
        {
            current.carry_memories_from(previous);
        }
        current
    }

    /// Use the same live capability and session-state rendering after compaction as at a turn
    /// opening.
    pub(super) async fn build_live_context(
        &self,
        session_id: Uuid,
        world_state: &str,
        budget: Option<prompt::ContextBudget>,
        resumed: bool,
        permission: crate::permission::Permission,
    ) -> String {
        let catalog = self.tool_registry.tool_catalog();
        // Running tasks are state; completed outcomes belong to the turn that delivers them and
        // must not be delivered again by a context rebuild. Skipped when no `task_*` tool is
        // registered, the default, so the usual installation pays no round trip for it.
        let background_tasks = if prompt::background_index_is_live(&catalog) {
            self.store
                .background_store()
                .list_running_background_tasks(session_id)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!("failed to load background tasks for context: {error}");
                    Vec::new()
                })
        } else {
            Vec::new()
        };
        let cwd = self.cells.cwd.get();
        let roots = self.cells.roots.get();
        let readable = self
            .cells
            .site()
            .read_scope()
            .additional_readable_at(permission, &self.cells.cwd);
        prompt::build_turn_context(prompt::TurnContext {
            vision: self.cells.profile.current().vision,
            one_shot: self.options.one_shot,
            permission,
            approvals: self.cells.permission.approvals(),
            cwd: &cwd,
            roots: &roots,
            readable: readable.as_deref(),
            network: self.cells.network,
            shell_network: self.shell_network,
            shell_confines_reads: self.shell_confines_reads,
            directories: &self.cells.read_boundary.directories,
            world_state,
            budget,
            turn_retention: self.options.turn_retention,
            background: &background_tasks,
            resumed,
        })
    }

    /// Whether a turn could start right now as far as its MCP servers go, asked before anything is
    /// done for it.
    ///
    /// [`Self::run_turn`] gates on this itself, deliberately before it touches the conversation, so
    /// a refused turn leaves no trace and puts back the outcomes it was to carry. A claimer asks it
    /// first so as not to claim a batch only for it to go back, which is why the answer is public.
    pub(crate) async fn ensure_ready_for_turn(&self) -> Result<()> {
        self.await_mcp_ready().await
    }

    /// Per-turn MCP readiness gate. Applies to every turn (not just the first) so mid-session
    /// reconnects also gate cleanly. Awaits `grace` for Pending servers to finish connecting, then
    /// hands whatever is still not `Connected` to [`gate_on_required_servers`], which rejects the
    /// turn only if one of them is `required`.
    ///
    /// No-op when no MCP manager is attached (e.g. sub-agents).
    pub(super) async fn await_mcp_ready(&self) -> Result<()> {
        let Some(manager) = self.mcp_manager() else {
            return Ok(());
        };
        if manager.all_ready() {
            let not_ready = manager.enabled_not_connected().await;
            if not_ready.is_empty() {
                return Ok(());
            }
            return self.handle_mcp_not_ready(not_ready);
        }

        // Best-effort grace wait. We re-check readiness below regardless of whether `await_settled`
        // returned in time. The timeout result is intentionally discarded.
        if tokio::time::timeout(self.options.mcp_grace, manager.await_settled())
            .await
            .is_err()
        {
            tracing::debug!("MCP servers were still connecting when the grace period ended");
        }

        let not_ready = manager.enabled_not_connected().await;
        if not_ready.is_empty() {
            return Ok(());
        }
        self.handle_mcp_not_ready(not_ready)
    }

    pub(super) fn handle_mcp_not_ready(
        &self,
        not_ready: Vec<crate::mcp::NotConnected>,
    ) -> Result<()> {
        gate_on_required_servers(not_ready)
    }

    /// One turn on behalf of whoever asked for it; what becomes of its prompt if it fails is the
    /// input's retention.
    pub(crate) async fn run_turn(
        &self,
        messages: &mut Conversation,
        input: TurnInput,
        cancellation: TurnCancellation,
    ) -> Result<TurnOutcome> {
        self.run_attributed_turn(messages, input, cancellation)
            .await
    }

    /// Who this turn's requests are for. The root agent mints an id per turn and reports where
    /// the turn's prompt came from and where the turn stands. A worker answers its parent's
    /// prompt, so it carries the id its parent's turn handed the spawning call rather than
    /// minting its own, and reports no origin and no position: Claude Code stamps neither on a
    /// sub-agent's messages, so its sub-agent's requests carry `cc_is_subagent` and the prompt
    /// id and nothing else of these (2.1.280 and 2.1.284 captures). The previous-request slot is
    /// the agent's own, so a conversation names its own last response and never a sibling's.
    fn turn_attribution(
        &self,
        origin: crate::turn::TurnSource,
        turn_position: Option<crate::stats::TurnPosition>,
    ) -> crate::provider::Attribution {
        let worker = self.role.is_worker();
        crate::provider::Attribution {
            worker: self.worker_identity(),
            prompt_id: Some(self.role.inherited_prompt_id().unwrap_or_else(Uuid::new_v4)),
            previous_request: Some(Arc::clone(&self.previous_request)),
            previous_message: Some(Arc::clone(&self.previous_message)),
            session_id: self.cells.session_id.get(),
            root_session_id: self.root_session_id(),
            turn_origin: (!worker).then_some(origin),
            turn_position,
            main_thread: self.main_thread(),
            ..Default::default()
        }
    }

    /// Where the turn about to open stands in its conversation. A worker shares its parent's
    /// counters, so it must not stamp them, and its requests report no position anyway; the
    /// root stamps the next one. The stamp reaches the row with the closing write, not one of
    /// its own: a write on the path to every turn's first request is a round trip the turn
    /// waits for, and what it would buy is one number kept across a resume that interrupts a
    /// turn before its first request, which the counter keeps within the process regardless.
    fn open_turn_position(
        &self,
        origin: crate::turn::TurnSource,
    ) -> Option<crate::stats::TurnPosition> {
        if self.role.is_worker() {
            return None;
        }
        self.session_stats
            .stamp_turn(origin == crate::turn::TurnSource::Client)
    }

    /// Park the lock on a session this agent has just created where the host can reach it.
    ///
    /// Claiming the lock in the screen's post-turn block instead would leave no lock file for the
    /// whole of a first turn, so a second `meka -c --oneshot` in that window would write into the
    /// same conversation and leave a log with non-alternating roles that the provider rejects.
    ///
    /// `None` means the claim could not be made at all, which
    /// [`crate::store::Store::create_session_locked`] has already warned about. The turn runs
    /// regardless: the only way to get here is a filesystem problem with the lock directory, and
    /// refusing to run over that would break installations that work today.
    fn hold_the_lock_on_a_created_session(&self, lock: Option<crate::fs::FileLock>) {
        *crate::sync::lock(&self.cells.session_lock) = lock;
    }

    pub(super) async fn run_attributed_turn(
        &self,
        messages: &mut Conversation,
        input: TurnInput,
        cancellation: TurnCancellation,
    ) -> Result<TurnOutcome> {
        let retention = input.retention;
        let request_in_flight = input.words();
        let spoken = input.spoken();
        let report = input.report();
        let outcomes = input.outcome_rows();
        let TurnInput {
            images,
            inbox,
            opened_on,
            origin,
            turn_id,
            ..
        } = input;
        *crate::sync::lock(&self.current_turn) = Some(turn_id);
        let _turn_scope = TurnScope { agent: self };
        // A compaction that ran in a turn no row closed belongs to no turn.
        *crate::sync::lock(&self.compaction_spend) = crate::stats::TokenUsage::default();
        // Every repair and redaction this turn records is counted on memory and replayed on the
        // store, so a turn after a failed save starts from what the store holds, and the gates
        // below judge that.
        if let Some(session_id) = self.cells.session_id.get()
            && let Err(error) = self
                .match_the_store_after_a_failed_save(session_id, messages)
                .await
        {
            self.put_back(&outcomes).await;
            return Err(error);
        }
        // Gate on MCP readiness BEFORE touching session state / message history so a rejected turn
        // leaves no trace in the conversation, and the outcomes it was to carry go back for a turn
        // that can.
        let ready = match self.await_mcp_ready().await {
            Ok(()) => self.refuse_images_the_profile_cannot_read(messages),
            Err(error) => Err(error),
        };
        if let Err(refused) = ready {
            self.put_back(&outcomes).await;
            return Err(refused);
        }

        let session_id = match self.cells.session_id.get() {
            Some(session_id) => session_id,
            None => self.create_session_for_turn().await?,
        };
        // After the session exists, so the first turn's requests name it as the others do.
        let turn_position = self.open_turn_position(origin);
        let attribution = self.turn_attribution(origin, turn_position);

        self.cells
            .frontend
            .emit(FrontendEvent::TurnStarted { turn_id })
            .await;
        // After the turn is announced, so the notice a fallback raises lands inside it.
        self.bind_serving_profile().await;

        let mut compacted_before_the_loop = self
            .compact_before_the_loop(messages, cancellation.token())
            .await;
        // A ceiling compaction that ran re-dates what it kept under this turn, and one that failed
        // would fail here the same way again.
        if !compacted_before_the_loop {
            compacted_before_the_loop = self
                .compact_for_retention(messages, session_id, cancellation.token())
                .await;
        }
        self.sweep_expired_turns(session_id).await;

        // A worker's turns are opened by its parent, through a spawn or a follow-up.
        let source = if self.role.is_worker() {
            crate::turn::TurnSource::Parent
        } else {
            origin
        };
        let mut opening = match self
            .open_turn(messages, session_id, TurnMaterials {
                spoken,
                images,
                inbox,
                opened_on,
                report,
                outcomes,
                turn_id,
                source,
            })
            .await
        {
            Ok(opening) => opening,
            Err(error) => {
                self.settle_unopened_turn(
                    session_id,
                    turn_id,
                    source,
                    &error,
                    compacted_before_the_loop,
                )
                .await;
                return Err(error);
            }
        };
        // What a reload brought back is not known accepted, wherever the reload ran.
        if let Some(from) = *crate::sync::lock(&self.unaccepted_from) {
            opening.suspect_floor = opening.suspect_floor.min(from);
        }
        let system_prompt: Arc<str> = match &self.options.system_prompt_override {
            Some(prompt) => Arc::from(prompt.as_str()),
            None => Arc::from(prompt::build_system_prompt(self.system_prompt_inputs())),
        };
        // Not after a compaction the turn already attempted: one that failed would fail the same
        // way again, at the same cost, and one that worked has done what this one would.
        if !compacted_before_the_loop {
            compacted_before_the_loop = self
                .compact_for_projection(
                    messages,
                    &system_prompt,
                    cancellation.token(),
                    &mut opening,
                )
                .await;
        }

        let mut run = TurnRun {
            session_id,
            turn_id,
            cancellation,
            attribution,
            system_prompt,
            user_message: opening.user_message.clone(),
            recovery: TurnRecovery {
                suspect_floor: opening.suspect_floor,
                prompt_only_events: opening.prompt_only_events,
                retention,
                overflow_retries: 0,
                requested_compactions: 0,
                ceiling_compacted: compacted_before_the_loop,
                // An outcome-only or image-only turn has no words to quote.
                request_in_flight: Some(request_in_flight).filter(|words| !words.trim().is_empty()),
                tiers_tried: 0,
                pending_repair: None,
                thinking_removal_tried: false,
                user_saved: opening.user_eagerly_saved,
                inbox_ids: opening.inbox_ids.clone(),
                thinking_only_nudged: false,
                checklist_nudges: 0,
                checklist_nudges_this_turn: 0,
                outage_reprieve_used: false,
            },
            // Accumulated across every provider call within this turn so the per-turn display
            // reflects the whole turn (including tool-execution loops), not just the final
            // round-trip.
            turn_usage: crate::stats::TokenUsage::default(),
            last_round_durations: Vec::new(),
        };

        // The cell is a copy of what the log records, and the log is the authority: a session
        // made resident, a rewind on another host, a follow-up on a worker all reach here with a
        // log the cell has not read. The tools it called likewise.
        self.hydrate_checklist(messages).await;
        self.note_tools_called(messages.as_slice());
        let result = self.run_rounds(messages, &mut run).await;
        self.settle_turn(messages, run, &opening, retention, &result)
            .await;
        result
    }

    /// Create and lock the session this agent's first turn runs in, and seed the cell every tool
    /// and the host read the id from.
    async fn create_session_for_turn(&self) -> Result<Uuid> {
        // Created and locked in one step, the lock taken first. See
        // [`crate::store::Store::create_session_locked`] for why the order is the whole of it.
        let (created, lock) = self
            .store
            .create_session_locked(
                Some(self.cells.cwd.get()),
                // The level this session starts at. The row is the one answer every process
                // reads for a scheduled gate, and a row with no level runs nothing; the screen
                // keeps it current through `HostEvent::PermissionChanged`, ACP through
                // `session/set_mode`. The approvals switch travels beside it for a resume.
                self.cells.permission.get().to_string(),
                self.cells.permission.approvals(),
                None,
                None,
                self.profile(),
                self.project().unwrap_or_default(),
            )
            .await?;
        let id = created.id;
        self.hold_the_lock_on_a_created_session(lock.ok());
        // The cell is the one holder: every tool and the host read the id from here.
        self.cells.session_id.set(id);
        self.cells
            .frontend
            .emit(FrontendEvent::SessionStarted { id })
            .await;
        Ok(id)
    }

    /// Auto-compact if the last turn's context occupancy exceeded the ceiling fraction of the
    /// context window; whether a compaction was attempted.
    ///
    /// This check runs between turns, before the loop opens, which is why it needs no
    /// re-anchoring of its own. Compaction itself is not confined here: the emergency retry, the
    /// agent's own `context_compact` and the same check after each round all run inside the loop
    /// and re-anchor through `TurnRecovery::after_conversation_rewrite`. The answer lets the check
    /// between rounds treat the crossing as answered: a first round still over the ceiling after
    /// one gets nothing from a second pass against the same conversation, and one that failed
    /// would fail the same way.
    async fn compact_before_the_loop(
        &self,
        messages: &mut Conversation,
        cancellation: &CancellationToken,
    ) -> bool {
        let Some(ceiling) = self.auto_compact_ceiling() else {
            return false;
        };
        let last_tokens = self.cells.context_occupancy();
        if last_tokens <= ceiling || messages.len() <= 1 {
            return false;
        }
        let window = self.context_window();
        tracing::info!(
            "auto-compacting: {last_tokens} tokens in context exceeds the ceiling of {ceiling} \
             on the {window} window"
        );
        if let Err(error) = self
            .compact_session(
                messages,
                CompactRequest::new(crate::conversation::CompactionTrigger::Reactive),
                cancellation.clone(),
            )
            .await
        {
            warn_unless_interrupted("auto-compact", &error);
        }
        true
    }

    /// Compact first when a turn in the model's view ended longer ago than
    /// `[session].turn_retention`, so the sweep that follows has a summary to leave in the turn's
    /// place; whether a compaction was attempted. Runs only when the ceiling check attempted none,
    /// so the two never both run on one start.
    async fn compact_for_retention(
        &self,
        messages: &mut Conversation,
        session_id: Uuid,
        cancellation: &CancellationToken,
    ) -> bool {
        let Some(window) = self.options.turn_retention else {
            return false;
        };
        if messages.len() <= 1 {
            return false;
        }
        let cutoff = crate::text::horizon_before(self.store.clock().now(), window);
        match self
            .store
            .view_holds_a_turn_older_than(session_id, cutoff)
            .await
        {
            Ok(true) => {}
            Ok(false) => return false,
            Err(error) => {
                tracing::warn!("failed to read the context's oldest turn for retention: {error}");
                return false;
            }
        }
        let window = crate::text::format_duration_words(window);
        tracing::info!("compacting for turn retention: a turn in context ended over {window} ago");
        let request = CompactRequest {
            trigger: crate::conversation::CompactionTrigger::Retention,
            instructions: Some(format!(
                "Turns older than {window} are deleted once this summary stands in for them; \
                 cover what still matters from them."
            )),
            keep_recent: Some(false),
            request_in_flight: None,
        };
        if let Err(error) = self
            .compact_session(messages, request, cancellation.clone())
            .await
        {
            warn_unless_interrupted("retention compaction", &error);
        }
        true
    }

    /// Delete this session's turns past `[session].turn_retention`, so the `[Retention]` line this
    /// turn is about to carry is true as the model reads it. A deletion the user configured is
    /// reported at the level the session sweep reports at.
    async fn sweep_expired_turns(&self, session_id: Uuid) {
        let Some(window) = self.options.turn_retention else {
            return;
        };
        let cutoff = crate::text::horizon_before(self.store.clock().now(), window);
        match self
            .store
            .delete_expired_turns(cutoff, Some(session_id))
            .await
        {
            Ok(sweep) if !sweep.is_empty() => {
                let line = sweep.describe(window);
                tracing::warn!("{line}");
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("failed to sweep expired turns: {error}"),
        }
    }

    /// Open the turn: render the world state, read what arrived in the inbox, build the user
    /// message, append it and persist it. [`MekaError::EmptyPrompt`] when everything the turn was
    /// opened on was withdrawn while it was starting, with the world snapshot rolled back to what
    /// the model has seen.
    async fn open_turn(
        &self,
        messages: &mut Conversation,
        session_id: Uuid,
        materials: TurnMaterials,
    ) -> Result<TurnOpening> {
        let TurnMaterials {
            spoken,
            images,
            inbox,
            opened_on,
            report,
            outcomes,
            turn_id,
            source,
        } = materials;
        // Read once, so the level the context block tells the model, the one the world state's
        // gates are judged at and the one the turn's row records are one, whatever moves the
        // level while the block is built.
        let permission = self.cells.permission.get();
        // The snapshot rolls back with a withdrawn opening; compaction publishes its own snapshot
        // only after saving the replacement context.
        let current = self.read_world_snapshot(session_id, permission).await;
        let (world_state, world_state_rollback) = {
            let mut last = self.last_rendered_world.write().await;
            let rendered = prompt::render_world_state(&current, last.as_ref());
            let previous = last.replace(current);
            drop(last);
            (rendered, previous)
        };

        // Taken before the block is built, since the block is where it lands. A freshly spawned
        // sub-agent never sees it (its conversation is empty, so `from_events` never set it), but a
        // followed-up one does, and that is deliberate: it really is running against a fresh
        // registry and a fresh read tracker. See `crate::tools::subagent::AgentFollowupTool`.
        let resumed = messages.take_resumed_notice();

        let context_block = self
            .build_live_context(
                session_id,
                &world_state,
                Some(self.context_budget(session_id).await),
                resumed,
                permission,
            )
            .await;
        // What arrived for the session since its last turn rides this one's opening: read here,
        // where every turn passes, rather than at each host's door, and read as late as possible,
        // right ahead of the save that stamps it, so a withdrawal has until then to take an item
        // back. A turn a driver opened on items opens on those and no other: its origin and the ids
        // its host announced it with were decided from the driver's read, so what arrived after
        // that read waits for the turn's next pause. A fire among them is taken under the id it has
        // now: a compaction or a wait for an MCP server can stand between the two reads, an
        // occurrence that joins the fire meanwhile gives it another id, and a turn that held out
        // for the id it was handed would open on nothing for as long as that goes on. The items
        // handed in are also the fallback for a read that fails.
        let handed_in = inbox;
        let inbox = match self
            .store
            .inbox_store()
            .take_pending(session_id, &[], self.store.clock().now())
            .await
        {
            Ok(mut items) => {
                if !handed_in.is_empty() {
                    items.retain(|item| stands_for_any(item, &handed_in));
                }
                items
            }
            Err(error) => {
                tracing::warn!("failed to read the inbox at the turn's opening: {error}");
                handed_in
            }
        };
        if spoken.is_empty() && images.is_empty() && inbox.is_empty() && report.is_none() {
            // Everything this turn was opened on was withdrawn while it was starting. Nothing
            // to say, and a message that says nothing is not sent; the world-state snapshot
            // rendered for it goes back to what the model has actually seen, as a withdrawn
            // prompt's does.
            *self.last_rendered_world.write().await = world_state_rollback;
            if resumed {
                messages.restore_resumed_notice();
            }
            return Err(MekaError::EmptyPrompt);
        }
        // Build the user message once (context block, a report, the words, any input images) and
        // reuse it for both the in-memory append and every persist path below, so attached images
        // survive resume. The report ahead of the words: finished background work is what the
        // words that follow may be about, and a report the model has just read is the one it
        // answers.
        let mut user_message = Message::turn_opening(
            context_block,
            report.into_iter().chain(spoken).collect(),
            images,
        );
        // The items' blocks follow everything the message holds so far.
        let late = late_fires(&inbox, user_message.content.len());
        // After the words, one block each: an item is somebody else's message, and joined to the
        // words it would read as part of them.
        user_message
            .content
            .extend(inbox.iter().map(|item| inbox_block(item, false)));
        let inbox_ids: Vec<Uuid> = inbox.iter().map(|item| item.id).collect();
        // Captured around the append rather than in the `TurnRecovery` literal, which is built
        // after a proactive compaction may have moved the conversation under both. See their
        // field documentation for what each one is measured against. The compaction, if it runs,
        // then replaces this with `SUSPECT_FLOOR_AFTER_REWRITE`.
        let suspect_floor = messages.len();
        messages.append(user_message.clone());
        let prompt_only_events = messages.events_len();
        // Persist the user message eagerly, before the first provider call, or a crash during the
        // provider round trip would lose it from disk. On a transient database failure the lazy
        // save path retries; `user_eagerly_saved` suppresses double-writes on the happy path.
        let user_event = crate::conversation::Event::Append(user_message.clone());
        // The row every message of this turn names, written ahead of the prompt so the prompt is
        // the first row to name it. Best-effort like the counters: a row that could not be
        // written costs the turn its bookkeeping, not its run.
        if let Err(error) = self
            .store
            .turn_store()
            .open_turn(
                session_id,
                turn_id,
                source,
                permission,
                &self.store.clock().now().to_rfc3339(),
            )
            .await
        {
            tracing::warn!("failed to record the turn's opening: {error}");
        }
        let user_eagerly_saved = match self
            .save_event_marking_inbox(session_id, &user_event, &inbox_ids)
            .await
        {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    "failed to persist the user message; retrying on the first provider \
                     response: {error}"
                );
                false
            }
        };
        opened_on.record(&inbox_ids);
        self.cells
            .frontend
            .emit(FrontendEvent::TurnOpened { permission })
            .await;
        // Announced here, where every door's opening passes, and after the save, so an attached
        // image's bytes are usually already where a reader of the announcement fetches them; a
        // save that failed files them with the first provider response instead.
        self.cells
            .frontend
            .emit(FrontendEvent::MessageAppended {
                message: user_message.clone(),
                outcomes: outcomes.clone(),
                late,
            })
            .await;
        Ok(TurnOpening {
            user_message,
            inbox_ids,
            outcomes,
            world_state_rollback,
            resumed,
            suspect_floor,
            prompt_only_events,
            user_eagerly_saved,
        })
    }

    /// Proactive pre-send compaction; whether one was attempted.
    ///
    /// The reactive check at the top of the turn reads the *previous* round's reported usage, so
    /// a turn whose own input jumps over the window (a huge paste, a large tool result carried in)
    /// would be sent uncompacted and hard-fail. Project this request locally (conversation +
    /// system prompt) and compact before sending if it would cross the ceiling.
    /// `estimate_messages` under-reads (no tool schemas), so this is a floor that complements,
    /// not replaces, the reactive check and the overflow recovery in the loop.
    async fn compact_for_projection(
        &self,
        messages: &mut Conversation,
        system_prompt: &str,
        cancellation: &CancellationToken,
        opening: &mut TurnOpening,
    ) -> bool {
        let Some(ceiling) = self.auto_compact_ceiling() else {
            return false;
        };
        if messages.len() <= 1 {
            return false;
        }
        let projected = crate::tokens::estimate_messages(messages.as_slice())
            .saturating_add(crate::tokens::estimate_text(system_prompt));
        if projected <= ceiling {
            return false;
        }
        let window = self.context_window();
        tracing::info!(
            "proactive compaction: projected {projected} input tokens exceeds the ceiling of \
             {ceiling} on the {window} window"
        );
        match self
            .compact_session(
                messages,
                CompactRequest::new(crate::conversation::CompactionTrigger::Proactive),
                cancellation.clone(),
            )
            .await
        {
            // The floor captured at the append counts messages that no longer exist. Left as it
            // was, it lands past the end of the collapsed conversation, clamps to the length, and
            // leaves the degrade-and-retry nothing to look at for the whole turn. See
            // `SUSPECT_FLOOR_AFTER_REWRITE`.
            //
            // The rewrite persisted the prompt too, in the kept tail or inside the boundary's
            // summary, whatever became of the eager save. Saving it again on the 2xx would put a
            // second copy after the boundary.
            Ok(_) => {
                opening.suspect_floor = SUSPECT_FLOOR_AFTER_REWRITE;
                // The rewrite carried the prompt to disk where the eager save could not, and with
                // it the items it holds; see `stamp_appended_after_rewrite`.
                if !opening.user_eagerly_saved
                    && let Err(error) = self
                        .store
                        .inbox_store()
                        .stamp_appended_after_rewrite(&opening.inbox_ids)
                        .await
                {
                    tracing::warn!("failed to stamp the inbox items a rewrite persisted: {error}");
                }
                opening.user_eagerly_saved = true;
            }
            Err(error) => warn_unless_interrupted("proactive compaction", &error),
        }
        true
    }

    /// The rounds of one turn: a request, its answer, and the tools it called, until the model
    /// stops calling any or something ends the turn.
    async fn run_rounds(
        &self,
        messages: &mut Conversation,
        run: &mut TurnRun,
    ) -> Result<TurnOutcome> {
        let session_id = run.session_id;
        // The calls the last round's stream announced and nothing ran: that round ended on a cut
        // or a refusal the turn recovered from, and the next round asks again without them.
        let mut unrun: Vec<(String, bool)> = Vec::new();
        loop {
            // Both exits undo an unvindicated repair first. A degrade that has been applied but
            // not yet retried is parked in memory with no `Event::Repair` on disk, and these are
            // the two ways out of the round that skip the error arm entirely: a repair fires,
            // `continue` returns here, and the turn ends before the provider ever judged it.
            // Leaving it applied would have the model reasoning from a conversation the store has
            // never heard of, while the store still holds the original. Under ACP
            // `client_disconnected` becomes true precisely while a turn is stalled on a failing
            // provider, which is when a repair is most likely to be in flight.
            if run.cancellation.is_canceled() {
                run.recovery.undo_rejected_repair(messages);
                return Err(MekaError::Interrupted);
            }
            // Bail out if the frontend has noticed its client went away (e.g. ACP stdio
            // disconnect). No point burning more provider tokens for an audience that won't see
            // the output. The screen's frontend reports `false` here, so this is a no-op for them.
            if self.cells.frontend.client_disconnected() {
                run.recovery.undo_rejected_repair(messages);
                run.cancellation.cancel(CancelReason::Abandoned);
                return Err(MekaError::Interrupted);
            }
            self.drop_unrun(std::mem::take(&mut unrun)).await;

            // Conversation length behind this request, stamped onto `last_accepted_len` when the
            // provider takes it.
            let sent_len = messages.len();
            // The round's own token, a child of the turn's: an inbox interrupt fires it, so the
            // call returns the way a stop makes it return, and `cancellation` still says which of
            // the two happened.
            let round = run.cancellation.token().child_token();
            let mut progress = StreamProgress::default();
            let (call_result, loaded) = self
                .request_round(messages, run, &round, &mut progress)
                .await;
            unrun = std::mem::take(&mut progress.announced);

            let crate::provider::Completion {
                message: assistant_message,
                stop,
                model,
                usage,
                response_fields,
                ..
            } = match call_result {
                Ok(value) => value,
                Err(MekaError::ContextOverflow(message))
                    if self.auto_compact_ceiling().is_some()
                        && messages.len() > 1
                        && run.recovery.overflow_retries < MAX_OVERFLOW_RETRIES =>
                {
                    run.recovery
                        .recover_from_context_overflow(
                            self,
                            messages,
                            run.cancellation.token(),
                            message,
                        )
                        .await?;
                    continue;
                }
                Err(MekaError::Interrupted)
                    if round.is_cancelled() && !run.cancellation.is_canceled() =>
                {
                    // An inbox interrupt dropped the request before the provider answered, so
                    // nothing was judged and nothing streamed: the message joins the prompt and
                    // the request goes again with it. A repair riding the request is put back
                    // without its tier being counted, since the provider never saw it.
                    run.recovery.unjudge_repair(messages);
                    self.absorb_interrupt(
                        session_id,
                        messages,
                        &mut run.recovery,
                        &run.user_message,
                        None,
                    )
                    .await?;
                    continue;
                }
                Err(error) => {
                    // Unconditionally, before deciding anything else. A repair still applied here
                    // is one the provider has just rejected a second time, so it was not the fix
                    // whatever happens next: another tier measures itself against the
                    // conversation as it really is, and a turn that gives up leaves memory and
                    // store agreeing.
                    run.recovery.undo_rejected_repair(messages);
                    if !rejection_may_blame_content(&error, progress.content_started) {
                        // The same treatment an interrupt gives a half-streamed answer: what
                        // arrived is recorded, and the context keeps it without the calls that
                        // never ran.
                        //
                        // The prompt goes first, as it does on the interrupt arm below: this is
                        // the one exit ahead of the 2xx that persists a row, so a partial written
                        // while the prompt's eager save had failed would replay as an answer
                        // ahead of its question. A prompt the store still cannot take gets no row
                        // for its answer either.
                        if let Some(partial) = progress.partial.take() {
                            let record = self.reply_record(
                                None,
                                Some(crate::conversation::ReplyCut::Failed),
                                partial.model,
                                &partial.usage,
                                partial.response_fields,
                            );
                            self.record_cut_reply(
                                session_id,
                                messages,
                                &mut run.recovery,
                                &run.user_message,
                                partial.message,
                                record,
                                true,
                            )
                            .await;
                        }
                        return Err(error);
                    }
                    // Ahead of the degrade tiers, which reach only what this turn appended and so
                    // would destroy it for a rejection it did not earn.
                    if error.rejects_thinking_signature()
                        && run.recovery.remove_rejected_thinking(messages)
                    {
                        self.cells
                            .frontend
                            .emit(FrontendEvent::Notice(crate::frontend::Notice::warn(
                                THINKING_RETRY_NOTICE.to_string(),
                            )))
                            .await;
                        continue;
                    }
                    // A rejection of a conversation another profile or model produced is the
                    // switcher's to handle, so nothing of the turn is degraded for it: a fallback's
                    // is the operator's, who tests the chain, and the first request since the
                    // session's own switch is the person's, who is told how to go on. A sub-agent
                    // says nothing: its failure reaches its parent, whose screen a notice would
                    // reach, where compacting compacts the parent. An outage is no verdict on the
                    // conversation, so it takes the reprieve and the degrade below.
                    if matches!(error, MekaError::InvalidRequest(_)) {
                        if self.serving_fallback().is_some() {
                            return Err(error);
                        }
                        if let Some(previous) = self.switched_from().await {
                            if self.role.is_root() {
                                self.cells
                                    .frontend
                                    .emit(FrontendEvent::Notice(crate::frontend::Notice::warn(
                                        switch_rejected_notice(&previous),
                                    )))
                                    .await;
                            }
                            return Err(error);
                        }
                    }
                    run.recovery
                        .repair_rejected_content(self, messages, error, run.cancellation.token())
                        .await?;
                    continue;
                }
            };

            let stop_reason = stop.reason;
            let record = self.reply_record(Some(stop), None, model, &usage, response_fields);
            self.accept_round(run, sent_len, &usage, progress.cut).await;

            if let Err(error) = run
                .recovery
                .ensure_prompt_saved(self, session_id, &run.user_message)
                .await
            {
                // The one exit between a 2xx and the persist below, so the repair the 2xx just
                // vindicated has to be put back rather than left applied: persisting it on top of
                // a store whose opening message is missing is exactly what the failure above
                // forbids. Undoing also restores the trailing `Event::Append` that the post-loop
                // `pop_unsaved` looks for, which a trailing `Event::Repair` would have made it
                // silently skip, stranding the prompt in memory too.
                run.recovery.undo_rejected_repair(messages);
                return Err(error);
            }

            run.recovery
                .persist_vindicated_repair(self, session_id)
                .await;

            // And the model has read whatever inbox items the body carried, which is the fact
            // their producers are waiting on. One turn runs per session, so every appended,
            // undelivered item of this session was in this body. After the prompt's save, which is
            // what stamps the opening's items when the eager save had failed; asked before it,
            // they would not be appended yet and would be reported read by some later request.
            match self.store.inbox_store().mark_delivered(session_id).await {
                Ok(item_ids) if !item_ids.is_empty() => {
                    self.cells
                        .frontend
                        .emit(FrontendEvent::InboxDelivered { item_ids })
                        .await;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!("failed to mark inbox items delivered: {error}");
                }
            }

            // What the request budget took out of the body, recorded once, so the body that fit
            // is the body every later request sends and the cache prefix ahead of this turn
            // holds. Ahead of the interrupt and thinking-only exits below, because a redaction is
            // a fact about the request the provider just accepted rather than about how the round
            // ends. Before the round's own messages are appended, since the positions are
            // relative to the tail of the view as the request saw it.
            let redacted = std::mem::take(&mut *crate::sync::lock(&self.pending_redactions));
            if !redacted.is_empty() {
                let redaction = messages.redact_images(redacted);
                // Its own write rather than part of the round's, which the exits below never
                // reach. A failed write leaves the view redacted in memory, so the turn goes on;
                // the cost is one more redaction once the store's view is loaded again, on a
                // resume or the reload a later failed save forces.
                if let Err(error) = self.save_event(session_id, &redaction).await {
                    tracing::warn!("failed to persist the image redaction: {error}");
                }
            }

            if run.cancellation.is_canceled() {
                // Stopped: what arrived is recorded as it arrived, cut only when the stop cut the
                // stream, and the context keeps it without the calls that never ran, which no
                // result would answer.
                let record = if progress.cut {
                    crate::conversation::ReplyRecord {
                        stop: None,
                        cut: Some(crate::conversation::ReplyCut::Stopped),
                        ..record
                    }
                } else {
                    // The reply ended before the stop, so it is said as every reply that ends
                    // is, the way a replay of the log says it.
                    if !self.options.streaming {
                        self.show_whole_reply(&assistant_message).await;
                    }
                    if assistant_message.holds_no_answer() {
                        self.cells.frontend.emit(FrontendEvent::NoAnswer).await;
                    }
                    record
                };
                self.record_cut_reply(
                    session_id,
                    messages,
                    &mut run.recovery,
                    &run.user_message,
                    assistant_message,
                    record,
                    true,
                )
                .await;
                return Err(MekaError::Interrupted);
            }
            if progress.cut {
                // An inbox interrupt cut the stream after the provider had answered. What arrived
                // is kept as the answer so far, the message follows it, and the turn goes on:
                // same turn, no terminal, the way a person is cut off and told the next thing.
                let record = crate::conversation::ReplyRecord {
                    stop: None,
                    cut: Some(crate::conversation::ReplyCut::Interrupted),
                    ..record
                };
                self.absorb_interrupt(
                    session_id,
                    messages,
                    &mut run.recovery,
                    &run.user_message,
                    Some((assistant_message, record)),
                )
                .await?;
                continue;
            }

            // Run tools based on the *presence* of tool-call blocks, not the reported stop reason:
            // stop reasons are advisory and providers sometimes mislabel a tool turn as a plain
            // end, but any tool call the model made must be answered with a result or the next
            // request is invalid. A call whose arguments never finished is among them, refused for
            // what it sent, so executing whatever is present is safe.
            let has_tool_calls = assistant_message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
            let has_visible_text = assistant_message.has_visible_text();

            if !self.options.streaming {
                self.show_whole_reply(&assistant_message).await;
            }
            if assistant_message.holds_no_answer() {
                self.cells.frontend.emit(FrontendEvent::NoAnswer).await;
            }

            if should_nudge_thinking_only(
                has_tool_calls,
                has_visible_text,
                &stop_reason,
                run.recovery.thinking_only_nudged,
            ) {
                let reply = crate::conversation::RecordedMessage {
                    message: assistant_message,
                    reply: Some(record),
                };
                run.recovery
                    .nudge_thinking_only(self, session_id, messages, &reply)
                    .await?;
                continue;
            }

            // A reply that stops with checklist items open is not the end of the turn. The model
            // committed to them, so it is shown what is open and answers again, until every item
            // is disposed of or the cap says the nudging is going nowhere; then the turn ends with
            // the items where they are, and the notice says so.
            if !has_tool_calls {
                let state = self.cells.checklist.get();
                let reported =
                    crate::tools::checklist::reported_tasks(&self.store, session_id, &state).await;
                let open = state.open_items(&reported).len();
                if should_nudge_checklist(
                    has_tool_calls,
                    &stop_reason,
                    open,
                    run.recovery.checklist_nudges,
                    run.recovery.checklist_nudges_this_turn,
                ) {
                    let nudge = prompt::render_checklist_nudge(&state, &reported);
                    let reply = crate::conversation::RecordedMessage {
                        message: assistant_message,
                        reply: Some(record),
                    };
                    run.recovery
                        .nudge_checklist(self, session_id, messages, &reply, nudge, open)
                        .await?;
                    continue;
                }
                if open > 0 && matches!(stop_reason, StopReason::EndTurn | StopReason::Unknown) {
                    // Whichever bound ended it; the turn's own is the last word when both did.
                    let notice =
                        if run.recovery.checklist_nudges_this_turn >= CHECKLIST_NUDGES_PER_TURN {
                            crate::frontend::Notice::checklist_left_open(
                                open,
                                CHECKLIST_NUDGES_PER_TURN,
                                true,
                            )
                        } else {
                            crate::frontend::Notice::checklist_left_open(
                                open,
                                CHECKLIST_NUDGE_LIMIT,
                                false,
                            )
                        };
                    self.cells
                        .frontend
                        .emit(FrontendEvent::Notice(notice))
                        .await;
                }
            }

            // Append in memory now so the next iteration sees the full state; defer the DB save
            // to the branches below (atomic with results on the tool path, standalone otherwise).
            messages.append(assistant_message.clone());
            let round_events = vec![crate::store::RecordedEvent::reply(
                assistant_message.clone(),
                record.clone(),
            )];

            if !has_tool_calls {
                // The end of a reply is a round boundary like a tool round's: a steer, an
                // interrupt or a finished task that arrived while the model wrote it is answered
                // in this turn rather than left for whichever turn opens next. Only a reply that
                // ended normally; a cut or a refusal ends the turn with what it is.
                if matches!(stop_reason, StopReason::EndTurn | StopReason::Unknown) {
                    let arrivals = self
                        .take_arrivals(session_id, &run.recovery.inbox_ids)
                        .await;
                    if !arrivals.is_empty() {
                        self.append_reply_arrivals(session_id, messages, round_events, arrivals)
                            .await?;
                        continue;
                    }
                }
                // No tool calls: the assistant message stands alone and ends the turn. Save it
                // before returning so the persistent log includes it.
                self.save_events_atomic(session_id, round_events).await?;
                return Ok(TurnOutcome::of_reply(stop_reason, &assistant_message));
            }

            // One that says it simply ended is a provider mislabeling a round, the bug this
            // presence check guards against.
            if stop_reason == StopReason::EndTurn {
                tracing::warn!(
                    "assistant message carries tool calls but stop_reason is end_turn; executing \
                     them anyway"
                );
            }
            // What the round runs is what its message holds; a call the stream announced on an
            // attempt it then retried, which did not come again, is not among them.
            let mut running: Vec<&str> = assistant_message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse { id, .. } => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            let mut unstarted = Vec::new();
            unrun.retain(
                |(id, started)| match running.iter().position(|running| running == id) {
                    Some(place) => {
                        if !*started {
                            unstarted.push(id.clone());
                        }
                        running.remove(place);
                        false
                    }
                    None => true,
                },
            );
            self.drop_unrun(std::mem::take(&mut unrun)).await;
            // A call the stream opened and the reply closed without its end, refused for the
            // arguments that never finished, is shown as it runs.
            if self.options.streaming {
                for block in &assistant_message.content {
                    if let ContentBlock::ToolUse {
                        id,
                        name,
                        input,
                        unparsed,
                        ..
                    } = block
                        && unstarted.contains(id)
                    {
                        self.cells
                            .frontend
                            .emit(FrontendEvent::ToolCallStarted {
                                id: id.clone(),
                                name: name.clone(),
                                input: input.clone(),
                                display_summary: None,
                                unparsed: unparsed.clone(),
                            })
                            .await;
                    }
                }
            }
            let ran = self
                .run_tool_round(messages, run, &assistant_message, &loaded, round_events)
                .await;
            // A reply that made calls and stopped for a reason that is not a round's is said once
            // its round has run, however it ended, where a replay of the log says it after the
            // round's results.
            if !matches!(stop_reason, StopReason::ToolUse | StopReason::EndTurn) {
                self.cells
                    .frontend
                    .emit(FrontendEvent::ReplyStopped { stop_reason })
                    .await;
            }
            ran?;
            // A tool round is not the stall the cap counts, whatever it did.
            run.recovery.checklist_nudges = 0;

            // A compaction `context_compact` asked for, run here rather than after the loop so
            // the agent that chose the moment gets to act on the result: it takes its checkpoint,
            // then this turn carries on against the summary.
            let compaction_attempted_this_round =
                self.compact_at_the_agents_request(messages, run).await;
            self.compact_between_rounds(messages, run, compaction_attempted_this_round)
                .await;
        }
    }

    /// What arrived while the model worked, read at a round boundary: the inbox items that reach
    /// a running turn, steers and interrupts, while a followup waits for the turn to end; and the
    /// background outcomes that landed, which the model started and did not wait for. Items the
    /// turn already carries (`carried`, the opening's, pending still if the prompt's save failed
    /// and the lazy one is yet to run) are left out. The one read for a tool round's results, for
    /// a nudge and for an interrupt, so the three cannot disagree about what a boundary takes. A
    /// read that fails takes nothing; the item waits for the next boundary, as every other inbox
    /// read degrades, and an outcome for the next boundary or the turn's end.
    pub(super) async fn take_arrivals(&self, session_id: Uuid, carried: &[Uuid]) -> Arrivals {
        let items = match self
            .store
            .inbox_store()
            .take_pending(
                session_id,
                &[
                    crate::store::inbox::InboxClass::Steer,
                    crate::store::inbox::InboxClass::Interrupt,
                ],
                self.store.clock().now(),
            )
            .await
        {
            Ok(mut items) => {
                items.retain(|item| !carried.contains(&item.id));
                items
            }
            Err(error) => {
                tracing::warn!("failed to read the inbox at a round boundary: {error}");
                Vec::new()
            }
        };
        // Only where the switch is on: a worker, and a session on a host that turned it off, has
        // no task to report and pays no query per round. The turn is running, so the readiness
        // question the hosts' claim asks first is answered.
        let outcomes = if self.background_enabled() {
            crate::background::claim_outcomes_now(&self.store, session_id).await
        } else {
            Vec::new()
        };
        Arrivals::new(items, outcomes)
    }

    /// The tools the model has loaded in `events`, and the set a request carries for them, both
    /// read off the wire serving now.
    pub(super) fn request_tools(
        &self,
        events: &[crate::conversation::Event],
    ) -> (Vec<String>, crate::tools::ActiveTools) {
        let loaded = crate::tools::load_tool::extract_loaded_tool_names_from_events(
            events,
            self.tool_registry.deferred_tool_delivery(),
        );
        let active = self.tool_registry.active_tools(&loaded);
        (loaded, active)
    }

    /// One request: the active tool set, the overhead it costs the gauge, and the provider's
    /// answer, streamed or whole. Returns the tools the model has loaded with it, which the tool
    /// round reads too.
    async fn request_round(
        &self,
        messages: &Conversation,
        run: &mut TurnRun,
        round: &CancellationToken,
        progress: &mut StreamProgress,
    ) -> (Result<crate::provider::Completion>, Vec<String>) {
        // Whatever a request that never reached this point reported is not about the view this
        // request is built from.
        crate::sync::lock(&self.pending_redactions).clear();
        // The conversation as it stands, whole. The context ceiling and compaction are its only
        // bound: a cap on the message count drops history nothing has summarized, and the model
        // forgets it with no trace on any surface. Copied for the streaming path alone, whose
        // spawned task needs an owned slice.
        let api_messages: &[Message] = messages.as_slice();

        // Recompute the active tool set every iteration so a `tool_load` call earlier in this
        // turn becomes visible to the model on the very next request, without mutating any
        // registry state.
        //
        // Read from events (not the materialized slice) so the deferred-tool snapshot stored on
        // `Event::CompactBoundary` survives across compaction; otherwise tools the model loaded
        // pre-compaction would silently drop out of the active set on the next turn.
        let (loaded, active) = self.request_tools(messages.events());
        let tools: Arc<[ToolDefinition]> = Arc::from(active.definitions);
        let deferred_tools: Arc<[ToolDefinition]> = Arc::from(active.deferred_definitions);
        // What a fallback onto another profile sends instead: which tools a wire carries, and how
        // it carries the deferred ones, are the serving profile's.
        let rebuild = || self.request_tools(messages.events()).1;

        // The part of the window that is not conversation, for `context_check` to report.
        // Re-stamped per round because the active tool set grows as `tool_load` pulls in deferred
        // schemas. Written, never read by the agent: an estimate is fine for informing the
        // model's decision, while the agent's own thresholds run off the provider's exact
        // numbers.
        self.cells.context_overhead.store(
            crate::tokens::estimate_text(&run.system_prompt).saturating_add(active.schema_tokens),
            std::sync::atomic::Ordering::Relaxed,
        );

        let watcher = watch_for_interrupts(
            self.store.inbox_store(),
            run.session_id,
            run.recovery.inbox_ids.clone(),
            round.clone(),
        );
        let request_attribution = run.attribution.for_request(
            run.last_round_durations.clone(),
            self.session_stats.tools_used(),
            self.take_context_compacted(),
        );
        // Streaming and blocking paths converge on a `Completion`. The blocking provider call
        // surfaces notices in it (no event channel); they are forwarded to the frontend here so the
        // user sees the same advisories the streaming path emits inline via `StreamEvent::Notice`.
        let call_result = if self.options.streaming {
            self.run_streaming(
                Arc::clone(&run.system_prompt),
                Arc::from(api_messages),
                (tools, deferred_tools),
                &rebuild,
                request_attribution,
                round.clone(),
                progress,
            )
            .await
        } else {
            // Non-streaming is fully atomic (nothing is visible until this returns `Ok`), so
            // `content_started` is always `false` here, and every retryable failure is retried up
            // to the cap regardless of prior attempts.
            match self
                .complete_with_retry(
                    "the turn's provider call",
                    CompletionRequest::new(&run.system_prompt, api_messages, &tools)
                        .declaring(&deferred_tools)
                        .attributed(request_attribution),
                    Some(&rebuild),
                    round,
                    round,
                )
                .await
            {
                Ok(mut completion) => {
                    for notice in std::mem::take(&mut completion.notices) {
                        self.forward_notice(notice).await;
                    }
                    Ok(completion)
                }
                Err(error) => Err(error),
            }
        };
        // Before the tools run, or the poll would go on for the length of the round.
        drop(watcher);
        (call_result, loaded)
    }

    /// The provider accepted the request: everything in it is known-good, its usage is the
    /// occupancy the gauge and the ceiling read, and it counts toward the turn.
    async fn accept_round(
        &self,
        run: &mut TurnRun,
        sent_len: usize,
        usage: &crate::stats::TokenUsage,
        cut: bool,
    ) {
        // Only what comes after the accepted body can be blamed for a later rejection, what a
        // reload brought back included.
        self.last_accepted_len
            .store(sent_len, std::sync::atomic::Ordering::Relaxed);
        self.note_served();
        *crate::sync::lock(&self.unaccepted_from) = None;
        run.recovery.note_request_accepted();

        // Total of all tiers including output = everything in context as of this exchange, which
        // is what the next request re-sends (minus the new user prompt). Summing the input tiers
        // + output (Claude reports cached tokens in separate fields) is the true occupancy and
        // what the `/status` gauge and the auto-compact ceiling read.
        //
        // Unless the stream was cut before it measured anything: a stream a stop ends before its
        // last event, on a backend that reports usage there alone (both OpenAI wires), has
        // measured nothing, and recording its zero would read as an empty context: the ceiling
        // check would stay silent until the next uncut round. The last measurement stands
        // instead. A reply that arrived whole and reports nothing is recorded as it always was: a
        // zero from a server that ignores `include_usage` is all the gauge can know, and the
        // reservations a measurement clears must not outlive the round that made them.
        if !(cut && usage.is_empty()) {
            self.record_context_tokens(
                usage
                    .input_tokens
                    .saturating_add(usage.cache_creation_input_tokens)
                    .saturating_add(usage.cache_read_input_tokens)
                    .saturating_add(usage.output_tokens),
            )
            .await;
        }
        run.turn_usage.add(usage);
        tracing::debug!(
            "round usage: input={input} cache_creation={cache_creation} cache_read={cache_read} \
             output={output} messages={sent_len} subagent={subagent}",
            input = usage.input_tokens,
            cache_creation = usage.cache_creation_input_tokens,
            cache_read = usage.cache_read_input_tokens,
            output = usage.output_tokens,
            subagent = !self.role.is_root()
        );
    }

    /// Show a whole reply the way the streaming path showed it as it arrived.
    ///
    /// The blocking path returns the message whole, with no event channel to have put anything
    /// on while it was being written. Every frontend renders assistant text from
    /// `AssistantTextDelta` and nothing else carries it, so without this a turn that succeeded
    /// shows the user nothing at all. Emitted per round, matching the streaming path, so text the
    /// model writes before a tool call still precedes the indicator `execute_tool_calls` emits for
    /// it, and ahead of the thinking-only nudge, so a round that reasoned without answering still
    /// shows its reasoning as it does when streaming.
    ///
    /// Reasoning goes through the same shape, delta then block, which is what makes
    /// `ThinkingDelta`'s promise hold on this path too: a frontend reading the deltas gets one
    /// covering the whole block rather than nothing at all.
    async fn show_whole_reply(&self, assistant_message: &Message) {
        for block in &assistant_message.content {
            match block {
                // A refusal's words are the model's, shown as a streamed one's are.
                ContentBlock::Text { text, .. } | ContentBlock::Refusal { text, .. } => {
                    self.cells
                        .frontend
                        .emit(FrontendEvent::AssistantTextDelta(text.clone()))
                        .await;
                }
                // `trim` rather than `is_empty`, matching the question replay asks of the same
                // block in `render::render_message_history`: a block of whitespace has nothing to
                // show, and the two must not disagree about that or a resumed transcript gains a
                // block the live turn skipped.
                ContentBlock::Thinking { parts, .. }
                    if !crate::conversation::reasoning_text(parts).trim().is_empty() =>
                {
                    let thinking = crate::conversation::reasoning_text(parts);
                    self.cells
                        .frontend
                        .emit(FrontendEvent::ThinkingDelta(thinking.clone()))
                        .await;
                    self.cells
                        .frontend
                        .emit(FrontendEvent::ThinkingBlock { content: thinking })
                        .await;
                }
                ContentBlock::RedactedThinking { .. } => {
                    self.cells
                        .frontend
                        .emit(FrontendEvent::RedactedThinking)
                        .await;
                }
                _ => {}
            }
        }
    }

    /// Tell the frontend each call in `unrun` will not run.
    async fn drop_unrun(&self, unrun: Vec<(String, bool)>) {
        for (id, started) in unrun {
            self.cells
                .frontend
                .emit(FrontendEvent::ToolCallDropped { id, started })
                .await;
        }
    }

    /// Run the round's tool calls, size their results and announce each call's end with what its
    /// result then holds, read what arrived while they ran, and persist the round as one unit with
    /// the assistant message that opened it.
    async fn run_tool_round(
        &self,
        messages: &mut Conversation,
        run: &mut TurnRun,
        assistant_message: &Message,
        loaded: &[String],
        mut round_events: Vec<crate::store::RecordedEvent>,
    ) -> Result<()> {
        let session_id = run.session_id;
        let (mut tool_results, tool_durations, inline_results, completions) = self
            .execute_tool_calls(
                assistant_message,
                loaded,
                &run.attribution,
                run.cancellation.token().clone(),
            )
            .await;
        run.last_round_durations = tool_durations;

        if let Err(error) = crate::tools::scratchpad::save_explicit_scratchpad_results(
            &self.store,
            session_id,
            &self.tool_registry.inherited_scratchpad_names(),
            &inline_results,
            assistant_message,
            &mut tool_results,
        )
        .await
        {
            tracing::warn!("failed to save explicit scratchpad results: {error}");
        }

        // Take the per-turn hints. This both snapshots them for the call below and clears them,
        // so a long session doesn't accumulate entries for tool calls that already ran.
        let hints_snapshot = std::mem::take(&mut *self.scratchpad_hints.write().await);
        if let Err(error) = crate::tools::scratchpad::persist_oversized_results(
            &self.store,
            session_id,
            assistant_message,
            &mut tool_results,
            &hints_snapshot,
        )
        .await
        {
            tracing::warn!("failed to persist oversized tool results: {error}");
        }
        self.announce_completions(&tool_results, completions).await;

        // The round boundary is where what arrived while the tools ran is read: after the
        // results, in the same user message, which every wire accepts and which keeps the cache
        // prefix ahead of it intact. Read here, and the items stamped with the round below, so
        // their text and their stamp are one write.
        let arrivals = self
            .take_arrivals(session_id, &run.recovery.inbox_ids)
            .await;
        tool_results.extend(arrivals.blocks());

        let result_message = Message {
            role: Role::User,
            content: tool_results,
            provider_fields: None,
        };

        // Save assistant + tool-results together in one transaction. Both rows commit or neither
        // does: no dangling assistant-with-tool_use that the provider would reject on the next
        // iteration.
        //
        // The results reach memory *before* the save is judged, for the same reason. The tools have
        // run, so the only conversation that describes what happened is one that ends on their
        // results; breaking out with the assistant's calls still unanswered left the session
        // rejected by the provider on every later turn until a `/rewind`. A store that cannot take
        // the round leaves disk one round behind memory until the next turn, which starts from what
        // the store holds, as a resume does: a prompt with no reply, never a half round, since the
        // pair is written as one unit or not at all.
        round_events.push(crate::conversation::Event::Append(result_message.clone()).into());
        let tool_calls = result_message.content.len();
        messages.append(result_message);
        self.save_carrying(session_id, round_events, &arrivals)
            .await
            .map_err(|error| {
                tracing::warn!(
                    "failed to persist a tool round ({tool_calls} tool call(s)); a resume will \
                     not carry it: {error}"
                );
                error
            })?;
        arrivals.announce(&self.cells.frontend).await;
        Ok(())
    }

    /// Run the compaction `context_compact` asked for during this round, if any; whether one was
    /// attempted.
    ///
    /// After the whole batch, not the moment the tool ran: a `context_compact` issued alongside
    /// other calls lets their results into the conversation being summarized, and `keep_recent`
    /// (default true) keeps that fresh tail verbatim.
    async fn compact_at_the_agents_request(
        &self,
        messages: &mut Conversation,
        run: &mut TurnRun,
    ) -> bool {
        // The guard is dropped before the `.await` below; held across one it would make this
        // future non-`Send` and break every `tokio::spawn` of a turn.
        let Some(request) = crate::sync::lock(&self.cells.pending_compaction).take() else {
            return false;
        };
        // An early-out, not the safety net. `context_compact` ignores its cancellation token, so
        // the request outlives an interrupt; starting a compaction on a turn the user has stopped
        // spends a checkpoint attempt and a summarizer call for a result that is then thrown
        // away. The guarantee that the window survives lives at the other end, in
        // `compact_session`, which refuses to rewrite on a fired token and catches the interrupt
        // that arrives after this point too. The loop head breaks the turn on the next pass, so
        // dropping the request here is all that is owed.
        if run.cancellation.is_canceled() {
            tracing::debug!("dropping a compaction request on an interrupted turn");
            return false;
        }
        if run.recovery.requested_compactions >= MAX_REQUESTED_COMPACTIONS {
            tracing::info!(
                "ignoring a second compaction request in one turn; the agent may ask again next \
                 turn"
            );
            return false;
        }
        run.recovery.requested_compactions += 1;
        tracing::info!("compacting at the agent's request");
        match self
            .compact_session(
                messages,
                request.answering(run.recovery.request_in_flight.clone()),
                run.cancellation.token().clone(),
            )
            .await
        {
            // Every index the turn holds addresses the conversation this just replaced.
            Ok(_) => run.recovery.after_conversation_rewrite(),
            // An interrupt is not a failure to report: the loop's own check breaks the turn on
            // the next pass, and warning here would put a line about compaction in front of every
            // Ctrl+C that lands during one.
            Err(_) if run.cancellation.is_canceled() => {}
            // Non-fatal otherwise, as it is on the post-loop path: the turn's own work is what the
            // user asked for, and it can still finish uncompacted.
            Err(error) => tracing::warn!("requested compaction failed: {error}"),
        }
        true
    }

    /// The question the turn's start asks, asked after every round: the checks between turns let
    /// a long tool loop carry the context any distance past the ceiling, with the provider's
    /// rejection as the only stop. Here the overshoot is one round's results. The occupancy is
    /// the round's own measurement plus what its whole reads reserved; the rest of its results
    /// are bounded and land in the next measurement.
    ///
    /// Once per crossing: a compaction that leaves the context past the line, this round's own
    /// included, gets nothing from a second pass, so the flag holds until a measurement reads
    /// under the ceiling. An attempt the agent made this round counts whether or not it
    /// succeeded: a second try against the same conversation would fail the same way.
    async fn compact_between_rounds(
        &self,
        messages: &mut Conversation,
        run: &mut TurnRun,
        attempted_this_round: bool,
    ) {
        let occupancy = self.cells.context_occupancy();
        match self.auto_compact_ceiling() {
            Some(ceiling) if occupancy > ceiling => {
                if attempted_this_round || run.recovery.ceiling_compacted {
                    run.recovery.ceiling_compacted = true;
                    return;
                }
                if run.cancellation.is_canceled() {
                    return;
                }
                run.recovery.ceiling_compacted = true;
                let window = self.context_window();
                tracing::info!(
                    "compacting between rounds: {occupancy} tokens in context exceeds the ceiling \
                     of {ceiling} on the {window} window"
                );
                match self
                    .compact_session(
                        messages,
                        CompactRequest::new(crate::conversation::CompactionTrigger::Reactive)
                            .answering(run.recovery.request_in_flight.clone()),
                        run.cancellation.token().clone(),
                    )
                    .await
                {
                    Ok(_) => run.recovery.after_conversation_rewrite(),
                    Err(_) if run.cancellation.is_canceled() => {}
                    Err(error) => tracing::warn!("compaction between rounds failed: {error}"),
                }
            }
            _ => run.recovery.ceiling_compacted = false,
        }
    }

    /// Record a turn that ended before its row was written, when the compactions it ran on its
    /// way in spent something or may have written rows that name it: the row they name, closed
    /// with how the turn ended and what they spent, so the session's turns account for both.
    async fn settle_unopened_turn(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        source: crate::turn::TurnSource,
        error: &MekaError,
        compacted: bool,
    ) {
        let spent = std::mem::take(&mut *crate::sync::lock(&self.compaction_spend));
        if spent.is_empty() && !compacted {
            return;
        }
        if !spent.is_empty()
            && self.role.is_root()
            && let Err(error) = self
                .store
                .save_session_stats(session_id, &self.session_stats.snapshot())
                .await
        {
            tracing::warn!("failed to persist session stats: {error}");
        }
        if let Err(error) = self
            .store
            .turn_store()
            .open_turn(
                session_id,
                turn_id,
                source,
                self.cells.permission.get(),
                &self.store.clock().now().to_rfc3339(),
            )
            .await
        {
            tracing::warn!("failed to record the turn: {error}");
            return;
        }
        let usage = crate::turn::TurnUsage::from(&spent);
        let ending = match error {
            // Everything the turn was opened on was taken back while it was starting. Nothing
            // failed, and its driver closes it as a turn somebody stopped; the row says the same.
            MekaError::EmptyPrompt => {
                crate::turn::TurnEnding::canceled(usage, CancelReason::Client)
            }
            _ => crate::turn::TurnEnding::failed(error, usage),
        }
        .served_by(self.serving_fallback());
        if let Err(error) = self.store.turn_store().close_turn(turn_id, &ending).await {
            tracing::warn!("failed to record the turn's ending: {error}");
        }
    }

    /// Settle the turn whatever its result: the counters, the usage event, what becomes of a
    /// prompt the turn could not answer, and a compaction request the loop's own drain never
    /// reached.
    async fn settle_turn(
        &self,
        messages: &mut Conversation,
        run: TurnRun,
        opening: &TurnOpening,
        retention: PromptRetention,
        result: &Result<TurnOutcome>,
    ) {
        let TurnRun {
            session_id,
            turn_id,
            cancellation,
            recovery,
            turn_usage,
            ..
        } = run;
        // Rolled into the session-level counters surfaced by `/status` here rather than inside
        // the round, so a single reading reflects whole turns. A completed turn counts as one; a
        // turn that failed or was canceled still spent what its finished rounds reported, and
        // that spend is kept the way compaction's is, without counting a turn. A worker shares its
        // root's counters, so its turns are the root's spend and not the root's turns.
        if result.is_ok() && self.role.is_root() {
            self.session_stats.record_turn(&turn_usage);
        } else {
            self.session_stats.record_untracked_tokens(&turn_usage);
        }
        // Its rounds and the compactions it ran, whose spend the counters took as each ran.
        let mut spent = turn_usage;
        spent.add(&std::mem::take(&mut *crate::sync::lock(
            &self.compaction_spend,
        )));
        // Persist the cumulative counters onto the session row so `/status` survives resume.
        // Best-effort: a DB hiccup must not fail the turn. Only the root agent writes; a
        // sub-agent shares the parent's `SessionStats` (rolling its usage into the parent's
        // totals) but owns a child session row, so letting it write would stamp the
        // parent-inclusive totals onto the child.
        if (result.is_ok() || !spent.is_empty())
            && self.role.is_root()
            && let Err(error) = self
                .store
                .save_session_stats(session_id, &self.session_stats.snapshot())
                .await
        {
            tracing::warn!("failed to persist session stats: {error}");
        }
        // The turn's row closes beside the counters, so a reader that was not watching learns how
        // it ended and what it spent. Closed for a sub-agent's turn as well: the counter write
        // skips a sub-agent to keep the parent's totals off the child, and a turn is the child's
        // own.
        let usage = crate::turn::TurnUsage::from(&spent);
        let ending = match result {
            Ok(outcome) => crate::turn::TurnEnding::succeeded(outcome.stop_reason, usage),
            // Every stop goes through the signal and names itself; a bare one, which nothing
            // fires, reads as asked for.
            Err(MekaError::Interrupted) => crate::turn::TurnEnding::canceled(
                usage,
                cancellation.reason().unwrap_or(CancelReason::Client),
            ),
            Err(error) => crate::turn::TurnEnding::failed(error, usage),
        }
        // Read before the turn's scope drops and the named profile comes back.
        .served_by(self.serving_fallback());
        if let Err(error) = self.store.turn_store().close_turn(turn_id, &ending).await {
            tracing::warn!("failed to record the turn's ending: {error}");
        }
        if result.is_ok() {
            // The usage event doubles as the completed turn's summary (the HTTP blocking response
            // carries it); a failed turn answers with its error, and `/status` reads the stats.
            self.cells
                .frontend
                .emit(FrontendEvent::TokenUsage(spent))
                .await;
            self.cells.frontend.emit(FrontendEvent::TurnFinished).await;
        }
        // Last, since a feed built from it closes on it: nothing the turn says follows.
        self.cells
            .frontend
            .emit(FrontendEvent::TurnEnded { turn_id, ending })
            .await;

        match result {
            // A prompt its caller will produce again is withdrawn when the turn produced nothing
            // at all, however it ended: a recurring schedule regenerates it on its next occurrence,
            // and a drained `meka serve` hands the occurrence back, so keeping it guarantees a
            // duplicate; an HTTP client that asked for this resends. The log-length condition is
            // the one that decides: an unchanged count since the prompt means nothing appended,
            // where the materialized tail alone cannot tell a prompt from a compaction summary.
            // `a_fire_interrupted_before_it_began_withdraws_its_prompt` pins the shape.
            Err(_)
                if recovery.retention == PromptRetention::Withdraw
                    && messages.events_len() == recovery.prompt_only_events
                    && messages.ends_on_a_turn_opening() =>
            {
                // A prompt that stays carries its world state and its resumed notice into the next
                // request, so neither is owed again.
                if recovery
                    .withdraw_unanswered_prompt(self, session_id, messages)
                    .await
                {
                    *self.last_rendered_world.write().await = opening.world_state_rollback.clone();
                    if opening.resumed {
                        messages.restore_resumed_notice();
                    }
                }
            }
            Err(MekaError::Interrupted) if !recovery.user_saved => {
                let user_event = crate::conversation::Event::Append(opening.user_message.clone());
                if let Err(error) = self
                    .save_event_marking_inbox(session_id, &user_event, &recovery.inbox_ids)
                    .await
                {
                    tracing::warn!("failed to save user message on interruption: {error}");
                    self.put_back(&opening.outcomes).await;
                }
            }
            // Saved rather than popped, because `Keep` means the prompt carries something that
            // exists nowhere else. This arm is reached only when the eager persist failed, so
            // popping would take a delivered background outcome out of the conversation as well
            // as off disk, and its row is already stamped and never handed out again.
            //
            // Reached by dropping `messages` under a live connection; see
            // `a_kept_prompt_survives_a_turn_whose_store_could_not_persist_it`.
            Err(error)
                if !matches!(error, MekaError::Interrupted)
                    && !recovery.user_saved
                    && retention == PromptRetention::Keep =>
            {
                let user_event = crate::conversation::Event::Append(opening.user_message.clone());
                if let Err(error) = self
                    .save_event_marking_inbox(session_id, &user_event, &recovery.inbox_ids)
                    .await
                {
                    tracing::warn!("failed to save user message after a failed turn: {error}");
                    self.put_back(&opening.outcomes).await;
                }
            }
            Err(error) if !matches!(error, MekaError::Interrupted) && !recovery.user_saved => {
                if messages.pop_unsaved().is_some() {
                    self.cells
                        .frontend
                        .emit(FrontendEvent::PromptWithdrawn)
                        .await;
                }
                // The popped message carried this turn's world-state announcement, so put the
                // snapshot back to what the model has actually seen. The next turn then
                // re-renders the change rather than assuming it was already delivered.
                *self.last_rendered_world.write().await = opening.world_state_rollback.clone();
                // Same withdrawal for the resume notice, which rode that message and nothing
                // else.
                if opening.resumed {
                    messages.restore_resumed_notice();
                }
            }
            _ => {}
        }

        // The sweeper for a request the tool loop's own drain never reached: a turn that parked
        // one and then failed before that drain. Dropped rather than acted on, since that turn has
        // just popped or repaired its own messages, and emptied so it cannot fire against a later,
        // unrelated turn; the agent can ask again on a turn that works. A turn that ended well
        // drained its request already, since a tool call is never a turn's last round.
        drop(crate::sync::lock(&self.cells.pending_compaction).take());
    }

    /// Hand a provider advisory to the frontend, counting what it reports against this session.
    ///
    /// Counted here rather than by the provider, which is cached per profile and cannot tell whose
    /// session the request was. The one door for the turn's two attempt paths and both compaction
    /// requests, so a redaction during a summary reaches `/status` like one during a turn.
    pub(super) async fn forward_notice(&self, notice: crate::frontend::Notice) {
        if let Some(redaction) = &notice.redaction {
            // A retried attempt rebuilds the same body and reports the same positions again. Each
            // is recorded once, and a report that adds none is neither counted nor shown: the
            // counters would otherwise grow with every transient failure, and the user would read
            // one redaction as two.
            let adds_nothing = {
                let mut pending = crate::sync::lock(&self.pending_redactions);
                let fresh: Vec<_> = redaction
                    .positions
                    .iter()
                    .filter(|position| !pending.contains(position))
                    .cloned()
                    .collect();
                let adds_nothing = fresh.is_empty() && !redaction.positions.is_empty();
                pending.extend(fresh);
                adds_nothing
            };
            if adds_nothing {
                return;
            }
            self.session_stats.record_redaction(redaction);
        }
        self.cells
            .frontend
            .emit(FrontendEvent::Notice(notice))
            .await;
    }

    /// Record `reply`, a reply the turn did not run on to its calls, as it arrived under `record`,
    /// in the store and in memory, with the context keeping what [`cut_reply_rows`] says of it
    /// (`kept` as there). The prompt is saved first, so a reply never replays ahead of its
    /// question; a store that takes neither leaves the turn as it was, which a warning says. A
    /// reply the context keeps none of leaves a prompt that stood alone standing so, for the
    /// withdrawal a failed turn makes.
    #[allow(
        clippy::too_many_arguments,
        reason = "the turn's state, the prompt it answers and the reply with its record"
    )]
    async fn record_cut_reply(
        &self,
        session_id: uuid::Uuid,
        messages: &mut Conversation,
        recovery: &mut TurnRecovery,
        prompt: &Message,
        reply: Message,
        record: crate::conversation::ReplyRecord,
        kept: bool,
    ) {
        let Some((rows, view)) = cut_reply_rows(&reply, record, kept) else {
            return;
        };
        let stood_alone = messages.events_len() == recovery.prompt_only_events;
        if let Err(error) = recovery.ensure_prompt_saved(self, session_id, prompt).await {
            tracing::warn!(
                "failed to persist the cut reply: failed to persist its prompt: {error}"
            );
            return;
        }
        let leaves_the_view = view.as_ref().is_some_and(Vec::is_empty);
        match self.save_events_atomic(session_id, rows).await {
            Ok(()) => {
                apply_cut_reply(messages, reply, view);
                if stood_alone && leaves_the_view {
                    recovery.prompt_only_events = messages.events_len();
                }
            }
            Err(error) => tracing::warn!("failed to persist the cut reply: {error}"),
        }
    }

    /// Answer a reply that ended the turn with what arrived while it was written: the reply and
    /// the arrivals behind it saved as one unit, the items stamped with it, so the next request
    /// carries them and the turn goes on.
    async fn append_reply_arrivals(
        &self,
        session_id: Uuid,
        messages: &mut Conversation,
        mut round_events: Vec<crate::store::RecordedEvent>,
        arrivals: Arrivals,
    ) -> Result<()> {
        let arrived = Message {
            role: Role::User,
            content: arrivals.blocks(),
            provider_fields: None,
        };
        round_events.push(crate::conversation::Event::Append(arrived.clone()).into());
        self.save_carrying(session_id, round_events, &arrivals)
            .await?;
        messages.append(arrived.clone());
        tracing::info!(
            "{count} item(s) arrived while the reply was written; the turn continues",
            count = arrivals.items().len() + arrivals.outcomes().len()
        );
        self.announce_arrived(arrived, &arrivals).await;
        Ok(())
    }

    /// Announce the message an interrupt appended whole, as the opening is announced. Items that
    /// joined the cut opening instead are blocks added to a message announced already, which
    /// [`Arrivals::announce`] announces as such.
    async fn announce_arrived(&self, arrived: Message, arrivals: &Arrivals) {
        self.cells
            .frontend
            .emit(FrontendEvent::MessageAppended {
                message: arrived,
                outcomes: arrivals.outcomes().to_vec(),
                // Behind the report, as `Arrivals::blocks` puts them.
                late: late_fires(arrivals.items(), usize::from(arrivals.report.is_some())),
            })
            .await;
    }

    /// Put the inbox items that cut a provider call into the conversation, after whatever had
    /// streamed, so the next request carries them.
    ///
    /// Read again rather than trusting the watcher: what it saw may have been withdrawn since, and
    /// a steer or a background outcome that arrived in the meantime belongs here as much as at a
    /// tool round's boundary.
    /// With nothing to put in, what streamed is recorded and left out of the context, and the
    /// request is repeated as it stood.
    ///
    /// The shape depends on what streamed, which is recorded whole either way. Words that did are
    /// kept in the context as the assistant's message, without the tool calls that never ran, and
    /// the items follow it as the next user message. A reply with no words is recorded and left
    /// out, and the items join the user message that was cut, since Meka never sends
    /// two user turns in a row: it is withdrawn and appended again with them in one write. That
    /// leaves the log ending on an appended turn opening, so a turn cut before the provider
    /// accepted anything still withdraws its prompt if it then fails, and the items with it.
    async fn absorb_interrupt(
        &self,
        session_id: uuid::Uuid,
        messages: &mut Conversation,
        recovery: &mut TurnRecovery,
        prompt: &Message,
        partial: Option<(Message, crate::conversation::ReplyRecord)>,
    ) -> Result<()> {
        use crate::conversation::Event;

        // The cut is spent either way: with nothing to carry, the request is repeated as it stood,
        // and what arrived of the reply is recorded and left out of the context.
        let arrivals = self.take_arrivals(session_id, &recovery.inbox_ids).await;
        if arrivals.is_empty() {
            if let Some((reply, record)) = partial {
                self.record_cut_reply(session_id, messages, recovery, prompt, reply, record, false)
                    .await;
            }
            return Ok(());
        }
        if let Err(error) = recovery.ensure_prompt_saved(self, session_id, prompt).await {
            self.put_back(arrivals.outcomes()).await;
            return Err(error);
        }
        let ids = arrivals.item_ids();
        let blocks = arrivals.blocks();
        let partial = partial.and_then(|(reply, record)| {
            cut_reply_rows(&reply, record, true).map(|(rows, view)| (reply, rows, view))
        });
        // A reply the context keeps none of is recorded ahead of the items, which then go where
        // they would with no reply before them.
        let (leading, partial) = match partial {
            Some((reply, rows, Some(view))) if view.is_empty() => (Some((reply, rows)), None),
            other => (None, other),
        };
        let prompt_stood_alone = messages.events_len() == recovery.prompt_only_events;
        let (leading_rows, leading_reply) = match leading {
            Some((reply, rows)) => (rows, Some(reply)),
            None => (Vec::new(), None),
        };
        let apply_leading = |messages: &mut Conversation| {
            if let Some(reply) = leading_reply {
                apply_cut_reply(messages, reply, Some(Vec::new()));
            }
        };
        // A trailing user message is the prompt the cut landed on, or a nudge whose round it cut;
        // the items join either, as text blocks behind what was there, so a nudge stays one by
        // its block and the person's words stay the person's as blocks of their own.
        let tail_is_user = messages
            .as_slice()
            .last()
            .is_some_and(|last| last.role == Role::User);
        // The message appended whole, announced after the notice of the cut, as the message it
        // carries is read after the reason for it; items joined onto the opening are announced
        // by the events that name blocks added to a message, below.
        let mut appended_whole: Option<Message> = None;
        match (partial, tail_is_user) {
            (Some((reply, mut rows, view)), _) => {
                let arrived = Message {
                    role: Role::User,
                    content: blocks,
                    provider_fields: None,
                };
                rows.push(Event::Append(arrived.clone()).into());
                self.save_carrying(session_id, rows, &arrivals).await?;
                apply_cut_reply(messages, reply, view);
                messages.append(arrived.clone());
                appended_whole = Some(arrived);
            }
            (None, true) => {
                let mut joined = messages
                    .as_slice()
                    .last()
                    .cloned()
                    .unwrap_or_else(|| Message {
                        role: Role::User,
                        content: Vec::new(),
                        provider_fields: None,
                    });
                joined.content.extend(blocks);
                let mut rows = leading_rows;
                rows.push(
                    Event::Repair {
                        replaced_count: 1,
                        messages: Vec::new(),
                    }
                    .into(),
                );
                rows.push(Event::Append(joined.clone()).into());
                self.save_carrying(session_id, rows, &arrivals).await?;
                apply_leading(messages);
                messages.replace_tail(1, Vec::new());
                messages.append(joined);
                // The prompt moved and the items are part of it now, so a withdrawal takes both
                // back and offers the items again with it.
                if prompt_stood_alone {
                    recovery.prompt_only_events = messages.events_len();
                    recovery.inbox_ids.extend(ids);
                }
                // An outcome that joined makes the prompt the only copy of its report, so the
                // prompt is kept whatever its retention said, as one an outcome rides from the
                // start is.
                recovery.retention =
                    crate::background::retention_carrying(arrivals.outcomes(), recovery.retention);
            }
            (None, false) => {
                let arrived = Message {
                    role: Role::User,
                    content: blocks,
                    provider_fields: None,
                };
                let mut rows = leading_rows;
                rows.push(Event::Append(arrived.clone()).into());
                self.save_carrying(session_id, rows, &arrivals).await?;
                apply_leading(messages);
                messages.append(arrived.clone());
                appended_whole = Some(arrived);
            }
        }
        let count = arrivals.items().len();
        if count > 0 {
            tracing::info!("an inbox interrupt cut the provider call; {count} item(s) appended");
            let text = match arrivals.items() {
                [
                    crate::inbox::InboxItem {
                        origin:
                            crate::inbox::InboxOrigin::Sent {
                                source: Some(source),
                            },
                        ..
                    },
                ] => format!("Interrupted the answer to read a message from '{source}'."),
                [_] => "Interrupted the answer to read a message.".to_string(),
                _ => format!("Interrupted the answer to read {count} messages."),
            };
            self.cells
                .frontend
                .emit(FrontendEvent::Notice(crate::frontend::Notice::info(text)))
                .await;
        }
        // A report inside a message appended whole is announced with that message; one joined
        // onto the opening is a block added to a message, and `task.reported` names it.
        match appended_whole {
            Some(arrived) => self.announce_arrived(arrived, &arrivals).await,
            None => arrivals.announce(&self.cells.frontend).await,
        }
        Ok(())
    }

    /// Streaming provider call with bounded retry-with-backoff on transient failures
    /// ([`MekaError::RetryableProvider`]): 429/5xx (including Anthropic's 529 "overloaded") and,
    /// for Claude, a mid-stream `event: error` of a retryable type. Each attempt runs
    /// [`Self::run_streaming_attempt`] fresh (new channel, new spawned task, all accumulator state
    /// reinitialized); retries only fire when that attempt reports `content_started == false`, i.e.
    /// nothing has been forwarded to the frontend yet this attempt; retrying after the user has
    /// already seen partial output would duplicate or corrupt what's on screen. Nothing is
    /// persisted to the session DB until the whole turn's result is resolved (see `run_turn`),
    /// so a discarded attempt never leaves a partial write behind.
    #[allow(
        clippy::too_many_arguments,
        reason = "one argument per request field, as the request has"
    )]
    pub(super) async fn run_streaming(
        &self,
        system_prompt: Arc<str>,
        messages: Arc<[Message]>,
        (mut tools, mut deferred_tools): (Arc<[ToolDefinition]>, Arc<[ToolDefinition]>),
        rebuild: &(dyn Fn() -> crate::tools::ActiveTools + Sync),
        attribution: crate::provider::Attribution,
        cancellation: CancellationToken,
        progress: &mut StreamProgress,
    ) -> Result<crate::provider::Completion> {
        let mut retries = 0u32;
        let mut started = tokio::time::Instant::now();
        loop {
            // Reported back out as well as read here, because `run_turn` needs the same fact for
            // the same reason: whatever it does with a failure, it must not re-send a request whose
            // output the user has already seen. What an attempt announced outlasts it, since a
            // frontend still shows a call the attempt began.
            *progress = StreamProgress {
                announced: std::mem::take(&mut progress.announced),
                ..StreamProgress::default()
            };
            match self
                .run_streaming_attempt(
                    Arc::clone(&system_prompt),
                    Arc::clone(&messages),
                    Arc::clone(&tools),
                    Arc::clone(&deferred_tools),
                    attribution.clone(),
                    cancellation.clone(),
                    progress,
                )
                .await
            {
                Ok(value) => {
                    self.providers.mark_available(&self.profile());
                    return Ok(value);
                }
                Err(error) => match should_retry_provider_error(
                    &error,
                    progress.content_started,
                    retries,
                    started.elapsed(),
                ) {
                    Some(delay) => {
                        retries += 1;
                        let ceiling = crate::provider::retry::MAX_PROVIDER_RETRIES;
                        tracing::warn!(
                            "provider stream failed transiently (attempt {retries}/{ceiling}), \
                             retrying in {delay:?}: {error}"
                        );
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            _ = cancellation.cancelled() => return Err(MekaError::Interrupted),
                        }
                    }
                    None => {
                        // The profile's retries are spent; a fallback starts the sequence over on
                        // a budget of its own.
                        if self.fall_back(&error, progress.content_started).await {
                            retries = 0;
                            started = tokio::time::Instant::now();
                            let active = rebuild();
                            tools = Arc::from(active.definitions);
                            deferred_tools = Arc::from(active.deferred_definitions);
                            continue;
                        }
                        return Err(self.attribute_overflow(error, &messages));
                    }
                },
            }
        }
    }

    /// A single streaming attempt: spawns `provider.stream(...)`, drains its `StreamEvent`s into a
    /// `Message`. `content_started` is set the instant anything user-visible is forwarded to the
    /// frontend; see [`Self::run_streaming`], which reads it back to decide whether a failure is
    /// safe to retry.
    #[allow(
        clippy::too_many_arguments,
        reason = "one argument per request field, as the request has"
    )]
    pub(super) async fn run_streaming_attempt(
        &self,
        system_prompt: Arc<str>,
        messages: Arc<[Message]>,
        tools: Arc<[ToolDefinition]>,
        deferred_tools: Arc<[ToolDefinition]>,
        attribution: crate::provider::Attribution,
        cancellation: CancellationToken,
        progress: &mut StreamProgress,
    ) -> Result<crate::provider::Completion> {
        // Bounded so a provider streaming faster than the renderer consumes can't grow memory
        // without limit. 1024 is far above any realistic in-flight backlog, so backpressure
        // effectively never engages.
        let (event_sender, mut event_receiver) = mpsc::channel::<StreamEvent>(1024);

        let provider = self.provider();
        let cancellation_clone = cancellation.clone();
        // The request travels into the spawned task whole, attribution included: nothing here
        // relies on task-local state surviving a spawn, because nothing does.
        let stream_handle = tokio::spawn(async move {
            provider
                .stream(
                    CompletionRequest::new(&system_prompt, &messages, &tools)
                        .declaring(&deferred_tools)
                        .attributed(attribution),
                    event_sender,
                    cancellation_clone,
                )
                .await
        });

        let mut accumulator = crate::provider::MessageAccumulator::new();
        // Whether the provider has answered at all. A driver emits nothing before `succeeded` has
        // seen a 2xx, except the redaction notice, which the Claude drivers queue before the
        // request is even sent, so any other event is proof the request was judged.
        let mut response_started = false;
        // Whether the driver has said its stream failed. What it hands over after that is what it
        // held when the stream broke (the calls a Chat Completions stream assembles to its end, the
        // blocks a Claude stream left open): kept with the attempt's partial reply and never shown,
        // so it leaves a retry as possible as the failure found it.
        let mut failed = false;

        // The order the reply's parts reach the surfaces, one part at a time.
        let mut order = DrawOrder::default();

        while let Some(event) = event_receiver.recv().await {
            if failed {
                accumulator.push(event);
                continue;
            }
            if !matches!(event, StreamEvent::Notice(_)) {
                response_started = true;
            }
            // What the user sees is decided here, event by event, while the accumulator holds the
            // part as it stood when the event arrived; what the conversation keeps is the
            // accumulator's one answer, shared with every other reader of a stream.
            let drawn = match &event {
                StreamEvent::ThinkingDelta(text) => {
                    // Each part is recorded as its own; a reader sees them a blank line apart, as
                    // the block reads whole.
                    let text = if accumulator.opens_a_later_part() {
                        format!("\n\n{text}")
                    } else {
                        text.clone()
                    };
                    Some(FrontendEvent::ThinkingDelta(text))
                }
                StreamEvent::ThinkingProgress { estimated_tokens } => {
                    Some(FrontendEvent::ThinkingProgress {
                        estimated_tokens: *estimated_tokens,
                    })
                }
                // The deltas above are not asked whether they show anything: whitespace is content
                // mid-block, so the question can only be asked once the block is whole, which is
                // here. Whether the block is *kept* is the accumulator's answer, and asks the raw
                // text: what the provider will accept back is not a question about what is worth
                // showing.
                StreamEvent::ThinkingComplete { .. } => {
                    Some(thought_end(accumulator.pending_thinking()))
                }
                StreamEvent::RedactedThinking { .. } => Some(FrontendEvent::RedactedThinking),
                // A refusal's words are the model's, shown as it streams them.
                StreamEvent::TextDelta(text) | StreamEvent::RefusalDelta(text) => {
                    Some(FrontendEvent::AssistantTextDelta(text.clone()))
                }
                StreamEvent::ToolUseStart { id, name } => Some(FrontendEvent::ToolCallComposing {
                    id: id.clone(),
                    name: name.clone(),
                }),
                StreamEvent::ToolUseEnd {
                    id, name, input, ..
                } => Some(FrontendEvent::ToolCallStarted {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    display_summary: crate::tools::resolve_primary_param(name, input),
                    unparsed: None,
                }),
                // A malformed call arrived. The accumulator keeps a `ToolUse` block with `{}` for
                // its arguments and what the model sent beside it, so the assistant message stays
                // valid for the round trip and dispatch refuses the call rather than run it on
                // arguments the model did not give. Shown the same way.
                StreamEvent::ToolCallRefused {
                    id, name, unparsed, ..
                } => Some(FrontendEvent::ToolCallStarted {
                    id: id.clone(),
                    name: name.clone(),
                    input: serde_json::json!({}),
                    display_summary: None,
                    unparsed: Some(unparsed.clone()),
                }),
                // The end of a part of the answer changes nothing on screen, what Meka reads
                // nothing from is kept, not shown, and a call's arguments are drawn whole, when the
                // call starts.
                StreamEvent::Place(_)
                | StreamEvent::TextEnd { .. }
                | StreamEvent::ThinkingPart { .. }
                | StreamEvent::ContentPart(_)
                | StreamEvent::Unrecognized(_)
                | StreamEvent::ToolArgumentsDelta(_)
                | StreamEvent::MessageEnd { .. }
                | StreamEvent::Model(_)
                | StreamEvent::MessageFields(_)
                | StreamEvent::ResponseFields(_)
                | StreamEvent::Usage(_) => None,
                StreamEvent::Notice(notice) => {
                    // Provider advisories (image redaction) are emitted inline so the user sees
                    // them in order with the assistant text that follows.
                    //
                    // Deliberately does not set `content_started`: that flag exists so a retry
                    // cannot double-emit model output, and a notice is not model output. The
                    // Claude providers queue the image-redaction advisory before the request is
                    // even sent, so marking it would disable retry for the whole turn from the
                    // first event onward; `forward_notice` drops the advisory a retry repeats.
                    self.forward_notice(notice.clone()).await;
                    None
                }
                StreamEvent::Error(error) => {
                    // No return: every producer of this event sends it ahead of its own typed
                    // `Err` return (see `provider::sse`), handing over only what it held in
                    // between, so the channel closes and the
                    // `stream_handle.await` below surfaces the original typed error, which
                    // `run_streaming`'s retry logic needs to see. Logged at debug only, because
                    // that typed error is said once already: as a warning by the retry when it
                    // retries, and by the host when it does not.
                    //
                    // Close out any thinking before logging: a failed turn emits no `TurnFinished`
                    // and `ThinkingComplete` only comes from a `content_block_stop` this stream
                    // never reached, so a frontend drawing a live indicator would hold its line
                    // open, and the log below would print onto that row. Sent unconditionally
                    // because every frontend ignores it when nothing is drawn.
                    self.cells.frontend.emit(FrontendEvent::ThinkingEnded).await;
                    tracing::debug!("stream error: {error}");
                    failed = true;
                    None
                }
            };
            if let Some(drawn) = drawn {
                for drawn in order.arrive(accumulator.place(), drawn) {
                    self.draw(drawn, progress).await;
                }
            }
            accumulator.push(event);
        }

        match stream_handle.await {
            Ok(Ok(())) => {}
            Ok(Err(MekaError::Interrupted)) if !response_started => {
                // Stopped before the provider answered, so nothing has been judged: this is the
                // whole-reply interrupt and not a partial answer. Falling through would book the
                // request as accepted and persist a repair the provider never saw.
                return Err(MekaError::Interrupted);
            }
            Ok(Err(MekaError::Interrupted)) => {
                // Interrupted mid-stream, after a 2xx. Fall through to return partial content; the
                // caller asks its tokens which stop this was.
                progress.cut = true;
            }
            Ok(Err(error)) => {
                progress.partial = accumulator.partial();
                return Err(error);
            }
            Err(join_error) => {
                return Err(MekaError::Provider(format!(
                    "stream task panicked: {join_error}"
                )));
            }
        }

        // Its notices were forwarded as they arrived.
        Ok(accumulator.finish())
    }
}

impl Agent {
    /// Draw `event` of the reply on every surface, and note what drawing it means for a retry
    /// and for the calls the stream announced.
    async fn draw(&self, event: FrontendEvent, progress: &mut StreamProgress) {
        match &event {
            // Marked like a text delta marks the answer, and for the same reason: this is model
            // output a consumer now holds, and a retry would send it again. Asked of the frontend
            // rather than assumed, because reasoning is the *first* thing a turn produces: marking
            // every turn that reasoned would refuse the retry for almost any mid-turn failure,
            // which is exactly when an overloaded provider needs one. A frontend that discards
            // these loses nothing to a retry.
            FrontendEvent::ThinkingDelta(_) => {
                if self.cells.frontend.retains_reasoning() {
                    progress.content_started = true;
                }
            }
            FrontendEvent::ThinkingBlock { .. }
            | FrontendEvent::RedactedThinking
            | FrontendEvent::AssistantTextDelta(_) => progress.content_started = true,
            // Deliberately does not set `content_started`, for the same reason a thinking
            // indicator doesn't: a call whose arguments never finish produced no output, and the
            // flag is what decides whether a mid-stream failure is still safe to retry.
            FrontendEvent::ToolCallComposing { id, .. } => {
                progress.announced.push((id.clone(), false));
            }
            FrontendEvent::ToolCallStarted { id, .. } => {
                progress.content_started = true;
                progress.started(id);
            }
            // A thinking indicator is transient, erased by the frontend, not output the turn
            // produced: counting it would make an interrupted think look like a partial answer.
            _ => {}
        }
        self.cells.frontend.emit(event).await;
    }
}

/// How a thought ends on the surfaces: as a block when it has `words` to show, else as the end of
/// one that showed none.
///
/// Whether there is anything to *show* is the question `render::render_message_history` asks of the
/// same block on replay, so a resumed transcript cannot gain or lose a block against the live turn.
/// Nothing to render still ends the thought, so a frontend showing a live indicator can close it
/// instead of holding the line open for an event that may never come.
fn thought_end(words: String) -> FrontendEvent {
    if words.trim().is_empty() {
        FrontendEvent::ThinkingEnded
    } else {
        FrontendEvent::ThinkingBlock { content: words }
    }
}

/// The order a reply's parts reach the surfaces: each as it arrives, one part at a time.
///
/// Every surface draws one stream of words, one thought or one call at a time (the screen's live
/// row, an editor's chunks, the feed's deltas), and a stream may open a part before an earlier one
/// closes: the Responses spec orders no item's `done` against the next item's `added`, llama.cpp
/// closes every item and every Claude block when the reply ends, and OpenRouter closes a Claude
/// block after the blocks inside it. A part held until the one before it closed would wait as long
/// as that close is late, the whole answer on such an endpoint, so no part waits for another. A
/// thought another part overtakes is ended on the surfaces as it stands, and its own end, when it
/// arrives, ends only what it has drawn since.
#[derive(Default)]
struct DrawOrder {
    /// The thought open on the surfaces: its place, and the words it has drawn since it opened
    /// there.
    thought: Option<(u64, String)>,
    /// The places whose thought the surfaces ended ahead of its own end.
    overtaken: std::collections::BTreeSet<u64>,
}

impl DrawOrder {
    /// What to draw now that the part at `place` arrived with `drawn`.
    fn arrive(&mut self, place: u64, drawn: FrontendEvent) -> Vec<FrontendEvent> {
        let open_here = self
            .thought
            .as_ref()
            .is_some_and(|(open, _)| *open == place);
        if matches!(
            drawn,
            FrontendEvent::ThinkingBlock { .. } | FrontendEvent::ThinkingEnded
        ) {
            let overtaken = self.overtaken.remove(&place);
            // A thought's end ends what that thought has open. One the surfaces ended when it was
            // overtaken has only what it has drawn since to end.
            if open_here {
                let (_, words) = self.thought.take().unwrap_or_default();
                return vec![if overtaken { thought_end(words) } else { drawn }];
            }
            // With nothing of its own open, an end draws nothing: the surfaces have ended an
            // overtaken thought, and the end of one that showed nothing would end the thought
            // another part has open.
            if overtaken
                || (self.thought.is_some() && matches!(drawn, FrontendEvent::ThinkingEnded))
            {
                return Vec::new();
            }
        }
        // Whatever else arrives overtakes the thought open on the surfaces, that thought's own
        // words and progress aside.
        let continues = open_here
            && matches!(
                drawn,
                FrontendEvent::ThinkingDelta(_)
                    | FrontendEvent::ThinkingProgress { .. }
                    | FrontendEvent::RedactedThinking
            );
        let mut now = Vec::new();
        if !continues && let Some((open, words)) = self.thought.take() {
            now.push(thought_end(words));
            self.overtaken.insert(open);
        }
        match &drawn {
            FrontendEvent::ThinkingDelta(text) => self
                .thought
                .get_or_insert_with(|| (place, String::new()))
                .1
                .push_str(text),
            FrontendEvent::ThinkingProgress { .. } => {
                self.thought.get_or_insert_with(|| (place, String::new()));
            }
            // A withheld block is said by its end alone, so that end is drawn whether or not the
            // block was overtaken while it counted.
            FrontendEvent::RedactedThinking => {
                self.thought = None;
                self.overtaken.remove(&place);
            }
            _ => {}
        }
        now.push(drawn);
        now
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::tests::{
            REJECTION, agent_for_test, agent_that_compacts_for_test, agent_with_registry_for_test,
            alternating_turns, build_test_agent, image_source, send_file_registry,
        },
        conversation::ToolResultContent,
        inbox::InboxState,
        provider::mock::text_round,
        store::inbox::{InboxClass, NewInboxItem},
    };

    /// A tool that enqueues an inbox item for its own session while it runs: the one way to land
    /// an item between a round's request and its results without a timer.
    struct EnqueueWhileRunning {
        store: Store,
        class: InboxClass,
        body: &'static str,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for EnqueueWhileRunning {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "enqueue_while_running".to_string(),
                description: "test".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            let session_id = context.session_id.expect("a tool runs inside a session");
            self.store
                .inbox_store()
                .enqueue(NewInboxItem::from_parts(
                    session_id,
                    self.class,
                    Some("test".to_string()),
                    self.body,
                )?)
                .await?;
            Ok(crate::tools::ToolOutput::text("ran".to_string(), false))
        }
    }

    /// A schedule's fire, due at `due_at` and fired half an hour later, standing for three
    /// occurrences and with what its gate printed.
    fn late_fire(due_at: chrono::DateTime<chrono::Utc>) -> crate::inbox::Fire {
        crate::inbox::Fire {
            schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
            gate_output: Some("state: failed".to_string()),
            occurrences: 3,
            due_at,
            fired_at: due_at + chrono::Duration::minutes(30),
        }
    }

    /// A pending item of `origin` with `body`, as a read of the inbox hands one over.
    fn pending_item(origin: crate::inbox::InboxOrigin, body: &str) -> crate::inbox::InboxItem {
        crate::inbox::InboxItem {
            id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            class: InboxClass::Steer,
            origin,
            body: body.to_string(),
            created_at: chrono::Utc::now(),
            attempts: 0,
            not_before: None,
            last_error: None,
            appended_at: None,
            delivered_at: None,
            withdrawn_at: None,
            failure: None,
        }
    }

    /// A tool that queues a schedule's fire for its own session while it runs, as a sweep would,
    /// and keeps the item's id.
    struct FireWhileRunning {
        store: Store,
        planted: std::sync::Mutex<Option<Uuid>>,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for FireWhileRunning {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "fire_while_running".to_string(),
                description: "test".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            let session_id = context.session_id.expect("a tool runs inside a session");
            let id = self
                .store
                .schedule_store()
                .queue_fire_for_test(
                    session_id,
                    "Check the deploy and report.",
                    late_fire(chrono::Utc::now()),
                )
                .await?
                .item_id;
            *self.planted.lock().expect("the slot") = Some(id);
            Ok(crate::tools::ToolOutput::text("ran".to_string(), false))
        }
    }

    /// One tool round calling `enqueue_while_running`, then a text reply.
    fn a_tool_round_then_done() -> Vec<Vec<MockEvent>> {
        vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-0".to_string(),
                    name: "enqueue_while_running".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: crate::provider::mock::MockStopReason::ToolUse,
                },
            ],
            text_round("done"),
        ]
    }

    async fn agent_that_enqueues_while_running(
        rounds: Vec<Vec<MockEvent>>,
        class: InboxClass,
        body: &'static str,
    ) -> (Agent, Arc<MockProvider>, Store) {
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let store = Store::for_test().await;
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(EnqueueWhileRunning {
                store: store.clone(),
                class,
                body,
            }))
            .expect("register the test tool");
        let agent = build_test_agent(Arc::clone(&provider) as Arc<dyn Provider>, registry, &store);
        (agent, provider, store)
    }

    /// The text the model reads in `message` beyond its context and its results, block by block:
    /// the words as typed, an inbox item and a report as rendered.
    fn text_blocks(message: &Message) -> Vec<&str> {
        message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. }
                | ContentBlock::Inbox { text, .. }
                | ContentBlock::Scheduled { text, .. }
                | ContentBlock::BackgroundReport { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_steer_lands_after_the_rounds_tool_results_and_is_delivered_on_the_next_accepted_request()
     {
        let (agent, provider, store) = agent_that_enqueues_while_running(
            a_tool_round_then_done(),
            InboxClass::Steer,
            "also, what is 17*3?",
        )
        .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        let requests = provider.streams();
        assert_eq!(requests.len(), 2, "the tool round and the request after it");
        let boundary = requests[1]
            .messages
            .last()
            .expect("the second request ends on the round's results");
        assert!(
            matches!(
                boundary.content.first(),
                Some(ContentBlock::ToolResult { .. })
            ),
            "the results lead the message: {boundary:?}"
        );
        let injected = text_blocks(boundary);
        assert_eq!(injected.len(), 1, "one item, one block: {boundary:?}");
        assert!(
            injected[0].starts_with("[Message from test, arrived ")
                && injected[0].contains("while you were working]\nalso, what is 17*3?"),
            "the header says who and when: {}",
            injected[0]
        );

        let session_id = agent.session_id().expect("the turn created a session");
        let items = store
            .inbox_store()
            .list_open(session_id)
            .await
            .expect("list");
        assert!(items.is_empty(), "delivered items are no longer open");
        // The round is on disk with the text in it, so a resume replays what the model saw.
        let stored = store.load_events(session_id).await.expect("load events");
        let persisted = stored
            .iter()
            .filter_map(|event| match event {
                crate::conversation::Event::Append(message) => Some(message),
                _ => None,
            })
            .find(|message| {
                matches!(
                    message.content.first(),
                    Some(ContentBlock::ToolResult { .. })
                )
            })
            .expect("the tool round was persisted");
        assert_eq!(text_blocks(persisted).len(), 1);
    }

    /// A fire queued while a tool runs is read behind the round's results as its schedule's
    /// block, marked as in the conversation by the round's own save, announced where it landed
    /// with its lateness, and reported read once the provider accepts the request carrying it.
    #[tokio::test]
    async fn a_fire_lands_after_the_rounds_tool_results_and_is_delivered_on_the_next_accepted_request()
     {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            tool_round(vec![call(
                "call-0",
                "fire_while_running",
                serde_json::json!({}),
            )]),
            text_round("done"),
        ]));
        let store = Store::for_test().await;
        let tool = Arc::new(FireWhileRunning {
            store: store.clone(),
            planted: std::sync::Mutex::new(None),
        });
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::clone(&tool) as Arc<dyn crate::tools::Tool>)
            .expect("register the test tool");
        let mut agent =
            build_test_agent(Arc::clone(&provider) as Arc<dyn Provider>, registry, &store);
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = frontend.clone();
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        let fire_id = tool
            .planted
            .lock()
            .expect("the slot")
            .expect("the tool ran");

        let requests = provider.streams();
        assert_eq!(requests.len(), 2, "the tool round and the request after it");
        let boundary = requests[1].messages.last().expect("the round's results");
        assert!(
            matches!(
                boundary.content.first(),
                Some(ContentBlock::ToolResult { .. })
            ),
            "the results lead the message: {boundary:?}"
        );
        let fired = |message: &Message| -> Vec<(String, String, String)> {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Scheduled {
                        schedule_id,
                        prompt,
                        text,
                    } => Some((schedule_id.clone(), prompt.clone(), text.clone())),
                    _ => None,
                })
                .collect()
        };
        let read = fired(boundary);
        assert!(
            matches!(
                read.as_slice(),
                [(schedule_id, prompt, text)]
                    if schedule_id == "1a2b3c4d-0000-4000-8000-000000000000"
                        && prompt == "Check the deploy and report."
                        && text.starts_with("[Schedule 1a2b3c4d fired ")
                        && text.contains(
                            " while you were working]\n[Late by 30m; this fire replaces 3 \
                             missed occurrence(s)]\n\nCheck the deploy and report."
                        )
            ),
            "{boundary:?}"
        );

        let session_id = agent.session_id().expect("the turn created a session");
        let stored = store.load_events(session_id).await.expect("load events");
        let persisted = stored
            .iter()
            .filter_map(|event| match event {
                crate::conversation::Event::Append(message) => Some(message),
                _ => None,
            })
            .find(|message| {
                matches!(
                    message.content.first(),
                    Some(ContentBlock::ToolResult { .. })
                )
            })
            .expect("the tool round was persisted");
        assert_eq!(fired(persisted), read, "the round on disk holds the fire");
        assert_eq!(
            store
                .inbox_store()
                .get(fire_id)
                .await
                .expect("get")
                .expect("row")
                .state(),
            InboxState::Delivered
        );

        let events = frontend.events();
        let appended = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    FrontendEvent::InboxAppended { blocks, late }
                        if matches!(blocks.as_slice(), [ContentBlock::Scheduled { .. }])
                            && late.as_slice() == [crate::frontend::LateFire {
                                block: 0,
                                lateness: crate::frontend::FireLateness {
                                    late_by: chrono::Duration::minutes(30),
                                    coalesced: 2,
                                },
                            }]
                )
            })
            .unwrap_or_else(|| panic!("the fire is announced where it landed: {events:?}"));
        let delivered = events
            .iter()
            .position(|event| {
                matches!(event, FrontendEvent::InboxDelivered { item_ids } if item_ids == &[fire_id])
            })
            .unwrap_or_else(|| panic!("the fire is reported read: {events:?}"));
        assert!(appended < delivered, "{events:?}");
    }

    /// A fire waiting when a driver opens a turn on it rides the opening as its schedule's block,
    /// announced with its lateness, and the turn is the schedule's: its row says so, and so does
    /// the origin its requests report.
    #[tokio::test]
    async fn a_turn_opened_on_a_fire_reads_it_in_its_opening_as_the_schedule_s() {
        let (agent, provider, store, session_id, frontend) =
            agent_with_session(vec![text_round("on it")]).await;
        let inbox = store.inbox_store();
        let fire_id = store
            .schedule_store()
            .queue_fire_for_test(
                session_id,
                "Check the deploy and report.",
                late_fire(chrono::Utc::now()),
            )
            .await
            .expect("queue")
            .item_id;
        let waiting = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(waiting).expect("items"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        let request = provider.streams().into_iter().next().expect("one request");
        let opening = request.messages.last().expect("the opening");
        assert!(
            matches!(
                opening.content.as_slice(),
                [
                    ContentBlock::TurnContext { .. },
                    ContentBlock::Scheduled { schedule_id, text, .. },
                ] if schedule_id == "1a2b3c4d-0000-4000-8000-000000000000"
                    && text.starts_with("[Schedule 1a2b3c4d fired ")
                    && !text.contains("while you were working")
                    && text.contains("]\n[Late by 30m; this fire replaces 3 missed occurrence(s)]")
            ),
            "{opening:?}"
        );
        assert_eq!(request.turn_origin, Some(crate::turn::TurnSource::Schedule));
        let turns = store
            .turn_store()
            .load_turns(session_id)
            .await
            .expect("turns");
        assert_eq!(turns.iter().map(|turn| turn.source).collect::<Vec<_>>(), [
            crate::turn::TurnSource::Schedule
        ]);
        assert_eq!(
            inbox.get(fire_id).await.expect("get").expect("row").state(),
            InboxState::Delivered
        );
        let events = frontend.events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                FrontendEvent::MessageAppended { late, .. }
                    if late.iter().map(|fire| fire.block).collect::<Vec<_>>() == [1]
            )),
            "{events:?}"
        );
    }

    /// A turn opened on fires alone is the schedule's; one opened on a fire and a message
    /// somebody sent is a peer's, as one opened on messages alone is.
    #[tokio::test]
    async fn a_turn_opened_on_a_fire_and_a_message_is_a_peer_s() {
        let store = Store::for_test().await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        let inbox = store.inbox_store();
        store
            .schedule_store()
            .queue_fire_for_test(
                session_id,
                "Check the deploy and report.",
                late_fire(chrono::Utc::now()),
            )
            .await
            .expect("queue");
        inbox
            .enqueue(
                NewInboxItem::from_parts(
                    session_id,
                    InboxClass::Steer,
                    Some("test".to_string()),
                    "and this",
                )
                .expect("item"),
            )
            .await
            .expect("enqueue");
        let waiting = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        let fires: Vec<_> = waiting
            .iter()
            .filter(|item| matches!(item.origin, crate::inbox::InboxOrigin::Fire(_)))
            .cloned()
            .collect();
        assert_eq!(fires.len(), 1);
        assert_eq!(
            crate::agent::TurnInput::inbox(fires).expect("items").origin,
            crate::turn::TurnSource::Schedule
        );
        assert_eq!(
            crate::agent::TurnInput::inbox(waiting)
                .expect("items")
                .origin,
            crate::turn::TurnSource::Inbox
        );
    }

    /// A driver's turn opens on the items the driver took and no other: its origin, and the ids
    /// its host announced it with, were decided from that read. A fire that arrives between the
    /// read and the opening is read at the turn's next pause, as one that came while the turn
    /// worked, and a followup waits for the turn's end.
    #[tokio::test]
    async fn a_driver_s_turn_opens_on_the_items_it_was_handed_and_no_later_arrival() {
        let (agent, provider, store, session_id, _frontend) =
            agent_with_session(vec![text_round("the first"), text_round("and the second")]).await;
        let inbox = store.inbox_store();
        let first = store
            .schedule_store()
            .queue_fire_for_test(session_id, "First.", late_fire(chrono::Utc::now()))
            .await
            .expect("queue")
            .item_id;
        let handed_in = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        let second = store
            .schedule_store()
            .queue_fire_for_test(session_id, "Second.", crate::inbox::Fire {
                schedule_id: "2b3c4d5e-0000-4000-8000-000000000000".to_string(),
                ..late_fire(chrono::Utc::now())
            })
            .await
            .expect("queue")
            .item_id;
        let followup = inbox
            .enqueue(
                NewInboxItem::from_parts(
                    session_id,
                    InboxClass::Followup,
                    Some("test".to_string()),
                    "and this",
                )
                .expect("item"),
            )
            .await
            .expect("enqueue")
            .id;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(handed_in).expect("items"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        let requests = provider.streams();
        assert_eq!(requests.len(), 2, "the turn goes on to answer the arrival");
        let opening = requests[0].messages.last().expect("the opening");
        assert!(
            matches!(
                opening.content.as_slice(),
                [
                    ContentBlock::TurnContext { .. },
                    ContentBlock::Scheduled { schedule_id, .. },
                ] if schedule_id == "1a2b3c4d-0000-4000-8000-000000000000"
            ),
            "the opening holds the fire the driver took and nothing else: {opening:?}"
        );
        let behind = requests[1]
            .messages
            .last()
            .expect("the message behind the reply");
        assert!(
            behind.content.iter().any(|block| matches!(
                block,
                ContentBlock::Scheduled { schedule_id, text, .. }
                    if schedule_id == "2b3c4d5e-0000-4000-8000-000000000000"
                        && text.contains("while you were working")
            )),
            "{behind:?}"
        );
        let turns = store
            .turn_store()
            .load_turns(session_id)
            .await
            .expect("turns");
        assert_eq!(turns.iter().map(|turn| turn.source).collect::<Vec<_>>(), [
            crate::turn::TurnSource::Schedule
        ]);
        let state = |id| {
            let inbox = inbox.clone();
            async move { inbox.get(id).await.expect("get").expect("row").state() }
        };
        assert_eq!(
            (
                state(first).await,
                state(second).await,
                state(followup).await
            ),
            (
                InboxState::Delivered,
                InboxState::Delivered,
                InboxState::Pending
            )
        );
    }

    /// A fire handed to a turn, and joined by an occurrence before the turn opens, is still what
    /// the turn opens on: its schedule's waiting fire as it is by then, under the id it has by
    /// then, which the driver that handed it in is told.
    #[tokio::test]
    async fn a_fire_joined_before_its_turn_opens_is_opened_on_as_it_is_by_then() {
        let (agent, provider, store, session_id, _frontend) =
            agent_with_session(vec![text_round("on it")]).await;
        let inbox = store.inbox_store();
        let first = store
            .schedule_store()
            .queue_fire_for_test(session_id, "Check.", late_fire(chrono::Utc::now()))
            .await
            .expect("queue")
            .item_id;
        let handed_in = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        let joined = store
            .schedule_store()
            .queue_fire_for_test(session_id, "Check.", late_fire(chrono::Utc::now()))
            .await
            .expect("queue");
        assert_eq!(
            joined.replaces,
            Some(first),
            "the occurrence joined the fire"
        );
        let opened_on = crate::agent::OpenedOn::default();
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(handed_in)
                    .expect("items")
                    .telling(opened_on.clone()),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        assert_eq!(opened_on.ids(), [joined.item_id]);
        let request = provider.streams().into_iter().next().expect("one request");
        let opening = request.messages.last().expect("the opening");
        assert!(
            matches!(
                opening.content.as_slice(),
                [
                    ContentBlock::TurnContext { .. },
                    ContentBlock::Scheduled { text, .. },
                ] if text.contains("this fire replaces 6 missed occurrence(s)")
            ),
            "{opening:?}"
        );
        assert_eq!(
            inbox
                .get(joined.item_id)
                .await
                .expect("get")
                .expect("row")
                .state(),
            InboxState::Delivered
        );
    }

    /// A fire queued after the one a turn was handed was withdrawn is another fire: the turn was
    /// announced with the first one's id, and nothing ties the second to it. The turn opens on
    /// nothing, and the second fire waits for a turn opened on it.
    #[tokio::test]
    async fn a_fire_queued_after_the_one_handed_in_was_withdrawn_is_another_fire() {
        let (agent, provider, store, session_id, _frontend) =
            agent_with_session(vec![text_round("never asked")]).await;
        let inbox = store.inbox_store();
        let first = store
            .schedule_store()
            .queue_fire_for_test(session_id, "Check.", late_fire(chrono::Utc::now()))
            .await
            .expect("queue")
            .item_id;
        let handed_in = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        inbox.withdraw(first, None, None).await.expect("withdraw");
        let fresh = store
            .schedule_store()
            .queue_fire_for_test(session_id, "Check.", late_fire(chrono::Utc::now()))
            .await
            .expect("queue");
        assert_eq!(
            fresh.replaces, None,
            "precondition: a fire of its own, not a join"
        );
        let opened_on = crate::agent::OpenedOn::default();
        let mut messages = Conversation::new();
        let error = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(handed_in)
                    .expect("items")
                    .telling(opened_on.clone()),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("what the turn was opened on is gone");
        assert!(matches!(error, MekaError::EmptyPrompt), "{error:?}");
        assert!(opened_on.ids().is_empty());
        assert!(provider.streams().is_empty(), "nothing was asked");
        assert_eq!(
            inbox
                .get(fresh.item_id)
                .await
                .expect("get")
                .expect("row")
                .state(),
            InboxState::Pending,
            "the later fire waits for a turn of its own"
        );
    }

    /// A turn that compacted on its way in and then found everything it was opened on taken back
    /// failed at nothing. Its row says what its driver says of it, a turn somebody stopped.
    #[tokio::test]
    async fn an_opening_emptied_behind_a_compaction_is_recorded_as_a_stopped_turn() {
        let (mut agent, provider, store, session_id, _frontend) = agent_with_session(vec![
            text_round("the first answer"),
            text_round("a summary"),
        ])
        .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("the first question".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the first turn runs");
        // Any turn that has ended is past this window, so the next one compacts before it opens.
        agent.options.turn_retention = Some(std::time::Duration::from_nanos(1));
        let inbox = store.inbox_store();
        let item = inbox
            .enqueue(
                NewInboxItem::from_parts(session_id, InboxClass::Steer, None, "taken back")
                    .expect("item"),
            )
            .await
            .expect("enqueue")
            .id;
        let handed_in = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        inbox.withdraw(item, None, None).await.expect("withdraw");

        let error = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(handed_in).expect("items"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("there is nothing to open on");
        assert!(matches!(error, MekaError::EmptyPrompt), "{error:?}");
        assert_eq!(
            provider.completions().len(),
            1,
            "precondition: the compaction ran on the way in"
        );
        let turns = store
            .turn_store()
            .load_turns(session_id)
            .await
            .expect("turns");
        let last = turns.last().expect("the emptied turn's row");
        assert_eq!(
            (last.status, last.reason, last.error.is_some()),
            (
                Some(crate::turn::TurnStatus::Canceled),
                Some(CancelReason::Client),
                false
            ),
            "{last:?}"
        );
    }

    #[tokio::test]
    async fn a_followup_is_never_injected_mid_turn() {
        let (agent, provider, store) = agent_that_enqueues_while_running(
            a_tool_round_then_done(),
            InboxClass::Followup,
            "when you are done, also do this",
        )
        .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        let requests = provider.streams();
        let boundary = requests[1].messages.last().expect("the round's results");
        assert!(
            text_blocks(boundary).is_empty(),
            "a followup waits for the turn to end: {boundary:?}"
        );
        let session_id = agent.session_id().expect("a session");
        let items = store
            .inbox_store()
            .list_open(session_id)
            .await
            .expect("list");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].state(), InboxState::Pending);
    }

    #[tokio::test]
    async fn items_ride_a_typed_prompt_after_its_words_and_open_the_turn_alone_when_there_are_none()
    {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("first"),
            text_round("second"),
        ]));
        let (agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let inbox = store.inbox_store();
        let steer = NewInboxItem::from_parts(
            session_id,
            InboxClass::Steer,
            Some("test".to_string()),
            "a steer",
        )
        .expect("item");
        let followup = NewInboxItem::from_parts(
            session_id,
            InboxClass::Followup,
            Some("test".to_string()),
            "a followup",
        )
        .expect("item");
        inbox.enqueue(steer).await.expect("enqueue");
        inbox.enqueue(followup).await.expect("enqueue");

        // Nothing handed in: the turn reads the inbox for itself at its opening.
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("typed words".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        let opening = provider.streams()[0]
            .messages
            .last()
            .expect("the opening message")
            .clone();
        let blocks = text_blocks(&opening);
        assert_eq!(
            blocks.len(),
            3,
            "words, then one block per item: {opening:?}"
        );
        assert_eq!(blocks[0], "typed words");
        assert!(blocks[1].ends_with("]\na steer") && !blocks[1].contains("while you were working"));
        assert!(blocks[2].ends_with("]\na followup"));
        assert!(
            inbox.list_open(session_id).await.expect("list").is_empty(),
            "the accepted request delivered both"
        );

        // With nothing typed, the items are the whole opening message.
        inbox
            .enqueue(
                NewInboxItem::from_parts(
                    session_id,
                    InboxClass::Steer,
                    Some("test".to_string()),
                    "alone",
                )
                .expect("item"),
            )
            .await
            .expect("enqueue");
        let waiting = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(waiting).expect("items"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        let opening = provider.streams()[1]
            .messages
            .last()
            .expect("the opening message")
            .clone();
        let blocks = text_blocks(&opening);
        assert_eq!(blocks.len(), 1, "no words, one item: {opening:?}");
        assert!(blocks[0].ends_with("]\nalone"));
        assert!(matches!(
            crate::agent::TurnInput::inbox(Vec::new()),
            Err(MekaError::EmptyPrompt)
        ));
    }

    /// The driver opens a turn on items with `Withdraw` retention. When the provider rejects
    /// everything, the prompt leaves the conversation and the items are offered again, counted.
    #[tokio::test]
    async fn an_inbox_turn_that_fails_before_anything_is_appended_resets_its_items() {
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![MockEvent::Fail {
            message: "provider down".to_string(),
        }]]));
        let (agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let inbox = store.inbox_store();
        inbox
            .enqueue(
                NewInboxItem::from_parts(
                    session_id,
                    InboxClass::Steer,
                    Some("test".to_string()),
                    "hello?",
                )
                .expect("item"),
            )
            .await
            .expect("enqueue");
        let waiting = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        let id = waiting[0].id;

        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(waiting)
                    .expect("items")
                    .retaining(PromptRetention::Withdraw),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        assert!(outcome.is_err(), "the provider rejected: {outcome:?}");
        assert_eq!(messages.len(), 0, "the prompt was withdrawn");
        let item = inbox.get(id).await.expect("get").expect("row");
        assert_eq!(item.state(), InboxState::Pending);
        // Offered again, not counted: the driver that opened the turn counts the attempt when it
        // defers the items, so a retry is measured where the retrying happens.
        assert_eq!(item.attempts, 0);
        let events = store.load_events(session_id).await.expect("events");
        assert!(
            matches!(
                events.last(),
                Some(crate::conversation::Event::Repair {
                    replaced_count: 1,
                    messages,
                }) if messages.is_empty()
            ),
            "the withdrawal is on disk too, so a resume does not find the prompt: {events:?}"
        );
    }

    /// Enqueue an item for `session_id` after `delay`, from a task of its own, while a turn runs.
    fn enqueue_later(
        store: &Store,
        session_id: uuid::Uuid,
        class: InboxClass,
        body: &'static str,
        delay: std::time::Duration,
    ) -> tokio::task::JoinHandle<uuid::Uuid> {
        let inbox = store.inbox_store();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            inbox
                .enqueue(
                    NewInboxItem::from_parts(session_id, class, Some("test".to_string()), body)
                        .expect("item"),
                )
                .await
                .expect("enqueue")
                .id
        })
    }

    /// An agent on `rounds` with a session of its own, so an item can be enqueued for it before
    /// the turn opens.
    async fn agent_with_session(
        rounds: Vec<Vec<MockEvent>>,
    ) -> (
        Agent,
        Arc<MockProvider>,
        Store,
        uuid::Uuid,
        Arc<crate::frontend::testing::RecordingFrontend>,
    ) {
        agent_with_session_over(MockProvider::from_rounds(rounds)).await
    }

    /// [`agent_with_session`] on `provider`.
    async fn agent_with_session_over(
        provider: MockProvider,
    ) -> (
        Agent,
        Arc<MockProvider>,
        Store,
        uuid::Uuid,
        Arc<crate::frontend::testing::RecordingFrontend>,
    ) {
        let provider = Arc::new(provider);
        let (mut agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = frontend.clone();
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        (agent, provider, store, session_id, frontend)
    }

    /// The opening is announced once, as the message the conversation holds, after the turn
    /// began and before the provider is asked: what a feed reader that did not open the turn is
    /// shown above the reply.
    #[tokio::test]
    async fn a_turn_announces_the_message_it_opens_with() {
        let (agent, _provider, _store, _session, frontend) =
            agent_with_session(vec![text_round("reply")]).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".into(), Vec::new()).expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn");
        let events = frontend.events();
        let position = |wanted: fn(&FrontendEvent) -> bool| {
            events
                .iter()
                .position(wanted)
                .unwrap_or_else(|| panic!("missing from {events:?}"))
        };
        let started = position(|event| matches!(event, FrontendEvent::TurnStarted { .. }));
        let announced = position(|event| matches!(event, FrontendEvent::MessageAppended { .. }));
        let replied = position(|event| matches!(event, FrontendEvent::AssistantTextDelta(_)));
        assert!(
            started < announced && announced < replied,
            "began at {started}, announced at {announced}, replied at {replied}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, FrontendEvent::MessageAppended { .. }))
                .count(),
            1
        );
        let FrontendEvent::MessageAppended {
            message,
            outcomes,
            late,
        } = &events[announced]
        else {
            unreachable!()
        };
        let opening = messages.as_slice().first().expect("the opening");
        assert_eq!(
            serde_json::to_value(message).expect("json"),
            serde_json::to_value(opening).expect("json"),
            "the announcement is the message the conversation holds"
        );
        assert_eq!(message.text_content(), "hello");
        assert!(outcomes.is_empty() && late.is_empty());
        // The level the opening told the model is announced ahead of it, and is the row's.
        let opened = position(|event| matches!(event, FrontendEvent::TurnOpened { .. }));
        assert!(started < opened && opened < announced, "opened at {opened}");
        let FrontendEvent::TurnOpened { permission } = &events[opened] else {
            unreachable!()
        };
        assert_eq!(*permission, agent.cells().permission.get());
    }

    /// A turn whose frontend reports its client gone stops at the next round boundary, and the
    /// row says it was abandoned rather than stopped by someone.
    #[tokio::test]
    async fn a_turn_stopped_for_absence_records_abandoned() {
        let (agent, _provider, store, session, frontend) =
            agent_with_session(vec![text_round("first"), text_round("second")]).await;
        frontend.report_disconnected();
        let mut messages = Conversation::new();
        let cancellation = crate::agent::TurnCancellation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".into(), Vec::new()).expect("a prompt"),
                cancellation.clone(),
            )
            .await;
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "{outcome:?}"
        );
        assert_eq!(cancellation.reason(), Some(CancelReason::Abandoned));
        let turns = store.turn_store().load_turns(session).await.expect("turns");
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].status, Some(crate::turn::TurnStatus::Canceled));
        assert_eq!(turns[0].reason, Some(CancelReason::Abandoned));
    }

    /// A turn's row begins on the store's clock, the one the store ends it by. A store on a clock
    /// that follows tokio's paused one from a date years off makes a read of the system's clock
    /// show at once.
    #[tokio::test(start_paused = true)]
    async fn a_turn_s_row_begins_on_the_store_s_clock() {
        let start = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
            .expect("a fixed instant")
            .with_timezone(&chrono::Utc);
        let store =
            Store::with_clock_for_test(crate::clock::Clock::following_tokio_for_test(start)).await;
        let agent = build_test_agent(
            Arc::new(crate::provider::mock::MockProvider::from_rounds(vec![
                text_round("reply"),
            ])),
            crate::tools::ToolRegistry::new(),
            &store,
        );
        let session = store
            .create_session(None, "test-profile")
            .await
            .expect("create session");
        agent.cells().session_id.set(session);
        agent
            .run_turn(
                &mut Conversation::new(),
                crate::agent::TurnInput::from_parts("hello".into(), Vec::new()).expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn answers");
        let turns = store.turn_store().load_turns(session).await.expect("turns");
        assert_eq!(turns.len(), 1, "{turns:?}");
        assert_eq!(turns[0].started_at, start.to_rfc3339());
    }

    /// A stop that comes down from the token a turn was derived from means what that token
    /// stands for, and a stop of the turn's own keeps its own reason.
    #[test]
    fn a_derived_cancellation_means_its_parent_s_reason() {
        let parent = CancellationToken::new();
        let child = crate::agent::TurnCancellation::child_of(&parent, CancelReason::Parent);
        assert_eq!(child.reason(), None, "nothing has stopped it");
        parent.cancel();
        assert_eq!(child.reason(), Some(CancelReason::Parent));

        let parent = CancellationToken::new();
        let own = crate::agent::TurnCancellation::child_of(&parent, CancelReason::Parent);
        own.cancel(CancelReason::Abandoned);
        assert_eq!(own.reason(), Some(CancelReason::Abandoned));
        assert!(!parent.is_cancelled(), "a derived stop does not reach up");
    }

    /// What the door says about the prompt is what the request reports: a turn opened on a fire
    /// is a schedule's, words nobody typed, and a typed prompt is a person's.
    #[tokio::test]
    async fn a_turns_requests_report_the_origin_its_door_stated() {
        let (agent, provider, store, session, _frontend) =
            agent_with_session(vec![text_round("ok"), text_round("ok")]).await;
        store
            .schedule_store()
            .queue_fire_for_test(session, "news", late_fire(chrono::Utc::now()))
            .await
            .expect("queue");
        let fires = store
            .inbox_store()
            .take_pending(session, &[], chrono::Utc::now())
            .await
            .expect("pending");
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(fires).expect("a fire"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("and now?".into(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        let origins: Vec<_> = provider
            .streams()
            .iter()
            .map(|request| request.turn_origin)
            .collect();
        assert_eq!(origins, vec![
            Some(crate::turn::TurnSource::Schedule),
            Some(crate::turn::TurnSource::Client),
        ]);
        // The position goes with it: the schedule's turn is the first and no person opened it, the
        // typed one is the second and the first a person opened.
        let positions: Vec<_> = provider
            .streams()
            .iter()
            .map(|request| request.turn_position)
            .collect();
        assert_eq!(positions, vec![
            Some(crate::stats::TurnPosition {
                prompt_index: 0,
                turn_index: 1
            }),
            Some(crate::stats::TurnPosition {
                prompt_index: 1,
                turn_index: 2
            }),
        ]);
    }

    /// A turn that never closes still took its number: the turn after a canceled one is the
    /// second, and the row learns both numbers when that one closes.
    #[tokio::test]
    async fn a_turn_canceled_before_its_first_request_still_took_its_number() {
        let (agent, provider, store, session, _frontend) =
            agent_with_session(vec![text_round("ok")]).await;
        let mut messages = Conversation::new();
        let canceled = crate::agent::TurnCancellation::new();
        canceled.cancel(CancelReason::Client);
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".into(), Vec::new()).expect("a prompt"),
                canceled,
            )
            .await
            .expect_err("a canceled turn does not run");
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("again".into(), Vec::new()).expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the next turn runs");
        let second = Some(crate::stats::TurnPosition {
            prompt_index: 2,
            turn_index: 2,
        });
        let positions: Vec<_> = provider
            .streams()
            .iter()
            .map(|request| request.turn_position)
            .collect();
        assert_eq!(positions, vec![second], "the canceled turn was the first");
        let row = store.load_session_stats(session).await.expect("stats");
        assert_eq!(row.turns, 1, "one turn closed");
        assert_eq!(row.turn_position, second);
    }

    /// Every request of a turn carries the turn's position, the tool round's included, and the
    /// row keeps it once the turn closes.
    #[tokio::test]
    async fn a_turns_position_is_on_every_request_and_on_the_row() {
        // A call to a tool that does not exist: the agent answers it with an error result and
        // comes straight back, which is the second request of the same turn.
        let (agent, provider, store, session, _frontend) = agent_with_session(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-0".to_string(),
                    name: "no_such_tool".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: crate::provider::mock::MockStopReason::ToolUse,
                },
            ],
            text_round("ok"),
        ])
        .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("read it".into(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        let positions: Vec<_> = provider
            .streams()
            .iter()
            .map(|request| request.turn_position)
            .collect();
        let first = Some(crate::stats::TurnPosition {
            prompt_index: 1,
            turn_index: 1,
        });
        assert_eq!(positions, vec![first, first]);
        let row = store.load_session_stats(session).await.expect("stats");
        assert_eq!(row.turn_position, first);
    }

    /// The session's tools as its next requests name them, with a registry that holds
    /// `memory_read` and the agent its session's row.
    async fn agent_with_a_tool(
        rounds: Vec<Vec<MockEvent>>,
    ) -> (Agent, Arc<MockProvider>, Store, uuid::Uuid) {
        agent_with_a_tool_on(MockProvider::from_rounds(rounds)).await
    }

    /// [`agent_with_a_tool`] on `provider` as given, for one that rejects a name.
    async fn agent_with_a_tool_on(
        provider: MockProvider,
    ) -> (Agent, Arc<MockProvider>, Store, uuid::Uuid) {
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(MemoryReadFixture))
            .expect("register memory_read");
        let provider = Arc::new(provider);
        // The wire the registry asks whether a name is carried, as a session's own publishes it.
        registry.publish_profile(&crate::provider::PublishedProfile::detached(
            &crate::provider::ResolvedProfile {
                provider: Arc::clone(&provider) as Arc<dyn Provider>,
                profile: "test".to_string(),
                context_window: 200_000,
                vision: true,
                max_output_tokens: None,
            },
        ));
        let (agent, store) =
            agent_with_registry_for_test(Arc::clone(&provider) as Arc<dyn Provider>, registry)
                .await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        (agent, provider, store, session_id)
    }

    fn call_round(name: &str) -> Vec<MockEvent> {
        vec![
            MockEvent::ToolUseStart {
                id: format!("call-{name}"),
                name: name.to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "notes"}),
            },
            MockEvent::MessageEnd {
                stop_reason: crate::provider::mock::MockStopReason::ToolUse,
            },
        ]
    }

    /// A call names its tool on the next request once the call reaches its tool, as Claude Code
    /// records one, and the row keeps it once the turn closes; a name no tool answers to was never
    /// called.
    #[tokio::test]
    async fn a_call_names_its_tool_once_it_reaches_it() {
        let (agent, provider, store, session) = agent_with_a_tool(vec![
            call_round("no_such_tool"),
            call_round("memory_read"),
            text_round("ok"),
        ])
        .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("read it".into(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        let read = crate::stats::ToolUsed {
            name: "memory_read".to_string(),
            mcp: false,
        };
        let named: Vec<_> = provider
            .streams()
            .iter()
            .map(|request| request.tools_used.clone())
            .collect();
        assert_eq!(named, vec![Vec::new(), Vec::new(), vec![read.clone()]]);
        let row = store.load_session_stats(session).await.expect("stats");
        assert_eq!(row.tools_used, vec![read]);
    }

    /// A conversation read at a turn's start names the tools it holds calls to, as Claude Code
    /// reads a resumed transcript, by the same rule: a call to a name no tool answers to is not
    /// one.
    #[tokio::test]
    async fn a_conversation_read_at_a_turn_names_the_tools_it_called() {
        let (agent, provider, _store, _session) = agent_with_a_tool(vec![text_round("ok")]).await;
        let call = |id: &str, name: &str| {
            [
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: id.to_string(),
                        name: name.to_string(),
                        input: serde_json::json!({}),
                        unparsed: None,
                        provider_fields: None,
                    }],
                    provider_fields: None,
                },
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: id.to_string(),
                        content: Vec::new(),
                        is_error: false,
                        display: None,
                    }],
                    provider_fields: None,
                },
            ]
        };
        let mut messages = Conversation::new();
        for message in call("call-0", "no_such_tool")
            .into_iter()
            .chain(call("call-1", "memory_read"))
        {
            messages.append(message);
        }
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("and now?".into(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        let named = provider.streams().pop().expect("a request").tools_used;
        assert_eq!(named, vec![crate::stats::ToolUsed {
            name: "memory_read".to_string(),
            mcp: false,
        }]);
    }

    /// A tool the serving wire does not carry is refused at dispatch before it is reached, so it is
    /// not a call the session made, live or read back from the conversation.
    #[tokio::test]
    async fn a_tool_the_wire_does_not_carry_is_never_called() {
        let (agent, provider, _store, _session) = agent_with_a_tool_on(
            MockProvider::from_rounds(vec![call_round("memory_read"), text_round("ok")])
                .rejecting("memory_read"),
        )
        .await;
        let mut messages = Conversation::new();
        for _ in 0..2 {
            agent
                .run_turn(
                    &mut messages,
                    crate::agent::TurnInput::from_parts("read it".into(), Vec::new())
                        .expect("a prompt"),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect("the turn runs");
        }
        assert!(
            provider
                .streams()
                .iter()
                .all(|request| request.tools_used.is_empty()),
            "{:?}",
            provider
                .streams()
                .iter()
                .map(|request| request.tools_used.clone())
                .collect::<Vec<_>>()
        );
    }

    /// The replies of a turn's rows, in order, with what was recorded about each.
    async fn recorded_replies(
        store: &Store,
        session_id: uuid::Uuid,
    ) -> Vec<(Message, Option<crate::conversation::ReplyRecord>)> {
        store
            .load_events_with_timestamps(session_id)
            .await
            .expect("load")
            .into_iter()
            .filter_map(|(stamp, event)| match event {
                crate::conversation::Event::Append(message) if message.role == Role::Assistant => {
                    Some((message, stamp.reply))
                }
                _ => None,
            })
            .collect()
    }

    /// Each reply is recorded with how it stopped and the profile that sent it, a round that
    /// called a tool as much as the one that ended the turn, and the turn ends on the last.
    #[tokio::test]
    async fn every_reply_records_how_it_stopped() {
        use crate::provider::mock::MockStopReason;
        let (agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "no_such_tool".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            vec![
                MockEvent::Text {
                    text: "half an answer".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::MaxTokens,
                },
            ],
        ])
        .await;
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(outcome.stop_reason, StopReason::MaxTokens);
        let replies = recorded_replies(&store, session_id).await;
        let stops: Vec<Option<StopReason>> = replies
            .iter()
            .map(|(_, reply)| {
                reply
                    .as_ref()
                    .and_then(|reply| reply.stop.as_ref())
                    .map(|stop| stop.reason)
            })
            .collect();
        assert_eq!(stops, [
            Some(StopReason::ToolUse),
            Some(StopReason::MaxTokens)
        ]);
        assert!(
            replies
                .iter()
                .all(|(_, reply)| reply.as_ref().is_some_and(|reply| reply.profile.is_some())),
            "{replies:?}"
        );
    }

    /// A reply with nothing in it is recorded as it came, with nothing of Meka's in it, and a
    /// surface is told by an event of its own; a refusal with no words ends the turn as a refusal
    /// with none, and one with words carries them.
    #[tokio::test]
    async fn an_empty_reply_is_recorded_as_it_came_and_a_refusal_carries_only_the_models_words() {
        use crate::provider::mock::MockStopReason;
        let (agent, _provider, store, session_id, frontend) = agent_with_session(vec![
            vec![MockEvent::MessageEnd {
                stop_reason: MockStopReason::Refusal,
            }],
            vec![
                MockEvent::Text {
                    text: "I won't do that.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::Refusal,
                },
            ],
        ])
        .await;
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(outcome, TurnOutcome {
            stop_reason: StopReason::Refusal,
            refusal_text: None,
        });
        let replies = recorded_replies(&store, session_id).await;
        assert!(replies[0].0.content.is_empty(), "{replies:?}");
        let events = frontend.events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, FrontendEvent::NoAnswer))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, FrontendEvent::AssistantTextDelta(_))),
            "{events:?}"
        );
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("again".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(outcome.refusal_text.as_deref(), Some("I won't do that."));
    }

    /// A reply that ended, with a stop landing before the turn read its end, is recorded as it
    /// came, as every reply that ends is, even when it holds nothing, and said as one that ended
    /// with nothing, as a replay of the log says it; the stop, the model and the spend are its
    /// record's.
    #[tokio::test]
    async fn an_empty_reply_a_stop_lands_behind_is_recorded() {
        use crate::provider::mock::MockStopReason;
        let (agent, _provider, store, session_id, frontend) = agent_with_session(vec![vec![
            MockEvent::Usage { input_tokens: 7 },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
            MockEvent::Stall { ms: 400 },
        ]])
        .await;
        let cancellation = crate::agent::TurnCancellation::new();
        let stop = tokio::spawn({
            let cancellation = cancellation.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                cancellation.cancel(CancelReason::Client);
            }
        });
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                cancellation,
            )
            .await;
        stop.await.expect("the stop landed");
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "{outcome:?}"
        );
        let replies = recorded_replies(&store, session_id).await;
        let (reply, record) = replies.last().expect("the reply is recorded");
        assert!(reply.content.is_empty(), "{reply:?}");
        let record = record.as_ref().expect("a record");
        assert_eq!(record.cut, None);
        assert_eq!(
            record.stop.as_ref().map(|stop| stop.reason),
            Some(StopReason::EndTurn)
        );
        assert!(
            frontend
                .events()
                .iter()
                .any(|event| matches!(event, FrontendEvent::NoAnswer)),
            "{:?}",
            frontend.events()
        );
    }

    /// What a driver hands over after it said its stream failed, the calls a Chat Completions
    /// stream assembles to its end among it, goes to the attempt's partial reply and is never
    /// shown, so the retry the failure allows still runs.
    #[tokio::test]
    async fn what_a_failed_stream_held_is_never_shown_and_leaves_the_retry() {
        use crate::provider::mock::MockStopReason;
        let (agent, _provider, _store, _session_id, frontend) = agent_with_session(vec![
            vec![MockEvent::FailStreamHolding {
                message: "connection reset".to_string(),
                held: vec![
                    MockEvent::ToolUseStart {
                        id: "call-held".to_string(),
                        name: "file_read".to_string(),
                    },
                    MockEvent::ToolUseEnd {
                        input: serde_json::json!({"path": "notes.txt"}),
                    },
                ],
            }],
            vec![
                MockEvent::Text {
                    text: "answered on the retry".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ])
        .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the retry carries the turn");
        assert!(
            !frontend.events().iter().any(|event| matches!(
                event,
                FrontendEvent::ToolCallComposing { id, .. }
                    | FrontendEvent::ToolCallStarted { id, .. } if id == "call-held"
            )),
            "{:?}",
            frontend.events()
        );
        assert!(
            messages
                .iter()
                .any(|message| message.text_content().contains("answered on the retry"))
        );
    }

    /// What a draw order shows of `events`, one word per event.
    fn shown(events: Vec<FrontendEvent>) -> Vec<String> {
        events
            .into_iter()
            .map(|event| match event {
                FrontendEvent::ThinkingProgress { .. } => "progress".to_string(),
                FrontendEvent::ThinkingDelta(words) => format!("thinking:{words}"),
                FrontendEvent::ThinkingBlock { content } => format!("thought:{content}"),
                FrontendEvent::ThinkingEnded => "ended".to_string(),
                FrontendEvent::RedactedThinking => "redacted".to_string(),
                FrontendEvent::AssistantTextDelta(words) => format!("text:{words}"),
                FrontendEvent::ToolCallComposing { id, .. } => format!("composing:{id}"),
                FrontendEvent::ToolCallStarted { id, .. } => format!("started:{id}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// Every part is drawn as it arrives, whichever parts before it are still open, as on an
    /// endpoint that closes each part when the reply ends: the answer overtakes the thought before
    /// it, which is ended on the surfaces first, and each call is announced and started as it
    /// comes. The ends that arrive last draw nothing a surface has already shown.
    #[test]
    fn a_part_is_drawn_as_it_arrives_and_ends_the_thought_it_overtakes() {
        let thinking = |words: &str| FrontendEvent::ThinkingDelta(words.to_string());
        let thought = |words: &str| FrontendEvent::ThinkingBlock {
            content: words.to_string(),
        };
        let text = |words: &str| FrontendEvent::AssistantTextDelta(words.to_string());
        let progress = || FrontendEvent::ThinkingProgress {
            estimated_tokens: None,
        };
        let composing = |id: &str| FrontendEvent::ToolCallComposing {
            id: id.to_string(),
            name: "file_read".to_string(),
        };
        let started = |id: &str| FrontendEvent::ToolCallStarted {
            id: id.to_string(),
            name: "file_read".to_string(),
            input: serde_json::json!({}),
            display_summary: None,
            unparsed: None,
        };
        let mut order = DrawOrder::default();
        assert_eq!(shown(order.arrive(0, thinking("plan"))), ["thinking:plan"]);
        assert_eq!(shown(order.arrive(0, thinking(" it"))), ["thinking: it"]);
        assert_eq!(shown(order.arrive(1, text("The "))), [
            "thought:plan it",
            "text:The "
        ]);
        assert_eq!(shown(order.arrive(1, text("answer"))), ["text:answer"]);
        assert_eq!(shown(order.arrive(2, composing("a"))), ["composing:a"]);
        assert_eq!(shown(order.arrive(3, composing("b"))), ["composing:b"]);
        assert!(order.arrive(0, thought("plan it")).is_empty());
        assert_eq!(shown(order.arrive(2, started("a"))), ["started:a"]);
        assert_eq!(shown(order.arrive(3, started("b"))), ["started:b"]);

        // A call overtakes a thought as the answer does.
        let mut order = DrawOrder::default();
        assert_eq!(shown(order.arrive(0, thinking("plan"))), ["thinking:plan"]);
        assert_eq!(shown(order.arrive(1, composing("a"))), [
            "thought:plan",
            "composing:a"
        ]);

        // A thought nothing overtakes ends as its block reads.
        let mut order = DrawOrder::default();
        assert_eq!(shown(order.arrive(0, thinking("plan"))), ["thinking:plan"]);
        assert_eq!(shown(order.arrive(0, thought("the plan"))), [
            "thought:the plan"
        ]);
        assert_eq!(shown(order.arrive(1, text("answer"))), ["text:answer"]);

        // A thought's own words and progress keep it open, and the answer overtakes it at its own
        // place as at any other.
        let mut order = DrawOrder::default();
        assert_eq!(shown(order.arrive(0, thinking("plan"))), ["thinking:plan"]);
        assert_eq!(shown(order.arrive(0, progress())), ["progress"]);
        assert_eq!(shown(order.arrive(0, thinking(" it"))), ["thinking: it"]);
        assert_eq!(shown(order.arrive(0, text("answer"))), [
            "thought:plan it",
            "text:answer"
        ]);
        assert!(order.arrive(0, thought("plan it")).is_empty());
    }

    /// The end of a thought ends that thought alone: the late end of one that was overtaken, and
    /// the end of one that showed nothing, leave the thought of another part open. With no thought
    /// open, the end of one that showed nothing is passed on as it came.
    #[test]
    fn the_end_of_a_thought_ends_no_other_part_s_thought() {
        let thinking = |words: &str| FrontendEvent::ThinkingDelta(words.to_string());
        let thought = |words: &str| FrontendEvent::ThinkingBlock {
            content: words.to_string(),
        };
        let mut order = DrawOrder::default();
        assert_eq!(shown(order.arrive(0, thinking("first"))), [
            "thinking:first"
        ]);
        assert_eq!(shown(order.arrive(2, thinking("second"))), [
            "thought:first",
            "thinking:second"
        ]);
        assert!(order.arrive(0, thought("first")).is_empty());
        assert!(order.arrive(1, FrontendEvent::ThinkingEnded).is_empty());
        assert_eq!(shown(order.arrive(2, thinking(" more"))), [
            "thinking: more"
        ]);
        assert_eq!(shown(order.arrive(2, thought("second more"))), [
            "thought:second more"
        ]);
        assert_eq!(shown(order.arrive(3, FrontendEvent::ThinkingEnded)), [
            "ended"
        ]);
    }

    /// A thought that was overtaken ends once: its own end draws only the words it drew after, and
    /// nothing when it drew none. A thought that showed no words ends as one, and the withheld
    /// block it stood for is still said when its end arrives.
    #[test]
    fn an_overtaken_thought_ends_once_and_then_for_what_it_drew_since() {
        let thinking = |words: &str| FrontendEvent::ThinkingDelta(words.to_string());
        let thought = |words: &str| FrontendEvent::ThinkingBlock {
            content: words.to_string(),
        };
        let text = |words: &str| FrontendEvent::AssistantTextDelta(words.to_string());
        let mut order = DrawOrder::default();
        assert_eq!(shown(order.arrive(0, thinking("first"))), [
            "thinking:first"
        ]);
        assert_eq!(shown(order.arrive(1, text("answer"))), [
            "thought:first",
            "text:answer"
        ]);
        assert_eq!(shown(order.arrive(0, thinking(" second"))), [
            "thinking: second"
        ]);
        assert_eq!(shown(order.arrive(1, text(" more"))), [
            "thought: second",
            "text: more"
        ]);
        assert_eq!(shown(order.arrive(0, thinking(" third"))), [
            "thinking: third"
        ]);
        assert_eq!(shown(order.arrive(0, thought("first second third"))), [
            "thought: third"
        ]);
        // Its end was its own, so the next thought at the place ends as any other.
        assert_eq!(shown(order.arrive(0, thinking("again"))), [
            "thinking:again"
        ]);
        assert_eq!(shown(order.arrive(0, thought("again"))), ["thought:again"]);

        let mut order = DrawOrder::default();
        let progress = FrontendEvent::ThinkingProgress {
            estimated_tokens: None,
        };
        assert_eq!(shown(order.arrive(0, progress)), ["progress"]);
        assert_eq!(shown(order.arrive(1, text("answer"))), [
            "ended",
            "text:answer"
        ]);
        assert_eq!(shown(order.arrive(0, FrontendEvent::RedactedThinking)), [
            "redacted"
        ]);
    }

    /// What a reply of `events` drew of its reasoning and its answer, one word per event, and the
    /// blocks it recorded.
    async fn drawn_and_recorded(events: Vec<MockEvent>) -> (Vec<String>, Vec<ContentBlock>) {
        let (agent, _provider, _store, _session_id, frontend) =
            agent_with_session(vec![events]).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn");
        let drawn = frontend
            .events()
            .into_iter()
            .filter(|event| {
                matches!(
                    event,
                    FrontendEvent::ThinkingProgress { .. }
                        | FrontendEvent::ThinkingDelta(_)
                        | FrontendEvent::ThinkingBlock { .. }
                        | FrontendEvent::ThinkingEnded
                        | FrontendEvent::RedactedThinking
                        | FrontendEvent::AssistantTextDelta(_)
                )
            })
            .collect();
        let reply = messages
            .iter()
            .find(|message| message.role == Role::Assistant)
            .expect("the reply")
            .content
            .clone();
        (shown(drawn), reply)
    }

    /// An answer streams while the reasoning before it is still open, as llama.cpp sends a reply:
    /// the thought ends on the surfaces when the answer starts, each of the answer's words is drawn
    /// as it arrives, the block's own end at the reply's end draws no second thought, and the
    /// record keeps each part in its place.
    #[tokio::test]
    async fn an_answer_streams_while_the_reasoning_before_it_is_still_open() {
        use crate::provider::mock::MockStopReason;
        let (drawn, reply) = drawn_and_recorded(vec![
            MockEvent::ThinkingProgress {
                estimated_tokens: None,
            },
            MockEvent::ThinkingDelta {
                text: "pondering".to_string(),
            },
            MockEvent::Place { place: 1 },
            MockEvent::Text {
                text: "The ".to_string(),
            },
            MockEvent::Text {
                text: "answer.".to_string(),
            },
            MockEvent::Place { place: 0 },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ])
        .await;
        assert_eq!(drawn, [
            "progress",
            "thinking:pondering",
            "thought:pondering",
            "text:The ",
            "text:answer."
        ]);
        let [
            ContentBlock::Thinking { parts, .. },
            ContentBlock::Text { text, .. },
        ] = reply.as_slice()
        else {
            panic!("{reply:?}");
        };
        assert_eq!(crate::conversation::reasoning_text(parts), "pondering");
        assert_eq!(text, "The answer.");
    }

    /// A part that opens inside a thought on the stream (OpenRouter's `redacted_thinking` inside
    /// the thinking it follows) is drawn after the thought has ended on the surfaces, rather than
    /// over its live row, and the record keeps each part in its place.
    #[tokio::test]
    async fn a_part_that_opens_inside_a_thought_is_drawn_after_the_thought_ends() {
        use crate::provider::mock::MockStopReason;
        let (drawn, reply) = drawn_and_recorded(vec![
            MockEvent::ThinkingProgress {
                estimated_tokens: None,
            },
            MockEvent::ThinkingDelta {
                text: "summary".to_string(),
            },
            MockEvent::Place { place: 1 },
            MockEvent::ThinkingProgress {
                estimated_tokens: None,
            },
            MockEvent::RedactedThinking {
                data: "SEALED".to_string(),
            },
            MockEvent::Place { place: 0 },
            MockEvent::ThinkingComplete {
                opaque: Some(crate::conversation::OpaqueReasoning::Signed {
                    signature: "S".to_string(),
                }),
            },
            MockEvent::Place { place: 2 },
            MockEvent::Text {
                text: "899".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ])
        .await;
        assert_eq!(drawn, [
            "progress",
            "thinking:summary",
            "thought:summary",
            "progress",
            "redacted",
            "text:899"
        ]);
        assert!(
            matches!(reply.as_slice(), [
                ContentBlock::Thinking { .. },
                ContentBlock::RedactedThinking { .. },
                ContentBlock::Text { .. },
            ]),
            "{reply:?}"
        );
    }

    /// A reply stopped mid-stream is recorded whole, its reasoning and the call it made included,
    /// as cut by the stop; the context the next request sends keeps none of it, since the call
    /// never ran and reasoning cut short carries nothing a provider takes back.
    #[tokio::test]
    async fn a_stopped_reply_is_recorded_whole_and_its_context_holds_no_unrun_call() {
        use crate::provider::mock::MockStopReason;
        let (agent, _provider, store, session_id, _frontend) = agent_with_session(vec![vec![
            MockEvent::ThinkingDelta {
                text: "pondering".to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "file_read".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"path": "notes.txt"}),
            },
            MockEvent::Sleep { ms: 5000 },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]])
        .await;
        let cancellation = crate::agent::TurnCancellation::new();
        let stop = tokio::spawn({
            let cancellation = cancellation.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                cancellation.cancel(CancelReason::Client);
            }
        });
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                cancellation,
            )
            .await;
        stop.await.expect("the stop landed");
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "{outcome:?}"
        );
        let replies = recorded_replies(&store, session_id).await;
        let (reply, record) = replies.last().expect("the reply is recorded");
        assert!(
            matches!(reply.content.as_slice(), [
                ContentBlock::Thinking { .. },
                ContentBlock::ToolUse { .. }
            ]),
            "{reply:?}"
        );
        let record = record.as_ref().expect("a record");
        assert_eq!(record.cut, Some(crate::conversation::ReplyCut::Stopped));
        assert_eq!(record.stop, None);
        // Reasoning cut short carries nothing a provider takes back, so the context keeps none of
        // a reply that held no words.
        let view =
            Conversation::from_events(store.load_view_events(session_id).await.expect("view"));
        let last = view.last().expect("the prompt stands in the context");
        assert_eq!(last.role, crate::conversation::Role::User, "{last:?}");
        assert_eq!(
            messages.as_slice().last(),
            Some(last),
            "memory holds what the store holds"
        );
    }

    /// The first round of a reply that thought, made a call and then waited, for a test to cut.
    fn a_reply_with_a_call_then(last: MockEvent) -> Vec<MockEvent> {
        vec![
            MockEvent::ThinkingDelta {
                text: "pondering".to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "file_read".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"path": "notes.txt"}),
            },
            last,
        ]
    }

    /// A round of calls that stopped at the output limit is said once the round has run, after
    /// its call, where a replay of the log says it; a round that asked for its calls is not said.
    #[tokio::test]
    async fn a_round_cut_at_the_limit_is_said_after_its_calls() {
        use crate::provider::mock::MockStopReason;
        let (agent, _provider, _store, _session_id, frontend) = agent_with_session(vec![
            a_reply_with_a_call_then(MockEvent::MessageEnd {
                stop_reason: MockStopReason::MaxTokens,
            }),
            a_reply_with_a_call_then(MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            }),
            vec![
                MockEvent::Text {
                    text: "done".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ])
        .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        let events = frontend.events();
        let stopped: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event, FrontendEvent::ReplyStopped { .. }))
            .map(|(place, _)| place)
            .collect();
        let completed: Vec<usize> = events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event, FrontendEvent::ToolCallCompleted { .. }))
            .map(|(place, _)| place)
            .collect();
        assert_eq!(stopped.len(), 1, "{events:?}");
        assert!(
            completed.len() == 2 && completed[0] < stopped[0] && stopped[0] < completed[1],
            "{events:?}"
        );
    }

    /// A refusal a provider returned whole, with nothing streamed, reaches a surface as its words,
    /// as a streamed refusal's do.
    #[tokio::test]
    async fn a_whole_reply_s_refusal_is_shown() {
        use crate::provider::mock::MockStopReason;
        let (mut agent, _provider, _store, _session_id, frontend) = agent_with_session(vec![vec![
            MockEvent::Refusal {
                text: "I can't help with that.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]])
        .await;
        agent.options.streaming = false;
        let outcome = agent
            .run_turn(
                &mut Conversation::new(),
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(outcome.stop_reason, StopReason::Refusal);
        assert!(
            frontend.events().iter().any(|event| matches!(
                event,
                FrontendEvent::AssistantTextDelta(text) if text == "I can't help with that."
            )),
            "{:?}",
            frontend.events()
        );
    }

    /// A prompt that goes when its turn produced nothing still goes when the turn was stopped while
    /// the model thought: the reply is recorded and the context keeps none of it, so nothing the
    /// prompt drew stands.
    #[tokio::test]
    async fn a_prompt_withdrawn_on_a_stop_goes_though_a_reply_was_recorded() {
        use crate::provider::mock::MockStopReason;
        let (agent, _provider, store, session_id, _frontend) = agent_with_session(vec![vec![
            MockEvent::ThinkingDelta {
                text: "pondering".to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::Sleep { ms: 5000 },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]])
        .await;
        let cancellation = crate::agent::TurnCancellation::new();
        let stop = tokio::spawn({
            let cancellation = cancellation.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                cancellation.cancel(CancelReason::Client);
            }
        });
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt")
                    .retaining(PromptRetention::Withdraw),
                cancellation,
            )
            .await;
        stop.await.expect("the stop landed");
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "{outcome:?}"
        );
        assert!(
            !recorded_replies(&store, session_id).await.is_empty(),
            "the reply is on record"
        );
        let view =
            Conversation::from_events(store.load_view_events(session_id).await.expect("view"));
        assert!(view.is_empty(), "the prompt is withdrawn: {view:?}");
        assert!(messages.is_empty(), "{messages:?}");
    }

    /// A reply whose stream fails after it began is recorded whole as failed, its reasoning and
    /// call included, and the context the next request sends holds none of it, since it held no
    /// words.
    #[tokio::test]
    async fn a_failed_reply_is_recorded_whole_and_its_context_holds_no_unrun_call() {
        let (agent, _provider, store, session_id, _frontend) =
            agent_with_session(vec![a_reply_with_a_call_then(MockEvent::Fail {
                message: "the stream broke".to_string(),
            })])
            .await;
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        assert!(outcome.is_err(), "{outcome:?}");
        let replies = recorded_replies(&store, session_id).await;
        let (reply, record) = replies.last().expect("the reply is recorded");
        assert!(
            matches!(reply.content.as_slice(), [
                ContentBlock::Thinking { .. },
                ContentBlock::ToolUse { .. }
            ]),
            "{reply:?}"
        );
        assert_eq!(
            record.as_ref().and_then(|record| record.cut),
            Some(crate::conversation::ReplyCut::Failed)
        );
        let view =
            Conversation::from_events(store.load_view_events(session_id).await.expect("view"));
        assert_eq!(
            view.last().map(|last| last.role),
            Some(crate::conversation::Role::User),
            "the context keeps none of a reply that held no words: {:?}",
            view.last()
        );
    }

    /// A reply an inbox interrupt cuts is recorded whole as interrupted, its call included, and
    /// the request that carries the message holds the reasoning without the call.
    #[tokio::test]
    async fn an_interrupted_reply_is_recorded_whole_and_the_next_request_holds_no_unrun_call() {
        let (agent, provider, store, session_id, _frontend) = agent_with_session(vec![
            a_reply_with_a_call_then(MockEvent::Sleep { ms: 5000 }),
            text_round("carrying on with your message"),
        ])
        .await;
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "stop, do this instead",
            std::time::Duration::from_millis(300),
        );
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs on");
        enqueued.await.expect("enqueued");
        let replies = recorded_replies(&store, session_id).await;
        let (reply, record) = replies.first().expect("the cut reply is recorded");
        assert!(
            matches!(reply.content.as_slice(), [
                ContentBlock::Thinking { .. },
                ContentBlock::ToolUse { .. }
            ]),
            "{reply:?}"
        );
        assert_eq!(
            record.as_ref().and_then(|record| record.cut),
            Some(crate::conversation::ReplyCut::Interrupted)
        );
        let requests = provider.streams();
        assert_eq!(requests.len(), 2, "the cut request and the one after it");
        assert!(
            !requests[1]
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| matches!(block, ContentBlock::ToolUse { .. })),
            "{:?}",
            requests[1].messages
        );
    }

    fn a_stalled_answer(first: &str, rest: &str) -> Vec<MockEvent> {
        vec![
            MockEvent::Text {
                text: first.to_string(),
            },
            MockEvent::Sleep { ms: 5000 },
            MockEvent::Text {
                text: rest.to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: crate::provider::mock::MockStopReason::EndTurn,
            },
        ]
    }

    fn notices(frontend: &crate::frontend::testing::RecordingFrontend) -> Vec<String> {
        frontend
            .events()
            .iter()
            .filter_map(|event| match event {
                FrontendEvent::Notice(notice) => Some(notice.text.clone()),
                _ => None,
            })
            .collect()
    }

    /// A stream cut by a stop on a backend that reports usage only with its last event has
    /// measured nothing. The gauge keeps the last measurement rather than reading zero, which
    /// would silence the ceiling check until the next uncut round.
    #[tokio::test]
    async fn a_cut_stream_leaves_the_last_occupancy_standing() {
        let (agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
            vec![
                MockEvent::Usage { input_tokens: 500 },
                MockEvent::Text {
                    text: "measured".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: crate::provider::mock::MockStopReason::EndTurn,
                },
            ],
            a_stalled_answer("the first half", " never sent"),
        ])
        .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("measure".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the measured turn runs");
        assert_eq!(agent.cells().context_occupancy(), 500);

        let cancellation = crate::agent::TurnCancellation::new();
        let stop = tokio::spawn({
            let cancellation = cancellation.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                cancellation.cancel(CancelReason::Client);
            }
        });
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("again".to_string(), Vec::new())
                    .expect("a prompt"),
                cancellation,
            )
            .await;
        stop.await.expect("the stop landed");
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "the stream was cut: {outcome:?}"
        );
        assert_eq!(
            agent.cells().context_occupancy(),
            500,
            "the cut round measured nothing, so the last measurement stands"
        );
        assert_eq!(
            store.load_context_tokens(session_id).await.expect("load"),
            Some(500),
            "and the row keeps it too"
        );
    }

    /// A reply that arrived whole and reports no usage still records: the measurement, whatever
    /// it says, is what clears the reservation a whole read made this round, and a backend that
    /// never reports usage would otherwise pile reservations up across rounds until every read
    /// was cut to the floor. Only a stream cut before it measured keeps the last figure.
    #[tokio::test]
    async fn an_uncut_round_that_reports_no_usage_still_clears_the_reservation() {
        let (agent, _provider, _store, _session_id, _frontend) =
            agent_with_session(vec![text_round("unmeasured")]).await;
        agent
            .cells()
            .context_reserved
            .store(1_000, std::sync::atomic::Ordering::Relaxed);
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(
            agent.cells().context_occupancy(),
            0,
            "the round measured nothing and said so; the reservation went with it"
        );
    }

    /// A rewind is a rewrite like a compaction: what the model was shown of files and of its own
    /// argument mistakes goes with the turns, or a `file_edit` after `/rewind` trusts a read the
    /// model no longer holds and a repeated mistake gets no hint.
    #[tokio::test]
    async fn a_rewrite_forgets_the_files_read_and_the_advisories_shown() {
        let (agent, _provider, _store, _session_id, _frontend) =
            agent_with_session(vec![text_round("ok")]).await;
        agent
            .tool_registry()
            .record_read_for_test(std::path::PathBuf::from("/tmp/read.txt"))
            .await;
        crate::sync::lock(&agent.schema_advisories_sent).insert("file_edit".to_string());
        agent.cells().record_context_tokens(1_000);

        agent
            .reset_conversation_markers(&crate::conversation::Conversation::new())
            .await;

        assert_eq!(agent.tool_registry().tracked_reads_for_test().await, 0);
        assert!(crate::sync::lock(&agent.schema_advisories_sent).is_empty());
        assert_eq!(
            agent.cells().context_occupancy(),
            0,
            "an emptied conversation reads as turn zero"
        );
    }

    /// An interrupt does not wait for the answer being streamed: the stream is dropped, the text
    /// that had arrived is kept as the answer so far, the message follows it, and the same turn
    /// carries on with a request that ends on the message.
    #[tokio::test]
    async fn an_interrupt_cuts_a_streaming_answer_and_the_turn_goes_on_with_it() {
        let (agent, provider, store, session_id, frontend) = agent_with_session(vec![
            a_stalled_answer("the first half", " and the rest, never sent"),
            text_round("carrying on with your message"),
        ])
        .await;
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "stop, do this instead",
            std::time::Duration::from_millis(300),
        );
        let started = std::time::Instant::now();
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs on");
        let item_id = enqueued.await.expect("enqueued");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "the stalled answer was cut, not waited out: {:?}",
            started.elapsed()
        );

        let conversation = messages.as_slice();
        assert_eq!(
            conversation.len(),
            4,
            "prompt, partial, message, answer: {conversation:?}"
        );
        assert_eq!(conversation[1].role, Role::Assistant);
        assert_eq!(conversation[1].text_content(), "the first half");
        assert_eq!(conversation[2].role, Role::User);
        let injected = text_blocks(&conversation[2]);
        assert_eq!(injected.len(), 1, "{:?}", conversation[2]);
        assert!(
            injected[0].starts_with("[Message from test, arrived ")
                && injected[0].contains("while you were working]\nstop, do this instead"),
            "{}",
            injected[0]
        );
        assert_eq!(
            conversation[3].text_content(),
            "carrying on with your message"
        );

        let requests = provider.streams();
        assert_eq!(requests.len(), 2, "the cut request and the one after it");
        assert_eq!(
            requests[1]
                .messages
                .last()
                .map(|message| text_blocks(message)),
            Some(injected.clone()),
            "the second request ends on the message"
        );
        let item = store
            .inbox_store()
            .get(item_id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(item.state(), InboxState::Delivered);
        let stored = store.load_events(session_id).await.expect("events");
        assert_eq!(stored.len(), 4, "four appends and no repair: {stored:?}");
        assert!(
            stored
                .iter()
                .all(|event| matches!(event, crate::conversation::Event::Append(_))),
            "{stored:?}"
        );
        assert!(
            notices(&frontend)
                .iter()
                .any(|text| text == "Interrupted the answer to read a message from 'test'."),
            "the cut is announced: {:?}",
            notices(&frontend)
        );
    }

    /// A steer that arrives while the model writes the reply that gets nudged rides the nudge,
    /// the way one rides a tool round's results: the model reads it with the list, and the item
    /// is stamped as carried by the nudge's save.
    #[tokio::test]
    async fn a_steer_that_arrives_during_the_nudged_reply_rides_the_nudge() {
        use crate::provider::mock::MockStopReason;

        let (agent, provider, store, session_id, _frontend) = agent_with_session(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["write the tests"]}),
            ),
            vec![
                MockEvent::Sleep { ms: 400 },
                MockEvent::Text {
                    text: "I have planned it.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            complete_round("edit-1", 1),
            answer_round("done", MockStopReason::EndTurn),
        ])
        .await;
        register_checklist_tools(&agent, &store);
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Steer,
            "and name the file",
            std::time::Duration::from_millis(150),
        );
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs on");
        let item_id = enqueued.await.expect("enqueued");

        let nudge = messages
            .as_slice()
            .iter()
            .find(|message| message.is_nudge())
            .expect("the reply with the item open was nudged");
        assert!(
            text_blocks(nudge)
                .iter()
                .any(|text| text.contains("while you were working]\nand name the file")),
            "the steer rides the nudge: {nudge:?}"
        );
        let requests = provider.streams();
        assert!(
            requests[2]
                .messages
                .last()
                .is_some_and(|last| last.is_nudge() && text_blocks(last).len() == 1),
            "the request after the nudge carries the nudge and the steer as one message"
        );
        let item = store
            .inbox_store()
            .get(item_id)
            .await
            .expect("read")
            .expect("the item");
        assert_eq!(item.state(), crate::inbox::InboxState::Delivered);
    }

    /// A steer that arrives while the model writes the reply that would end the turn is answered
    /// in the same turn: the reply is kept, the steer follows it, and the model answers again,
    /// rather than the steer waiting for whichever turn opens next.
    #[tokio::test]
    async fn a_steer_that_arrives_during_the_final_reply_continues_the_turn() {
        use crate::provider::mock::MockStopReason;

        let (agent, provider, store, session_id, _frontend) = agent_with_session(vec![
            vec![
                MockEvent::Sleep { ms: 400 },
                MockEvent::Text {
                    text: "first answer".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            answer_round("second answer", MockStopReason::EndTurn),
        ])
        .await;
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Steer,
            "and in French",
            std::time::Duration::from_millis(150),
        );
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("answer".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs on");
        let item_id = enqueued.await.expect("enqueued");

        assert!(
            matches!(outcome, TurnOutcome {
                stop_reason: StopReason::EndTurn,
                ..
            }),
            "{outcome:?}"
        );
        let requests = provider.streams();
        assert_eq!(
            requests.len(),
            2,
            "the steer earned the turn a second request"
        );
        let last = requests[1].messages.last().expect("a message");
        assert!(
            last.role == Role::User
                && text_blocks(last)
                    .iter()
                    .any(|text| text.ends_with("while you were working]\nand in French")),
            "the second request ends on the steer: {last:?}"
        );
        let replies: Vec<String> = messages
            .as_slice()
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .map(Message::text_content)
            .collect();
        assert_eq!(replies, ["first answer", "second answer"]);
        let item = store
            .inbox_store()
            .get(item_id)
            .await
            .expect("read")
            .expect("the item");
        assert_eq!(item.state(), crate::inbox::InboxState::Delivered);
    }

    /// An interrupt that lands during a nudge round rides the nudge, as a text block behind the
    /// nudge's own: the message stays a nudge by its shape, and the person's words stay the
    /// person's, in memory and in the store alike.
    #[tokio::test]
    async fn an_interrupt_during_a_nudge_round_rides_the_nudge() {
        use crate::provider::mock::MockStopReason;

        let (agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["write the tests"]}),
            ),
            answer_round("I have planned it.", MockStopReason::EndTurn),
            vec![
                MockEvent::Sleep { ms: 5000 },
                MockEvent::Text {
                    text: "late".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            answer_round("carrying on", MockStopReason::EndTurn),
            complete_round("edit-1", 1),
            answer_round("done", MockStopReason::EndTurn),
        ])
        .await;
        register_checklist_tools(&agent, &store);
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "actually, this",
            std::time::Duration::from_millis(300),
        );
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs on");
        enqueued.await.expect("enqueued");

        let view = messages.as_slice();
        let nudge_at = view
            .iter()
            .position(Message::is_nudge)
            .unwrap_or_else(|| panic!("the reply with the item open was nudged: {view:?}"));
        let nudge = &view[nudge_at];
        assert!(
            text_blocks(nudge)
                .iter()
                .any(|text| text.contains("while you were working]\nactually, this")),
            "the item rides the nudge as a block of its own: {nudge:?}"
        );
        assert_eq!(
            view[nudge_at + 1].role,
            Role::Assistant,
            "and nothing else was put between the nudge and the reply: {view:?}"
        );
        let stored = store
            .load_conversation(session_id)
            .await
            .expect("the stored conversation");
        assert_eq!(
            stored
                .as_slice()
                .iter()
                .filter(|message| message.is_nudge())
                .count(),
            view.iter().filter(|message| message.is_nudge()).count(),
            "the store reads the same nudges back"
        );
        assert!(
            stored.as_slice().iter().any(|message| {
                message.is_nudge()
                    && text_blocks(message)
                        .iter()
                        .any(|text| text.contains("actually, this"))
            }),
            "with the person's words as the person's, behind the nudge: {:?}",
            stored.as_slice()
        );
    }

    /// Nothing had streamed when the interrupt landed, so there is no answer to put the message
    /// after: it joins the prompt that was cut, and the log still ends on that one appended
    /// opening.
    #[tokio::test]
    async fn an_interrupt_before_the_provider_answers_joins_the_prompt_it_cut() {
        let (agent, provider, store, session_id, _frontend) = agent_with_session(vec![
            vec![
                MockEvent::Sleep { ms: 5000 },
                MockEvent::Text {
                    text: "late".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: crate::provider::mock::MockStopReason::EndTurn,
                },
            ],
            text_round("carrying on"),
        ])
        .await;
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "actually, this",
            std::time::Duration::from_millis(300),
        );
        let started = std::time::Instant::now();
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs on");
        let item_id = enqueued.await.expect("enqueued");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));

        let conversation = messages.as_slice();
        assert_eq!(
            conversation.len(),
            2,
            "the joined prompt and the answer: {conversation:?}"
        );
        let joined = text_blocks(&conversation[0]);
        assert_eq!(joined.len(), 2, "{:?}", conversation[0]);
        assert_eq!(joined[0], "work");
        assert!(
            joined[1].contains("while you were working]\nactually, this"),
            "{}",
            joined[1]
        );
        let requests = provider.streams();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1]
                .messages
                .last()
                .map(|message| text_blocks(message)),
            Some(joined.clone())
        );
        let stored = store.load_events(session_id).await.expect("events");
        assert!(
            matches!(
                stored.as_slice(),
                [
                    crate::conversation::Event::Append(_),
                    crate::conversation::Event::Repair {
                        replaced_count: 1,
                        messages
                    },
                    crate::conversation::Event::Append(_),
                    crate::conversation::Event::Append(_),
                ] if messages.is_empty()
            ),
            "the prompt was taken back and put again with the message: {stored:?}"
        );
        assert_eq!(
            store
                .inbox_store()
                .get(item_id)
                .await
                .expect("get")
                .expect("row")
                .state(),
            InboxState::Delivered
        );
    }

    /// An interrupt whose prompt cannot be saved puts back the outcomes it claimed with the
    /// interrupt: no message carries them, so a later turn reads them, where otherwise nothing
    /// would.
    #[tokio::test]
    async fn an_interrupt_that_cannot_save_its_prompt_puts_its_outcomes_back() {
        let (mut agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
            vec![
                MockEvent::Sleep { ms: 5000 },
                MockEvent::Text {
                    text: "late".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: crate::provider::mock::MockStopReason::EndTurn,
                },
            ],
            text_round("carrying on"),
        ])
        .await;
        agent.enable_background_for_test(2);
        let task = crate::task::BackgroundTask {
            id: uuid::Uuid::new_v4().to_string(),
            session_id,
            tool: "shell_execute".to_string(),
            label: "cargo test".to_string(),
            status: crate::task::TaskStatus::Running,
            outcome: None,
            scratchpad_entry: None,
            started_at: chrono::Utc::now(),
            finished_at: None,
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        };
        let background = store.background_store();
        background
            .start_background_task(&task)
            .await
            .expect("start");
        background
            .finish_background_task(
                &task.id,
                crate::task::TaskStatus::Completed,
                Some("42 passed".to_string()),
                None,
            )
            .await
            .expect("finish");
        store
            .run_sql_for_test(
                "CREATE TRIGGER refuse_the_prompt BEFORE INSERT ON messages \
                 WHEN NEW.content LIKE '%unsavable prompt%' \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .await;
        let _enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "actually, this",
            std::time::Duration::from_millis(300),
        );
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("unsavable prompt".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        assert!(outcome.is_err(), "the prompt cannot be saved: {outcome:?}");
        let undelivered = background
            .list_undelivered_background_tasks(session_id)
            .await
            .expect("tasks");
        assert_eq!(undelivered.len(), 1, "the outcome is offered again");
    }

    /// A finished task's row, claimed for a turn to carry, as a host claims one.
    async fn claimed_outcome(store: &Store, session_id: Uuid) -> Vec<crate::task::BackgroundTask> {
        let task = crate::task::BackgroundTask {
            id: uuid::Uuid::new_v4().to_string(),
            session_id,
            tool: "shell_execute".to_string(),
            label: "cargo test".to_string(),
            status: crate::task::TaskStatus::Running,
            outcome: None,
            scratchpad_entry: None,
            started_at: chrono::Utc::now(),
            finished_at: None,
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        };
        let background = store.background_store();
        background
            .start_background_task(&task)
            .await
            .expect("start");
        background
            .finish_background_task(
                &task.id,
                crate::task::TaskStatus::Completed,
                Some("42 passed".to_string()),
                None,
            )
            .await
            .expect("finish");
        let claimed = crate::background::claim_outcomes_now(store, session_id).await;
        assert_eq!(claimed.len(), 1, "claimed");
        claimed
    }

    /// A turn refused before it opens, here for a history holding an image on a profile without
    /// vision, puts back the outcomes it was to carry, so a turn that can carry them reads them.
    #[tokio::test]
    async fn a_turn_refused_before_it_opens_puts_its_outcomes_back() {
        let (mut agent, provider, store, session_id, _frontend) =
            agent_with_session(vec![text_round("seen")]).await;
        agent.enable_background_for_test(2);
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("a profile that reads images runs the turn");
        agent.set_provider(crate::provider::ResolvedProfile {
            provider: provider.clone(),
            profile: "text-only".to_string(),
            context_window: 200_000,
            vision: false,
            max_output_tokens: None,
        });
        let claimed = claimed_outcome(&store, session_id).await;
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::outcomes(claimed),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("refused for the history's image");
        let undelivered = store
            .background_store()
            .list_undelivered_background_tasks(session_id)
            .await
            .expect("tasks");
        assert_eq!(undelivered.len(), 1, "the outcome is offered again");
    }

    /// A turn that fails with its prompt unsaved, and cannot save it on the way out either, puts
    /// back the outcomes the prompt carries: no stored message holds them.
    #[tokio::test]
    async fn a_failed_turn_whose_prompt_cannot_be_saved_puts_its_outcomes_back() {
        let (mut agent, _provider, store, session_id, _frontend) =
            agent_with_session(vec![vec![MockEvent::Fail {
                message: "the provider broke".to_string(),
            }]])
            .await;
        agent.enable_background_for_test(2);
        let claimed = claimed_outcome(&store, session_id).await;
        store
            .run_sql_for_test(
                "CREATE TRIGGER refuse_the_prompt BEFORE INSERT ON messages \
                 WHEN NEW.content LIKE '%unsavable prompt%' \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("unsavable prompt".to_string(), Vec::new())
                    .expect("a prompt")
                    .riding(claimed),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the provider fails");
        let undelivered = store
            .background_store()
            .list_undelivered_background_tasks(session_id)
            .await
            .expect("tasks");
        assert_eq!(undelivered.len(), 1, "the outcome is offered again");
    }

    /// The blocking path has nothing partial to keep, so a whole reply still being generated is
    /// dropped and the turn goes on as the streaming path does when nothing had streamed.
    #[tokio::test]
    async fn an_interrupt_drops_a_blocking_reply_still_being_generated_and_goes_on() {
        let (mut agent, provider, store, session_id, _frontend) = agent_with_session(vec![
            vec![
                MockEvent::Sleep { ms: 3000 },
                MockEvent::Text {
                    text: "never delivered".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: crate::provider::mock::MockStopReason::EndTurn,
                },
            ],
            text_round("carrying on"),
        ])
        .await;
        agent.options.streaming = false;
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "now",
            std::time::Duration::from_millis(50),
        );
        let started = std::time::Instant::now();
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs on");
        enqueued.await.expect("enqueued");
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(provider.completions().len(), 2);
        assert_eq!(messages.len(), 2);
        assert_eq!(text_blocks(&messages.as_slice()[0]).len(), 2);
        assert_eq!(messages.as_slice()[1].text_content(), "carrying on");
    }

    /// A tool is never cut: an interrupt that lands while one runs is read at the boundary after
    /// its results, exactly as a steer is.
    #[tokio::test]
    async fn an_interrupt_during_a_tool_round_waits_for_its_results() {
        let (agent, provider, store) = agent_that_enqueues_while_running(
            a_tool_round_then_done(),
            InboxClass::Interrupt,
            "faster, please",
        )
        .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        let requests = provider.streams();
        assert_eq!(requests.len(), 2, "the tool round and the request after it");
        let boundary = requests[1]
            .messages
            .last()
            .expect("the second request ends on the round's results");
        assert!(
            matches!(
                boundary.content.first(),
                Some(ContentBlock::ToolResult { .. })
            ),
            "the results lead the message: {boundary:?}"
        );
        let injected = text_blocks(boundary);
        assert_eq!(injected.len(), 1, "{boundary:?}");
        assert!(
            injected[0].contains("while you were working]\nfaster, please"),
            "{}",
            injected[0]
        );
        let session_id = agent.session_id().expect("the turn created a session");
        assert!(
            store
                .inbox_store()
                .list_open(session_id)
                .await
                .expect("list")
                .is_empty()
        );
        let stored = store.load_events(session_id).await.expect("events");
        assert!(
            stored
                .iter()
                .all(|event| matches!(event, crate::conversation::Event::Append(_))),
            "nothing was cut or taken back: {stored:?}"
        );
    }

    /// A driver-opened turn cut before the provider accepted anything still withdraws its prompt
    /// when it then fails, and the interrupt that joined the prompt is offered again with it.
    #[tokio::test]
    async fn a_withdrawn_prompt_takes_the_interrupt_that_joined_it_back_too() {
        let (agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
            vec![
                MockEvent::Sleep { ms: 5000 },
                MockEvent::Text {
                    text: "late".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: crate::provider::mock::MockStopReason::EndTurn,
                },
            ],
            vec![MockEvent::Fail {
                message: "provider down".to_string(),
            }],
        ])
        .await;
        let inbox = store.inbox_store();
        let opener = inbox
            .enqueue(
                NewInboxItem::from_parts(
                    session_id,
                    InboxClass::Steer,
                    Some("test".to_string()),
                    "hello?",
                )
                .expect("item"),
            )
            .await
            .expect("enqueue")
            .id;
        let waiting = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "and this",
            std::time::Duration::from_millis(300),
        );
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(waiting)
                    .expect("items")
                    .retaining(PromptRetention::Withdraw),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        let interrupt = enqueued.await.expect("enqueued");
        assert!(outcome.is_err(), "the provider rejected: {outcome:?}");
        assert_eq!(messages.len(), 0, "the prompt was withdrawn");
        for id in [opener, interrupt] {
            let item = inbox.get(id).await.expect("get").expect("row");
            assert_eq!(item.state(), InboxState::Pending, "{item:?}");
            assert_eq!(
                item.attempts, 0,
                "counted by the driver, not the withdrawal"
            );
        }
        let events = store.load_events(session_id).await.expect("events");
        assert!(
            matches!(
                events.last(),
                Some(crate::conversation::Event::Repair {
                    replaced_count: 1,
                    messages,
                }) if messages.is_empty()
            ),
            "{events:?}"
        );
    }

    /// An outcome an interrupt lands on a withdrawable prompt keeps the prompt when the turn then
    /// fails: the row is stamped, so the message is the report's only copy, and the item that
    /// joined with it rides the kept prompt rather than being offered again.
    #[tokio::test]
    async fn a_prompt_an_interrupt_landed_an_outcome_on_is_kept_when_the_turn_fails() {
        use crate::task::{BackgroundTask, TaskStatus};
        let (mut agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
            vec![
                MockEvent::Sleep { ms: 5000 },
                MockEvent::Text {
                    text: "late".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: crate::provider::mock::MockStopReason::EndTurn,
                },
            ],
            vec![MockEvent::Fail {
                message: "provider down".to_string(),
            }],
        ])
        .await;
        agent.enable_background_for_test(2);
        let background = store.background_store();
        let task = BackgroundTask {
            id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
            session_id,
            tool: "shell_execute".to_string(),
            label: "cargo test".to_string(),
            status: TaskStatus::Running,
            outcome: None,
            scratchpad_entry: None,
            started_at: chrono::Utc::now(),
            finished_at: None,
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        };
        background
            .start_background_task(&task)
            .await
            .expect("start");
        background
            .finish_background_task(
                &task.id,
                TaskStatus::Completed,
                Some("42 passed".to_string()),
                None,
            )
            .await
            .expect("finish");
        let inbox = store.inbox_store();
        inbox
            .enqueue(
                NewInboxItem::from_parts(
                    session_id,
                    InboxClass::Steer,
                    Some("test".to_string()),
                    "hello?",
                )
                .expect("item"),
            )
            .await
            .expect("enqueue");
        let waiting = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "and this",
            std::time::Duration::from_millis(300),
        );
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(waiting)
                    .expect("items")
                    .retaining(PromptRetention::Withdraw),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        let interrupt = enqueued.await.expect("enqueued");
        assert!(outcome.is_err(), "the provider rejected: {outcome:?}");
        assert_eq!(
            messages.len(),
            1,
            "the prompt is kept: {:?}",
            messages.as_slice()
        );
        let prompt = &messages.as_slice()[0];
        assert!(
            text_blocks(prompt)
                .iter()
                .any(|text| text.contains("42 passed")),
            "the report rides the kept prompt: {prompt:?}"
        );
        assert!(
            background
                .list_undelivered_background_tasks(session_id)
                .await
                .expect("list")
                .is_empty(),
            "the row stays stamped"
        );
        let item = inbox.get(interrupt).await.expect("get").expect("row");
        assert_eq!(
            item.state(),
            InboxState::Appended,
            "the item rides the kept prompt: {item:?}"
        );
        let events = store.load_events(session_id).await.expect("events");
        assert!(
            matches!(
                events.last(),
                Some(crate::conversation::Event::Append(message))
                    if text_blocks(message).iter().any(|text| text.contains("42 passed"))
            ),
            "the kept prompt is the log's end: {events:?}"
        );
    }

    /// A turn opened on items that were all withdrawn while it started has nothing to say, and
    /// says nothing: no message, no request, no row.
    #[tokio::test]
    async fn a_turn_whose_items_were_all_withdrawn_while_it_started_sends_nothing() {
        let (agent, provider, store, session_id, _frontend) =
            agent_with_session(vec![text_round("unreachable")]).await;
        let inbox = store.inbox_store();
        let id = inbox
            .enqueue(
                NewInboxItem::from_parts(
                    session_id,
                    InboxClass::Steer,
                    Some("test".to_string()),
                    "never mind",
                )
                .expect("item"),
            )
            .await
            .expect("enqueue")
            .id;
        let waiting = inbox
            .take_pending(session_id, &[], chrono::Utc::now())
            .await
            .expect("pending");
        // Between the driver's read and the turn's own: the window a DELETE can land in.
        inbox.withdraw(id, None, None).await.expect("withdraw");
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(waiting)
                    .expect("items")
                    .retaining(PromptRetention::Withdraw),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        assert!(
            matches!(outcome, Err(MekaError::EmptyPrompt)),
            "{outcome:?}"
        );
        assert_eq!(messages.len(), 0);
        assert!(provider.streams().is_empty(), "no request went out");
        assert!(
            store
                .load_events(session_id)
                .await
                .expect("events")
                .is_empty()
        );
    }

    /// A profile with `vision` off is refused a turn over a history that holds an image before
    /// any request leaves, with the remedy, and the same history runs again on a profile that
    /// reads images.
    #[tokio::test]
    async fn a_profile_without_vision_is_refused_a_turn_over_a_history_with_images() {
        use crate::provider::mock::MockStopReason;
        let answer = |text: &str| {
            vec![
                MockEvent::Text {
                    text: text.to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ]
        };
        let (agent, provider, store, session_id, _frontend) =
            agent_with_session(vec![answer("seen"), answer("seen again")]).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("a profile that reads images runs the turn");
        let events_before = store.load_events(session_id).await.expect("events").len();

        let text_only = |vision: bool| crate::provider::ResolvedProfile {
            provider: provider.clone(),
            profile: "text-only".to_string(),
            context_window: 200_000,
            vision,
            max_output_tokens: None,
        };
        agent.set_provider(text_only(false));
        let refused = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("and now?".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("a profile without vision is refused the history's image");
        assert!(
            matches!(&refused, MekaError::Config(message) if message.contains("'text-only' does not read images") && message.contains("1 image;")),
            "{refused}"
        );
        assert_eq!(provider.streams().len(), 1, "no request went out");
        assert_eq!(
            store.load_events(session_id).await.expect("events").len(),
            events_before,
            "the refusal leaves no trace"
        );

        agent.set_provider(text_only(true));
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("and now?".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("a profile that reads images runs the same history");
        assert_eq!(provider.streams().len(), 2);
    }

    /// A repair riding a request an interrupt cut was never judged, so the tier is tried again on
    /// the next refusal rather than skipped for the one after, which destroys more.
    #[tokio::test]
    async fn an_interrupt_does_not_spend_the_degrade_tier_it_cut() {
        use crate::provider::mock::MockStopReason;
        let (agent, provider, store, session_id, _frontend) = agent_with_session(vec![
            // Refused: the attachments tier strips the image and retries.
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
            // The retry, cut by an interrupt before it answers.
            vec![
                MockEvent::Sleep { ms: 5000 },
                MockEvent::Text {
                    text: "late".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            // Refused again: only the attachments tier has anything to remove here, so a walk
            // that had moved past it would fail the turn.
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
            text_round("I could not see that image."),
        ])
        .await;
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "also, hurry",
            std::time::Duration::from_millis(300),
        );
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        enqueued.await.expect("enqueued");
        assert!(
            matches!(
                outcome,
                Ok(TurnOutcome {
                    stop_reason: StopReason::EndTurn,
                    ..
                })
            ),
            "the tier the cut put back is spent on the next refusal, and the turn gets through: \
             {outcome:?}"
        );
        assert_eq!(provider.streams().len(), 4);
        let user = &messages.as_slice()[0];
        assert!(
            user.content
                .iter()
                .all(|block| !matches!(block, ContentBlock::Image { .. })),
            "the refused image is gone, replaced once: {user:?}"
        );
        assert!(
            text_blocks(user)
                .iter()
                .any(|text| text.contains("while you were working]\nalso, hurry")),
            "and the message that cut the retry rode the prompt: {user:?}"
        );
    }

    /// The text that streamed before the connection died is kept: it was on screen, and losing it
    /// from the conversation and the store makes the user re-ask for what they had already read.
    #[tokio::test]
    async fn a_mid_stream_failure_keeps_the_text_that_had_arrived() {
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Text {
                text: "the first half".to_string(),
            },
            MockEvent::FailStream {
                message: "connection reset".to_string(),
            },
        ]]));
        let (agent, store) = agent_for_test(provider as Arc<dyn Provider>).await;
        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        assert!(
            matches!(outcome, Err(MekaError::StreamError(_))),
            "the failure is still reported: {outcome:?}"
        );
        let last = messages.as_slice().last().expect("the partial answer");
        assert_eq!(last.role, Role::Assistant);
        assert_eq!(last.text_content(), "the first half");
        let stored = store
            .load_events(agent.session_id().expect("the turn created the session"))
            .await
            .expect("load");
        assert!(
            stored.iter().any(|event| matches!(
                event,
                crate::conversation::Event::Append(message) if message.text_content() == "the first half"
            )),
            "and it is in the store, so a resume shows it: {stored:?}"
        );
    }

    use std::sync::Arc;

    use super::PromptRetention;
    use crate::{
        agent::tests::agent_at_for_test,
        conversation::{Conversation, Message, Role},
        error::MekaError,
        provider::{
            Provider,
            mock::{MockEvent, MockProvider},
        },
    };

    fn unreachable_provider(rounds: usize) -> Arc<MockProvider> {
        Arc::new(MockProvider::from_rounds(
            (0..rounds)
                .map(|_| {
                    vec![MockEvent::Fail {
                        message: "error sending request: connection refused".to_string(),
                    }]
                })
                .collect(),
        ))
    }

    /// The case that motivated this: Meka up, provider unreachable, a schedule firing on its
    /// interval for the length of the outage. Each fire persists its prompt before the call and
    /// then fails, so without withdrawal the conversation collects one unanswered message per fire.
    #[tokio::test]
    async fn a_provider_outage_leaves_no_residue_from_scheduled_fires() {
        let (agent, store) = agent_for_test(unreachable_provider(12)).await;
        let mut messages = Conversation::new();

        for _ in 0..12 {
            agent
                .run_turn(
                    &mut messages,
                    crate::agent::TurnInput::from_parts(
                        "[Schedule 7f3a1b2c fired] check the news".to_string(),
                        Vec::new(),
                    )
                    .expect("a prompt")
                    .retaining(PromptRetention::Withdraw),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect_err("the provider is unreachable");
        }

        assert!(
            messages.is_empty(),
            "a day of failed fires must not accumulate: {:?}",
            messages.as_slice()
        );
        // And the withdrawal reached disk, so resuming the session does not bring them back.
        let session_id = agent
            .session_id()
            .expect("the first turn created the session");
        let events = store.load_events(session_id).await.expect("load events");
        assert!(
            Conversation::from_events(events).is_empty(),
            "the materialized view is empty after a reload too"
        );
    }

    /// A `Keep` prompt survives a failed turn, in the conversation and on disk.
    ///
    /// `Keep` exists because the prompt may carry something that exists nowhere else: a
    /// background outcome, whose row is stamped delivered before the turn starts and is never
    /// handed out again. A failed turn that discards it therefore destroys the only copy, and the
    /// user's retry finds nothing left to retry with.
    ///
    /// This covers the ordinary failure, where the eager persist succeeded and the withdrawal arm
    /// must decline to fire. The `!user_saved` arm beside it is covered by
    /// `a_kept_prompt_survives_a_turn_whose_store_could_not_persist_it`.
    #[tokio::test]
    async fn a_kept_prompt_survives_a_failed_turn() {
        let (agent, store) = agent_for_test(unreachable_provider(1)).await;
        let mut messages = Conversation::new();

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts(
                    "[Background task reporting] 7f3a1c22 was canceled after 11s.".to_string(),
                    Vec::new(),
                )
                .expect("a prompt")
                .retaining(PromptRetention::Keep),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the provider is unreachable");

        assert!(
            messages
                .as_slice()
                .iter()
                .any(|message| format!("{message:?}").contains("was canceled")),
            "the outcome must still be in the conversation: {:?}",
            messages.as_slice()
        );
        let session_id = agent
            .session_id()
            .expect("the first turn created the session");
        let events = store.load_events(session_id).await.expect("load events");
        assert!(
            !Conversation::from_events(events).is_empty(),
            "and on disk, so a resume still carries it"
        );
    }

    /// A `Keep` prompt survives a failed turn whose *store* failed too.
    ///
    /// This is the arm the sibling above cannot reach: `pop_unsaved` runs only when the eager
    /// persist failed, so a healthy store never gets there, and popping would take a delivered
    /// background outcome out of the conversation as well as off disk, its row already stamped and
    /// never handed out again. `SQLITE_BUSY` with a second Meka on the store is the ordinary way
    /// in.
    ///
    /// The store is broken by dropping the table under a live connection, the same way
    /// `a_turn_whose_store_breaks_does_not_announce_every_memory_as_deleted` does it: a real
    /// failure on the real write path rather than a stub.
    #[tokio::test]
    async fn a_kept_prompt_survives_a_turn_whose_store_could_not_persist_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let (agent, store) = agent_at_for_test(unreachable_provider(1), &path).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();

        // Between creating the session and running the turn, so the session exists and only the
        // message write fails, which is exactly the state the arm is guarded on.
        rusqlite::Connection::open(&path)
            .expect("second connection")
            .execute_batch("DROP TABLE messages;")
            .expect("drop the table");

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts(
                    "[Background task reporting] 7f3a1c22 was canceled after 11s.".to_string(),
                    Vec::new(),
                )
                .expect("a prompt")
                .retaining(PromptRetention::Keep),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the provider is unreachable");

        assert!(
            messages
                .as_slice()
                .iter()
                .any(|message| format!("{message:?}").contains("was canceled")),
            "the outcome is the only copy there is, so a store that cannot hold it must not be a \
             reason to drop it as well: {:?}",
            messages.as_slice()
        );
    }

    /// Hide the store's `messages` table under a live connection, and put it back. The eager save
    /// fails while it is hidden; every write after the restore succeeds, which is the sequence a
    /// transient `SQLITE_BUSY` on the first write produces.
    /// Wait until the provider has been asked `rounds` times. A test that hides the table
    /// mid-turn keys on this rather than on a timer: every round's rows are on disk before the
    /// next round is asked for, and a timer reads a slow runner's first round as a later one.
    async fn provider_asked(provider: &MockProvider, rounds: usize) {
        while provider.streams().len() + provider.completions().len() < rounds {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    fn hide_messages_table(path: &std::path::Path, hidden: bool) {
        let statement = if hidden {
            "ALTER TABLE messages RENAME TO messages_hidden;"
        } else {
            "ALTER TABLE messages_hidden RENAME TO messages;"
        };
        rusqlite::Connection::open(path)
            .expect("second connection")
            .execute_batch(statement)
            .expect("rename the table");
    }

    /// The row order on disk after a turn whose prompt could not be saved eagerly and whose
    /// stream then died with text on screen: the prompt first, then the partial answer. A partial
    /// persisted ahead of the lazy prompt save would replay as an answer before its question, and
    /// a `Withdraw` turn's `pop_unsaved` would take it out of memory in the prompt's place.
    #[tokio::test]
    async fn a_partial_answer_never_lands_on_disk_ahead_of_its_prompt() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::Text {
                text: "the first half".to_string(),
            },
            MockEvent::FailStream {
                message: "connection reset".to_string(),
            },
        ]]));
        let (agent, store) =
            agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();

        hide_messages_table(&path, true);
        // Back once the round has been asked for: the eager prompt save has failed by then, and
        // the round's sleep holds the window open.
        let restore = tokio::spawn({
            let path = path.clone();
            let provider = Arc::clone(&provider);
            async move {
                provider_asked(&provider, 1).await;
                hide_messages_table(&path, false);
            }
        });

        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        restore.await.expect("the table was restored");
        assert!(
            matches!(outcome, Err(MekaError::StreamError(_))),
            "the failure is still reported: {outcome:?}"
        );

        let stored: Vec<String> = store
            .load_events(session_id)
            .await
            .expect("load")
            .into_iter()
            .filter_map(|event| match event {
                crate::conversation::Event::Append(message) => Some(message.text_content()),
                _ => None,
            })
            .collect();
        let prompt_at = stored
            .iter()
            .position(|text| text.contains("hello"))
            .expect("the prompt reached disk once the store recovered");
        let partial_at = stored
            .iter()
            .position(|text| text == "the first half")
            .expect("the partial answer reached disk");
        assert!(
            prompt_at < partial_at,
            "the prompt must precede its answer on disk: {stored:?}"
        );
        assert_eq!(
            messages.as_slice().len(),
            stored.len(),
            "memory and disk describe the same conversation: {:?} vs {stored:?}",
            messages.as_slice()
        );
    }

    /// A compaction that runs inside the turn persists the prompt with its tail, so it counts as
    /// the prompt's persist, or the lazy save on the 2xx writes a second copy after the boundary
    /// whenever the eager one had failed.
    #[tokio::test]
    async fn a_compaction_inside_the_turn_counts_as_the_prompts_persist() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider = Arc::new(MockProvider::from_rounds(vec![
            // The summarizer, slowed so the store is back before the rewrite is persisted.
            vec![MockEvent::Sleep { ms: 300 }, MockEvent::Text {
                text: "summary".to_string(),
            }],
            vec![MockEvent::Text {
                text: "the answer".to_string(),
            }],
        ]));
        let (mut agent, store) =
            agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
        agent.options.auto_compact = true;
        // Two prior messages of ~1000 estimated tokens each overrun 80% of this window, so the
        // proactive projection compacts before the first request.
        agent.set_context_window_for_test(2_000);
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();
        let body = "x".repeat(4_000);
        messages.append(Message::user(format!("earlier {body}")));
        messages.append(Message {
            role: Role::Assistant,
            content: vec![crate::conversation::ContentBlock::Text {
                text: format!("earlier answer {body}"),
                provider_fields: None,
            }],
            provider_fields: None,
        });

        hide_messages_table(&path, true);
        // Back once the round has been asked for: the eager prompt save has failed by then, and
        // the round's sleep holds the window open.
        let restore = tokio::spawn({
            let path = path.clone();
            let provider = Arc::clone(&provider);
            async move {
                provider_asked(&provider, 1).await;
                hide_messages_table(&path, false);
            }
        });

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("the prompt".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn succeeds once the store is back");
        restore.await.expect("the table was restored");

        let events = store.load_events(session_id).await.expect("load");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, crate::conversation::Event::CompactBoundary { .. })),
            "the proactive compaction ran: {events:?}"
        );
        let prompt_copies = events
            .iter()
            .filter(|event| matches!(
                event,
                crate::conversation::Event::Append(message)
                    if message.role == Role::User && message.text_content().contains("the prompt")
            ))
            .count();
        assert_eq!(
            prompt_copies, 1,
            "the prompt is on disk exactly once: {events:?}"
        );
        assert_eq!(
            Conversation::from_events(events).as_slice().len(),
            messages.as_slice().len(),
            "a replay of the store is the conversation in memory: {:?}",
            messages.as_slice()
        );
    }

    /// Every door of a whole read, driven through the loop: the read tool's gauge is the agent's
    /// own cells, so the usage the provider just reported is what the read is sized against; the
    /// dispatcher records the reply as sized; the spill pass leaves it inline; and the next
    /// measurement clears the reservation.
    async fn run_a_whole_read(
        entry: &str,
        usage_before_the_read: u64,
        usage_after: u64,
    ) -> (Agent, Store, Conversation, Uuid) {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Usage {
                    input_tokens: usage_before_the_read,
                },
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
            vec![
                MockEvent::Usage {
                    input_tokens: usage_after,
                },
                MockEvent::Text {
                    text: "done".to_string(),
                },
            ],
        ]));
        let (mut agent, store) = agent_with_registry_for_test(
            provider as Arc<dyn Provider>,
            crate::tools::ToolRegistry::new(),
        )
        .await;
        agent.options.auto_compact = true;
        agent.set_context_window_for_test(200_000);
        // The production registry over the agent's own cells, which is where the read tool's
        // gauge comes from.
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
            .save_scratchpad_entry(session_id, "big", entry)
            .await
            .expect("save");

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("read it".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn");
        (agent, store, messages, session_id)
    }

    fn the_read_reply(messages: &Conversation) -> String {
        messages
            .as_slice()
            .iter()
            .flat_map(|message| message.content.iter())
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == "call-1" => {
                    Some(ContentBlock::tool_result_text_content(content))
                }
                _ => None,
            })
            .expect("the read was answered")
    }

    #[tokio::test]
    async fn a_whole_read_of_a_spilled_output_reaches_the_model_intact() {
        // 10k of 200k used: 150k tokens of headroom, far more than the 100 KB asked for.
        let (_agent, store, messages, session_id) =
            run_a_whole_read(&"x".repeat(100_000), 10_000, 40_000).await;
        let reply = the_read_reply(&messages);
        assert!(
            reply.starts_with(&"x".repeat(100_000)),
            "the whole entry, not a preview: {}",
            &reply[..reply.len().min(200)]
        );
        assert!(reply.ends_with("(showing lines 1-1 of 1)"), "{reply}");
        let entries = store
            .list_scratchpad_entries(session_id)
            .await
            .expect("list");
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["big"],
            "the reply was not spilled into a second copy"
        );
    }

    #[tokio::test]
    async fn a_whole_read_is_cut_to_the_agents_own_gauge_and_a_measurement_clears_it() {
        // 120k of 200k used against a ceiling at 160k: 40k tokens of room, which under the bound
        // is 404 whole lines of 99 digits and four digits of the next, above the inline floor;
        // the cut moves back to the end of line 404.
        let entry = format!("{}\n", "7".repeat(99)).repeat(1000);
        let (agent, store, messages, session_id) = run_a_whole_read(&entry, 120_000, 160_000).await;
        let reply = the_read_reply(&messages);
        assert!(
            reply.ends_with(
                "(showing lines 1-404 of 1000, cut to what fits in the context window now; \
                 continue from line 405)"
            ),
            "{}",
            &reply[reply.len() - 200..]
        );
        assert_eq!(
            agent
                .cells()
                .context_reserved
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the round's measurement carries what was reserved, so the reservation is spent"
        );
        assert_eq!(
            agent
                .cells()
                .context_tokens
                .load(std::sync::atomic::Ordering::Relaxed),
            160_000
        );
        assert_eq!(
            store.load_context_tokens(session_id).await.expect("load"),
            Some(160_000),
            "the row carries the last measurement, for the resume that seeds from it"
        );
    }

    /// A round's own measurement is checked against the ceiling before the next request, so a
    /// tool loop overshoots the line by one round rather than by the whole loop. Each tool round
    /// reports its usage; where a compaction is expected to follow, the summarizer's `complete`
    /// call consumes a scripted round of its own, so the script carries one there.
    async fn run_a_tool_loop(
        occupancy_before_the_turn: Option<u64>,
        usages: &[(u64, bool)],
    ) -> (Arc<MockProvider>, Conversation) {
        use crate::provider::mock::MockStopReason;

        let mut rounds = Vec::new();
        // An occupancy past the ceiling compacts at the turn's start, before any round: the
        // summarizer's round comes first in the script.
        if occupancy_before_the_turn.is_some() {
            rounds.push(text_round("the summary before the loop"));
        }
        for (index, (usage, compaction_follows)) in usages.iter().enumerate() {
            rounds.push(vec![
                MockEvent::Usage {
                    input_tokens: *usage,
                },
                MockEvent::ToolUseStart {
                    id: format!("call-{index}"),
                    name: "does_not_exist".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ]);
            if *compaction_follows {
                rounds.push(text_round("the summary"));
            }
        }
        rounds.push(text_round("done"));
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let (agent, _store) =
            agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        if let Some(occupancy) = occupancy_before_the_turn {
            agent.cells().record_context_tokens(occupancy);
        }
        // Enough history for the split to have a head to summarize.
        let mut messages = Conversation::new();
        for round in 0..4 {
            messages.append(Message::user(format!("question {round}")));
            messages.append(Message::assistant_text(format!("answer {round}")));
        }
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        (provider, messages)
    }

    #[tokio::test]
    async fn a_round_past_the_ceiling_compacts_before_the_next_request() {
        // The ceiling is 160k of 200k. The summarizer takes the `text_round` after the second tool
        // round, and the model's next request answers "done".
        let (provider, _messages) =
            run_a_tool_loop(None, &[(100_000, false), (170_000, true)]).await;
        assert_eq!(
            provider.completions().len(),
            1,
            "the summarizer ran once, between the second round and the next request"
        );
        let requests = provider.streams();
        assert_eq!(
            requests.len(),
            3,
            "two tool rounds and the request after compaction"
        );
        assert!(
            requests[2].messages.len() < requests[1].messages.len(),
            "the request after the compaction carries less than the one before it"
        );
    }

    /// A compaction that leaves the context past the line, this turn's own rounds included, is not
    /// repeated every round; a measurement under the ceiling re-arms the check.
    #[tokio::test]
    async fn a_crossing_is_answered_once_until_a_measurement_reads_under_the_ceiling() {
        let (provider, _messages) = run_a_tool_loop(None, &[
            (100_000, false),
            (170_000, true),
            (175_000, false),
            (100_000, false),
            (170_000, true),
        ])
        .await;
        assert_eq!(
            provider.completions().len(),
            2,
            "170k compacts, 175k right after it does not, 100k re-arms, 170k compacts again"
        );
    }

    /// The two other compactions the loop can run inside a turn carry the request too: the
    /// agent's own `context_compact`, and the recovery from a rejected request. Each is a call site
    /// of its own, so each is checked, or a summary at one of them would read the task second-hand.
    #[tokio::test]
    async fn a_requested_compaction_inside_a_turn_quotes_the_request() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "context_compact".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("the summary"),
            text_round("done"),
        ]));
        let (mut agent, store) =
            agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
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
        let mut messages = Conversation::new();
        for round in 0..4 {
            messages.append(Message::user(format!("question {round}")));
            messages.append(Message::assistant_text(format!("answer {round}")));
        }
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts(
                    "finish the report in exactly two lines".to_string(),
                    Vec::new(),
                )
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(provider.completions().len(), 1, "the summarizer ran once");
        let summary = messages.as_slice()[0].wire_text();
        assert!(
            summary.contains("[The request this turn is answering, as the user wrote it]")
                && summary.contains("finish the report in exactly two lines"),
            "{summary}"
        );
    }

    #[tokio::test]
    async fn a_recovery_from_a_rejected_request_quotes_the_request() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Usage {
                    input_tokens: 100_000,
                },
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "does_not_exist".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            vec![MockEvent::FailContextOverflow {
                message: "prompt is too long: 250000 tokens > 200000 maximum".to_string(),
            }],
            text_round("the summary"),
            text_round("done"),
        ]));
        let (agent, _store) =
            agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let mut messages = Conversation::new();
        for round in 0..4 {
            messages.append(Message::user(format!("question {round}")));
            messages.append(Message::assistant_text(format!("answer {round}")));
        }
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts(
                    "finish the report in exactly two lines".to_string(),
                    Vec::new(),
                )
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the compacted retry succeeds");
        assert_eq!(
            provider.completions().len(),
            1,
            "the emergency summarizer ran once"
        );
        let summary = messages.as_slice()[0].wire_text();
        assert!(
            summary.contains("[The request this turn is answering, as the user wrote it]")
                && summary.contains("finish the report in exactly two lines"),
            "{summary}"
        );
    }

    /// A turn with no words, an image-only prompt or a delivery of background outcomes, has no
    /// request to quote, and must not leave the model an empty heading to puzzle over.
    #[tokio::test]
    async fn a_turn_without_words_quotes_no_request() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Usage {
                    input_tokens: 170_000,
                },
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "does_not_exist".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("the summary"),
            text_round("done"),
        ]));
        let (agent, _store) =
            agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let mut messages = Conversation::new();
        for round in 0..4 {
            messages.append(Message::user(format!("question {round}")));
            messages.append(Message::assistant_text(format!("answer {round}")));
        }
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts(String::new(), vec![
                    crate::image::ImageSource::Base64 {
                        media_type: "image/png".to_string(),
                        data: "aGVsbG8=".to_string(),
                    },
                ])
                .expect("an image is a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(provider.completions().len(), 1, "the round compacted");
        let summary = messages.as_slice()[0].wire_text();
        assert!(
            !summary.contains("[The request this turn is answering"),
            "{summary}"
        );
    }

    /// A compaction at the turn's start answers the crossing the first round is still in: the
    /// round's measurement over the ceiling must not buy a second pass against the same
    /// conversation.
    #[tokio::test]
    async fn a_compaction_before_the_loop_answers_the_first_crossing() {
        let (provider, _messages) = run_a_tool_loop(Some(170_000), &[(170_000, false)]).await;
        assert_eq!(
            provider.completions().len(),
            1,
            "the turn's start compacted; the first round, still over, must not"
        );
    }

    /// A tool round whose save fails still answers every `tool_use` in memory.
    ///
    /// The tools have run, so the only conversation that describes what happened is one that ends
    /// on their results; breaking out with the assistant's calls unanswered would leave the
    /// provider rejecting every later request until a `/rewind`. Disk may be one round behind; what
    /// it must never hold is half a round.
    #[tokio::test]
    async fn a_tool_round_whose_save_fails_still_answers_its_calls_in_memory() {
        use crate::provider::mock::MockStopReason;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Sleep { ms: 300 },
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "does_not_exist".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("carrying on"),
        ]));
        let (agent, store) =
            agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();

        // After the eager prompt save and before the round's own: the round is asked for once the
        // prompt is on disk, and its sleep holds the window open.
        let hide = tokio::spawn({
            let path = path.clone();
            let provider = Arc::clone(&provider);
            async move {
                provider_asked(&provider, 1).await;
                hide_messages_table(&path, true);
            }
        });
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the round's save fails");
        hide.await.expect("the table was hidden");

        let last = messages.as_slice().last().expect("the round is in memory");
        assert_eq!(last.role, Role::User, "{:?}", messages.as_slice());
        assert!(
            matches!(
                last.content.first(),
                Some(ContentBlock::ToolResult { tool_use_id, .. }) if tool_use_id == "call-1"
            ),
            "memory ends on the tool result, so every call is answered: {:?}",
            messages.as_slice()
        );

        hide_messages_table(&path, false);
        let stored = store.load_events(session_id).await.expect("load");
        assert!(
            !stored.iter().any(|event| matches!(
                event,
                crate::conversation::Event::Append(message)
                    if message.content.iter().any(|block| matches!(block, ContentBlock::ToolUse { .. }))
            )),
            "disk is one round behind, never half a round: {stored:?}"
        );
        let mut resumed = Conversation::from_events(stored);
        assert!(
            resumed.sanitize_orphans().is_empty(),
            "so a resume has nothing to drop"
        );

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("more".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the next turn is not refused for an unanswered tool call");
    }

    /// The turn after a save failed starts from what the store holds, as a resume would: the round
    /// memory kept and the store lacks is left out of what the model is sent, so every repair the
    /// turn records counts on one view.
    #[tokio::test]
    async fn the_turn_after_a_failed_save_starts_from_what_the_store_holds() {
        use crate::provider::mock::MockStopReason;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Sleep { ms: 300 },
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "does_not_exist".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("carrying on"),
        ]));
        let (agent, store) =
            agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();
        let hide = tokio::spawn({
            let path = path.clone();
            let provider = Arc::clone(&provider);
            async move {
                provider_asked(&provider, 1).await;
                hide_messages_table(&path, true);
            }
        });
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the round's save fails");
        hide.await.expect("the table was hidden");
        hide_messages_table(&path, false);
        assert!(agent.is_store_behind(), "the failed save is noted");

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("more".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the next turn runs");
        let sent = provider.streams().last().expect("asked").messages.clone();
        assert!(
            !sent.iter().any(|message| message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { .. }))),
            "the unsaved round is not sent: {sent:?}"
        );
        assert!(!agent.is_store_behind());
        let stored = store.load_view_events(session_id).await.expect("view");
        assert_eq!(
            messages.as_slice(),
            Conversation::from_events(stored).as_slice(),
            "memory is the store's view"
        );
    }

    /// A prompt whose turn produced nothing is withdrawn only once the withdrawal is saved: one the
    /// store could not take stays in memory as it stays in the store, and no client is told it
    /// went.
    #[tokio::test]
    async fn a_withdrawal_that_cannot_be_saved_leaves_the_prompt_where_it_was() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::Fail {
                message: "provider down".to_string(),
            },
        ]]));
        let (mut agent, store) =
            agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = frontend.clone();
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();
        // After the eager prompt save, so the withdrawal is the write that fails.
        let hide = tokio::spawn({
            let path = path.clone();
            let provider = Arc::clone(&provider);
            async move {
                provider_asked(&provider, 1).await;
                hide_messages_table(&path, true);
            }
        });
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt")
                    .retaining(PromptRetention::Withdraw),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the provider is down");
        hide.await.expect("the table was hidden");
        hide_messages_table(&path, false);

        assert_eq!(messages.len(), 1, "the prompt stays in memory");
        let stored = store.load_view_events(session_id).await.expect("view");
        assert_eq!(
            Conversation::from_events(stored).len(),
            1,
            "as it stays in the store"
        );
        assert!(
            !frontend
                .events()
                .iter()
                .any(|event| matches!(event, FrontendEvent::PromptWithdrawn)),
            "nobody is told it went"
        );
    }

    /// A repair the provider vindicated and the store failed to take, with the reply after it, is
    /// lost to the reload the next turn starts with, and the refused content comes back; a refusal
    /// of it is degraded again rather than failing every turn after.
    #[tokio::test]
    async fn a_refusal_of_what_a_reload_brought_back_is_degraded_again() {
        use crate::provider::mock::MockStopReason;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let refused = || {
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }]
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            refused(),
            vec![
                MockEvent::Sleep { ms: 300 },
                MockEvent::Text {
                    text: "ok".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            refused(),
            text_round("and now"),
        ]));
        let (agent, store) =
            agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();
        // Once the degraded retry is asked for, so the repair and the reply are the writes that
        // fail.
        let hide = tokio::spawn({
            let path = path.clone();
            let provider = Arc::clone(&provider);
            async move {
                provider_asked(&provider, 2).await;
                hide_messages_table(&path, true);
            }
        });
        let first = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        hide.await.expect("hidden");
        hide_messages_table(&path, false);
        let images_in = |sent: &[crate::conversation::Message]| {
            sent.iter()
                .flat_map(|message| &message.content)
                .filter(|block| matches!(block, ContentBlock::Image { .. }))
                .count()
        };
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("and now?".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .unwrap_or_else(|error| panic!("the next turn runs (the first: {first:?}): {error}"));
        let sent = provider.streams().last().expect("asked").messages.clone();
        assert_eq!(
            images_in(&sent),
            0,
            "the retry that answered sent it degraded"
        );
    }

    /// The reload a door outside any turn makes, as the background poller's, leaves the next turn
    /// as able to degrade what came back as a reload of its own would.
    #[tokio::test]
    async fn a_reload_outside_a_turn_still_lets_the_next_turn_degrade_what_came_back() {
        use crate::provider::mock::MockStopReason;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let refused = || {
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }]
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            refused(),
            vec![
                MockEvent::Sleep { ms: 300 },
                MockEvent::Text {
                    text: "ok".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            refused(),
            text_round("and now"),
        ]));
        let (agent, store) =
            agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();
        let hide = tokio::spawn({
            let path = path.clone();
            let provider = Arc::clone(&provider);
            async move {
                provider_asked(&provider, 2).await;
                hide_messages_table(&path, true);
            }
        });
        let first = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        hide.await.expect("hidden");
        hide_messages_table(&path, false);
        assert!(
            agent
                .match_the_store_after_a_failed_save(session_id, &mut messages)
                .await
                .expect("read"),
            "the door reloads"
        );
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("and now?".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .unwrap_or_else(|error| panic!("the next turn runs (the first: {first:?}): {error}"));
    }

    /// A degrade after a reload reaches what the reload brought back and nothing the provider had
    /// accepted before it: an image an earlier turn sent survives a repair aimed at a later one's.
    #[tokio::test]
    async fn a_degrade_after_a_reload_spares_what_was_accepted_before_it() {
        use crate::provider::mock::MockStopReason;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let refused = || {
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }]
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("seen"),
            refused(),
            vec![
                MockEvent::Sleep { ms: 300 },
                MockEvent::Text {
                    text: "ok".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            refused(),
            text_round("and now"),
        ]));
        let (agent, store) =
            agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();
        let images_in = |sent: &[crate::conversation::Message]| {
            sent.iter()
                .flat_map(|message| &message.content)
                .filter(|block| matches!(block, ContentBlock::Image { .. }))
                .count()
        };
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("an accepted picture".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("accepted");
        let hide = tokio::spawn({
            let path = path.clone();
            let provider = Arc::clone(&provider);
            async move {
                provider_asked(&provider, 3).await;
                hide_messages_table(&path, true);
            }
        });
        let second = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        hide.await.expect("hidden");
        hide_messages_table(&path, false);
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("and now?".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .unwrap_or_else(|error| {
                panic!("the third turn runs (the second: {second:?}): {error}")
            });
        let stored = store.load_conversation(session_id).await.expect("load");
        assert_eq!(
            images_in(stored.as_slice()),
            1,
            "the first turn's accepted image survives a repair aimed at the second turn's"
        );
        assert_eq!(images_in(messages.as_slice()), 1, "in memory as well");
    }

    /// The thinking-only nudge moves memory only once its pair is on disk: appended first, a save
    /// that then fails leaves the reasoning in the conversation with nothing behind it in the
    /// store.
    #[tokio::test]
    async fn a_nudge_whose_save_fails_leaves_memory_untouched() {
        use crate::provider::mock::MockStopReason;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::ThinkingDelta {
                text: "weighing the options".to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let (agent, store) =
            agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();

        // After the eager prompt save and before the round's own, as above.
        let hide = tokio::spawn({
            let path = path.clone();
            let provider = Arc::clone(&provider);
            async move {
                provider_asked(&provider, 1).await;
                hide_messages_table(&path, true);
            }
        });
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the nudge's save fails");
        hide.await.expect("the table was hidden");

        assert_eq!(
            messages.as_slice().len(),
            1,
            "the prompt alone: neither the reasoning nor the nudge reached the store, so neither \
             may be in memory: {:?}",
            messages.as_slice()
        );
    }

    /// The checklist nudge is saved with the reply it answers as one unit, and a save that fails
    /// ends the turn with neither in memory: appended first, the reply would sit in the
    /// conversation with nothing behind it in the store.
    #[tokio::test]
    async fn a_checklist_nudge_whose_save_fails_leaves_memory_untouched() {
        use crate::provider::mock::MockStopReason;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider = Arc::new(MockProvider::from_rounds(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["write the tests"]}),
            ),
            vec![
                MockEvent::Sleep { ms: 300 },
                MockEvent::Text {
                    text: "I have planned it.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, store) =
            agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        register_checklist_tools(&agent, &store);
        let mut messages = Conversation::new();

        let hide = tokio::spawn({
            let path = path.clone();
            let provider = Arc::clone(&provider);
            async move {
                // Inside the pause of the reply that would be nudged: once the reply's round has
                // been asked for, the add's round is on disk, and the reply and the nudge are not
                // until the pause ends.
                provider_asked(&provider, 2).await;
                hide_messages_table(&path, true);
            }
        });
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("plan and do it".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the nudge's save fails");
        hide.await.expect("the table was hidden");

        assert_eq!(
            messages.as_slice().len(),
            3,
            "the prompt and the add's round alone: neither the reply nor the nudge reached the \
             store, so neither may be in memory: {:?}",
            messages.as_slice()
        );
        assert_eq!(nudges_in(&messages), 0);
    }

    /// An interrupted round still records what the request budget redacted: a redaction is a fact
    /// about the request the provider accepted, not about how the round ended, and dropping it
    /// with the round makes every later request redact the same image again.
    #[tokio::test]
    async fn an_interrupted_round_still_records_its_redaction() {
        use crate::{
            conversation::{Event, RedactedImage},
            provider::mock::MockStopReason,
        };

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Redaction {
                    images: 1,
                    bytes: 4,
                    // The request is [user(image), assistant, user(prompt)]: the image sits
                    // three from the end, second block of its message.
                    positions: vec![RedactedImage {
                        from_end: 3,
                        block: 1,
                        item: None,
                    }],
                },
                // Stalled rather than slept: a stop cuts a slept reply short, and this one has
                // to arrive, redaction and all, for there to be anything to record.
                MockEvent::Stall { ms: 300 },
                MockEvent::Text {
                    text: "half".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("again"),
        ]));
        let (mut agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        // Blocking, so the mock records the messages behind each request in `completions`, and so
        // the stop lands between the provider's answer and the round's own bookkeeping.
        agent.options.streaming = false;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("session");
        agent.cells().session_id.set(session_id);
        for event in [
            Event::Append(Message::user_with_images("look", vec![image_source()])),
            Event::Append(Message::assistant_text("seen")),
        ] {
            store
                .save_event(session_id, &event, None)
                .await
                .expect("seed the conversation");
        }
        let mut events = store.load_events(session_id).await.expect("load");
        store.inline_blobs(&mut events).await.expect("inline");
        let mut messages = Conversation::from_events(events);

        let cancellation = crate::agent::TurnCancellation::new();
        let stop = tokio::spawn({
            let cancellation = cancellation.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                cancellation.cancel(CancelReason::Client);
            }
        });
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                cancellation,
            )
            .await;
        stop.await.expect("the stop landed");
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "the round was interrupted: {outcome:?}"
        );

        let stored = store.load_events(session_id).await.expect("load again");
        assert!(
            stored
                .iter()
                .any(|event| matches!(event, Event::Redact { images } if images.len() == 1)),
            "the redaction is on disk although the round was interrupted: {stored:?}"
        );

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("more".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the next turn completes");
        let sent = provider.completions();
        assert_eq!(sent.len(), 2, "one request per turn");
        assert!(
            matches!(
                &sent[1][0].content[1],
                ContentBlock::HarnessNote { note } if note == crate::conversation::BUDGET_REDACTION_NOTE
            ),
            "the next request carries the placeholder, not the image: {:?}",
            sent[1][0].content
        );
    }

    /// A whole reply is silent until the provider has finished it, and a stop must not wait that
    /// out. The mock's slept reply stands in for one still being generated.
    #[tokio::test]
    async fn an_interrupt_drops_a_whole_reply_still_being_generated() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Sleep { ms: 3000 },
            MockEvent::Text {
                text: "never delivered".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let (mut agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        agent.options.streaming = false;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();

        let cancellation = crate::agent::TurnCancellation::new();
        let stop = tokio::spawn({
            let cancellation = cancellation.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                cancellation.cancel(CancelReason::Client);
            }
        });
        let started = std::time::Instant::now();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                cancellation,
            )
            .await;
        stop.await.expect("the stop landed");
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "the turn was interrupted: {outcome:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "the stop must drop the reply, not wait for it: {:?}",
            started.elapsed()
        );
    }

    /// `meka serve` cancels its shutdown token before draining, and an inbox turn's token is a
    /// child of it, so a fire read during a shutdown is interrupted with its prompt already on
    /// disk, and its item is then offered again, so the identical prompt arrives again on the next
    /// run. Keeping it would guarantee a duplicate, which is why interruption withdraws too.
    #[tokio::test]
    async fn a_fire_interrupted_before_it_began_withdraws_its_prompt() {
        let (agent, _store) = agent_for_test(unreachable_provider(1)).await;
        let mut messages = Conversation::new();
        let canceled = crate::agent::TurnCancellation::new();
        canceled.cancel(CancelReason::Client);

        let error = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts(
                    "[Schedule 7f3a1b2c fired] check the news".to_string(),
                    Vec::new(),
                )
                .expect("a prompt")
                .retaining(PromptRetention::Withdraw),
                canceled,
            )
            .await
            .expect_err("a canceled token stops the turn before the provider is reached");
        assert!(matches!(error, crate::error::MekaError::Interrupted));
        assert!(
            messages.is_empty(),
            "the item comes back, so the prompt must not linger: {:?}",
            messages.as_slice()
        );
    }

    /// The announcement of a change rides the prompt of the first turn to see it, and the snapshot
    /// advances as if the model had been told. Withdrawing that prompt takes the only copy of the
    /// announcement with it, so the snapshot has to go back too, or the next turn believes the
    /// change was delivered and never mentions it.
    #[tokio::test]
    async fn a_withdrawn_prompt_gives_its_announcement_back_to_the_next_turn() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Store::open(
            &temp.path().join("meka.db"),
            &Default::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("open");
        let memories = store.memory_store(true, crate::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(MemoryReadFixture))
            .expect("register memory_read");
        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("first"),
            vec![MockEvent::Fail {
                message: "error sending request: connection refused".to_string(),
            }],
            text_round("third"),
        ]));
        let (mut agent, _unused) =
            agent_with_registry_for_test(provider as Arc<dyn Provider>, registry).await;
        agent.store = store.clone();
        agent.memories = memories.clone();
        agent.options.system_prompt_override = None;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("first".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("first turn");

        memories
            .write(crate::store::memory::WriteRequest {
                name: "deploy-policy".to_string(),
                description: Some("Never deploy on Fridays".to_string()),
                tags: None,
                body: None,
                priority: Some(3),
                ..crate::store::memory::WriteRequest::default()
            })
            .await
            .expect("write");

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("doomed".to_string(), Vec::new())
                    .expect("a prompt")
                    .retaining(PromptRetention::Withdraw),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the provider is unreachable");
        assert!(
            !messages
                .as_slice()
                .iter()
                .any(|message| message.wire_text().contains("deploy-policy")),
            "the premise: the withdrawn prompt took the announcement with it"
        );

        let before = messages.len();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("third".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("third turn");
        let third: String = messages.as_slice()[before..]
            .iter()
            .map(|message| message.wire_text())
            .collect();
        assert!(
            third.contains("deploy-policy"),
            "the change was never delivered, so the next turn has to say it: {third}"
        );
    }

    /// The withdrawal is announced where it happens, so a host can tell a client whether the
    /// conversation still holds the prompt it sent. A kept prompt announces nothing: keeping is
    /// the absence of the act, and the host reads it as such.
    #[tokio::test]
    async fn a_withdrawal_is_announced_once_and_a_kept_prompt_not_at_all() {
        let (agent, frontend) = agent_recording_for_test(unreachable_provider(2)).await;
        let announced = |frontend: &crate::frontend::testing::RecordingFrontend| {
            frontend
                .events()
                .iter()
                .filter(|event| matches!(event, crate::frontend::FrontendEvent::PromptWithdrawn))
                .count()
        };
        let mut messages = Conversation::new();

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("kept".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the provider is unreachable");
        assert_eq!(
            announced(&frontend),
            0,
            "a kept prompt is not announced as withdrawn: {:?}",
            frontend.events()
        );

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("withdrawn".to_string(), Vec::new())
                    .expect("a prompt")
                    .retaining(PromptRetention::Withdraw),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the provider is unreachable");
        assert_eq!(
            announced(&frontend),
            1,
            "the withdrawal is announced exactly once: {:?}",
            frontend.events()
        );
    }

    /// The mirror image, and the reason this is not simply `run_turn`'s behavior: a human can see
    /// the error and retype, so their prompt stays exactly where it was.
    #[tokio::test]
    async fn a_typed_prompt_survives_the_same_failure() {
        let (agent, _store) = agent_for_test(unreachable_provider(1)).await;
        let mut messages = Conversation::new();

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("check the news".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the provider is unreachable");

        assert_eq!(messages.len(), 1, "a typed prompt is never withdrawn");
    }

    /// A thinking-only reply is answered with a nudge, which is itself a plain `User` message
    /// carrying no tool result, so from the outside it looks exactly like a turn-opening prompt.
    /// If the retry then fails, withdrawal must not take the nudge: doing so leaves the prompt (the
    /// message the feature exists to remove) while retracting one Meka had just committed.
    #[tokio::test]
    async fn a_failure_after_a_thinking_only_nudge_withdraws_nothing() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            // A reply with a thinking block and no text: `run_turn` appends the nudge and retries.
            vec![
                MockEvent::ThinkingDelta {
                    text: "hmm".to_string(),
                },
                MockEvent::ThinkingComplete { opaque: None },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            vec![MockEvent::Fail {
                message: "error sending request: connection refused".to_string(),
            }],
        ]));
        let (agent, _store) = agent_for_test(provider).await;
        let mut messages = Conversation::new();

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts(
                    "[Schedule 7f3a1b2c fired] check the news".to_string(),
                    Vec::new(),
                )
                .expect("a prompt")
                .retaining(PromptRetention::Withdraw),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the retry fails");

        // Three messages went in (prompt, thinking-only assistant, nudge) and all three stay: the
        // turn moved past its prompt, so there is no longer a lone prompt to withdraw.
        assert_eq!(
            messages.len(),
            3,
            "nothing is retracted once the turn has moved on: {:?}",
            messages.as_slice()
        );
    }

    /// Withdrawal is only for a turn that produced nothing. One that failed after a tool round has
    /// real work behind it (a command that ran, a file that was written) and erasing the prompt
    /// would orphan the record of it.
    #[tokio::test]
    async fn a_fire_that_got_as_far_as_a_tool_call_keeps_everything() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call_1".to_string(),
                    name: "does_not_exist".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            vec![MockEvent::Fail {
                message: "error sending request: connection refused".to_string(),
            }],
        ]));
        let (agent, _store) = agent_for_test(provider).await;
        let mut messages = Conversation::new();

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts(
                    "[Schedule 7f3a1b2c fired] check the news".to_string(),
                    Vec::new(),
                )
                .expect("a prompt")
                .retaining(PromptRetention::Withdraw),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the second round fails");

        // Asserted on content, not on a message count: withdrawal drops exactly the last message,
        // and here that is the tool result, so a count-based check would still pass while the
        // record of what the tool returned had been erased out from under its `tool_use`.
        let blocks: Vec<_> = messages
            .as_slice()
            .iter()
            .flat_map(|message| message.content.iter())
            .collect();
        assert!(
            blocks.iter().any(|block| matches!(
                block,
                crate::conversation::ContentBlock::ToolUse { id, .. } if id == "call_1"
            )),
            "the call the model made is still on record: {:?}",
            messages.as_slice()
        );
        assert!(
            blocks.iter().any(|block| matches!(
                block,
                crate::conversation::ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "call_1"
            )),
            "and so is what it returned, so the pair is not orphaned: {:?}",
            messages.as_slice()
        );
    }

    /// [`agent_for_test`] with a frontend that records what the turn emitted.
    async fn agent_recording_for_test(
        provider: Arc<dyn Provider>,
    ) -> (Agent, Arc<crate::frontend::testing::RecordingFrontend>) {
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        let (mut agent, _store) =
            agent_with_registry_for_test(provider, crate::tools::ToolRegistry::new()).await;
        agent.cells.frontend = frontend.clone();
        (agent, frontend)
    }

    /// A round that only reasoned is nudged for an answer, and on the blocking path the reasoning
    /// the streaming path shows as it arrives has to be shown before that nudge's `continue`.
    #[tokio::test]
    async fn a_thinking_only_round_shows_its_thinking_without_streaming() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ThinkingDelta {
                    text: "weighing the options".to_string(),
                },
                MockEvent::ThinkingComplete { opaque: None },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            vec![MockEvent::Text {
                text: "the answer".to_string(),
            }],
        ]));
        let (mut agent, frontend) =
            agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        agent.options.streaming = false;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let events = frontend.events();
        assert!(
            events.iter().any(|event| matches!(
                event,
                FrontendEvent::ThinkingBlock { content } if content == "weighing the options"
            )),
            "the thinking-only round's reasoning reaches the frontend: {events:?}"
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                FrontendEvent::AssistantTextDelta(text) if text == "the answer"
            )),
            "and the nudged answer follows: {events:?}"
        );
    }

    /// `--no-stream` must still show the answer.
    ///
    /// Every frontend renders assistant text from `AssistantTextDelta`, and the blocking path
    /// produces the whole message at once with no event channel to put one on. Nothing else carries
    /// the text: `TurnFinished` is a signal, and the message goes straight into the conversation
    /// log. So a turn that works perfectly prints nothing at all.
    #[tokio::test]
    async fn a_turn_that_does_not_stream_still_shows_what_the_model_said() {
        use crate::provider::mock::{MockEvent, MockProvider};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![MockEvent::Text {
            text: "the answer".to_string(),
        }]]));
        let (mut agent, frontend) =
            agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        agent.options.streaming = false;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let events = frontend.events();
        let shown: String = events
            .iter()
            .filter_map(|event| match event {
                FrontendEvent::AssistantTextDelta(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            shown, "the answer",
            "nothing reached the frontend: {events:?}"
        );
    }

    /// A compaction a turn start attempted and failed is not attempted again by the projection
    /// check behind it: the second would fail the same way, at the same cost.
    #[tokio::test]
    async fn a_failed_turn_start_compaction_is_not_tried_twice() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::Fail {
                message: "the summarizer failed".to_string(),
            }],
            vec![
                MockEvent::Text {
                    text: "ok".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (mut agent, _store) = agent_that_compacts_for_test(handle).await;
        let occupancy = Arc::new(std::sync::atomic::AtomicU64::new(0));
        agent.set_context_tokens_for_test(Arc::clone(&occupancy));
        let threshold = agent.auto_compact_ceiling().expect("auto-compaction is on");
        occupancy.store(threshold + 1, std::sync::atomic::Ordering::Relaxed);

        // Long enough that the projection check, estimated from the text, is over the line too.
        let mut messages = Conversation::new();
        for index in 0..4 {
            messages.append(Message::user(format!(
                "question {index} {}",
                "x".repeat(200_000)
            )));
            messages.append(Message::assistant_text(format!("answer {index}")));
        }
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("next".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(
            provider.completions().len(),
            1,
            "the failed compaction was tried again"
        );
    }

    /// The reactive check fires *above* the ceiling, not at it, and never on one message.
    ///
    /// [`Agent::auto_compact_ceiling`] pins the number; this pins the comparisons that read it,
    /// which the tests that force compaction never approach. `>=` is the interesting one: it would
    /// compact a session sitting exactly on 80%, and since a compaction resets occupancy well below
    /// the line it would not loop, just fire one turn early, forever, invisibly.
    #[tokio::test]
    async fn the_reactive_compaction_fires_above_the_ceiling_and_not_at_it() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let round = || {
            vec![
                MockEvent::Text {
                    text: "ok".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ]
        };
        // Turn one's stream, then the summarizer turn two triggers, then turn two's own stream.
        let provider = Arc::new(MockProvider::from_rounds(vec![round(), round(), round()]));
        let handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (mut agent, _manager) = agent_that_compacts_for_test(handle).await;

        let occupancy = Arc::new(std::sync::atomic::AtomicU64::new(0));
        agent.set_context_tokens_for_test(Arc::clone(&occupancy));
        let threshold = agent
            .auto_compact_ceiling()
            .expect("the compacting harness enables auto-compaction");
        assert_eq!(threshold, 160_000, "80% of the harness's 200k window");

        // Long enough that the split has a head and a tail to work with.
        let mut messages = Conversation::new();
        for index in 0..4 {
            messages.append(Message::user(format!("question {index}")));
            messages.append(Message::assistant_text(format!("answer {index}")));
        }

        // Exactly on the line. `>` must not fire here; `>=` would.
        occupancy.store(threshold, std::sync::atomic::Ordering::Relaxed);
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("first".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(
            provider.completions().len(),
            0,
            "occupancy exactly at the ceiling must not compact: the check is `>`, not `>=`"
        );

        // One token over. The turn writes the counter itself, so re-arm it first.
        occupancy.store(threshold + 1, std::sync::atomic::Ordering::Relaxed);
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("second".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(
            provider.completions().len(),
            1,
            "one token over the ceiling must compact, or the window is never respected"
        );
    }

    /// A conversation with nothing to summarize is left alone however full it is.
    ///
    /// The `messages.len() > 1` half of the same guard. Relaxed to `>= 1` it would try to compact a
    /// single message, which is the one shape the splitter cannot produce a summary from.
    #[tokio::test]
    async fn a_single_message_conversation_is_never_auto_compacted() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Text {
                text: "ok".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (mut agent, _manager) = agent_that_compacts_for_test(handle).await;

        let occupancy = Arc::new(std::sync::atomic::AtomicU64::new(0));
        agent.set_context_tokens_for_test(Arc::clone(&occupancy));
        // Far over the line, so only the message count can be what holds compaction back.
        occupancy.store(10_000_000, std::sync::atomic::Ordering::Relaxed);

        let mut messages = Conversation::new();
        messages.append(Message::user("the only thing said so far".to_string()));

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("and now this".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        assert_eq!(
            provider.completions().len(),
            0,
            "a one-message conversation has no summary to make, whatever the occupancy says"
        );
    }

    /// `[session].turn_retention`, end to end: a turn in the model's view that ended before the
    /// window is compacted at the next turn's start with no tail kept, the sweep that follows
    /// takes it whole, and the context block the model then reads dates the record.
    #[tokio::test]
    async fn a_turn_past_the_retention_window_is_summarized_and_then_deleted() {
        use crate::{
            conversation::Event,
            provider::mock::{MockProvider, text_round},
            turn::{TurnEnding, TurnUsage},
        };

        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("the summary"),
            text_round("the answer"),
        ]));
        let (mut agent, store) =
            agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        agent.options.turn_retention = Some(std::time::Duration::from_secs(30 * 86_400));
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let old = Uuid::new_v4();
        let a_hundred_days_ago = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
        store
            .turn_store()
            .open_turn(
                session_id,
                old,
                crate::turn::TurnSource::Client,
                crate::permission::Permission::Read,
                &a_hundred_days_ago,
            )
            .await
            .expect("open");
        // Enough rounds, and long enough, that a compaction keeping its usual tail would leave
        // some of them standing: on this window the verbatim budget is sixteen thousand tokens,
        // and the splitter summarizes everything when fewer than four messages would be left to.
        for exchange in ["xylophone", "marmalade", "quince", "damson"] {
            let long = format!("{exchange} ").repeat(2_500);
            for event in [
                Event::Append(Message::user(&long)),
                Event::Append(Message::assistant_text(&long)),
            ] {
                store
                    .save_event(session_id, &event, Some(old))
                    .await
                    .expect("save");
            }
        }
        store
            .turn_store()
            .close_turn(
                old,
                &TurnEnding::succeeded(
                    crate::conversation::StopReason::EndTurn,
                    TurnUsage::default(),
                ),
            )
            .await
            .expect("close");
        store
            .run_sql_for_test(&format!(
                "UPDATE turns SET ended_at = '{a_hundred_days_ago}' WHERE id = '{old}'"
            ))
            .await;
        let mut messages =
            Conversation::from_events(store.load_view_events(session_id).await.expect("view"));

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        assert_eq!(
            provider.completions().len(),
            1,
            "the summarizer ran once, before the turn's own request"
        );
        let stored = store.load_events(session_id).await.expect("load");
        let rendered = format!("{stored:?}");
        for word in ["xylophone", "marmalade", "quince", "damson"] {
            assert!(!rendered.contains(word), "the old turn is gone: {rendered}");
        }
        assert!(
            matches!(stored.first(), Some(Event::CompactBoundary { .. })),
            "the summary heads what is left: {rendered}"
        );
        assert_eq!(
            stored.len(),
            3,
            "the boundary, this turn's prompt and its answer, with no tail kept: {rendered}"
        );
        assert!(
            rendered
                .contains("[Retention]\\nTurns older than 30 days are deleted; nothing before "),
            "the block the model read dates the record: {rendered}"
        );
        let turns = store
            .turn_store()
            .load_turns(session_id)
            .await
            .expect("turns");
        assert!(
            turns.iter().all(|turn| turn.id != old),
            "the record went with the rows: {turns:?}"
        );
    }

    /// The wiring, not the method: nothing else fails when the call in `run_turn` is deleted.
    /// What it guards is the failure the `[Memory]` section exists to prevent in its sharpest
    /// form: a store that cannot be read for one turn looks like a store that is empty, and the
    /// diff would announce every memory as deleted, by name, then re-announce them all as written
    /// on the next turn that succeeds.
    ///
    /// The store is broken by dropping the table under a live connection, which is a real error
    /// through the real path rather than a stubbed one.
    #[tokio::test]
    async fn a_turn_whose_store_breaks_does_not_announce_every_memory_as_deleted() {
        let temp = tempfile::tempdir().expect("tempdir");
        let store = Store::open(
            &temp.path().join("meka.db"),
            &Default::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("open");
        let memories = store.memory_store(true, crate::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
        memories
            .write(crate::store::memory::WriteRequest {
                name: "deploy-policy".to_string(),
                description: Some("Never deploy on Fridays".to_string()),
                tags: None,
                body: None,
                priority: Some(3),
                ..crate::store::memory::WriteRequest::default()
            })
            .await
            .expect("write");

        // The index only renders when something can open it, so the registry has to carry a tool by
        // that name. A fixture rather than the real one, which lives in a private module.
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(MemoryReadFixture))
            .expect("register memory_read");
        let provider = Arc::new(crate::provider::mock::MockProvider::from_rounds(vec![
            text_round("first"),
            text_round("second"),
        ]));
        let (mut agent, _unused) =
            agent_with_registry_for_test(provider as Arc<dyn Provider>, registry).await;
        agent.store = store.clone();
        agent.memories = memories.clone();

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("first".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("first turn");
        assert!(
            messages
                .as_slice()
                .iter()
                .any(|message| message.wire_text().contains("deploy-policy")),
            "the premise: the first turn told the model about the memory"
        );

        // Broken under the agent, between turns, through a second connection to the same file:
        // a real failure on the real read path rather than a stub that returns an error.
        rusqlite::Connection::open(temp.path().join("meka.db"))
            .expect("second connection")
            .execute_batch("DROP TABLE memories;")
            .expect("drop the table");
        assert!(
            memories
                .index(&crate::store::memory::MemoryView::All)
                .await
                .is_err(),
            "the premise: the store now fails to read"
        );

        let before = messages.len();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("second".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("second turn");

        let second: String = messages.as_slice()[before..]
            .iter()
            .map(|message| message.wire_text())
            .collect();
        assert!(
            !second.contains("Memories deleted"),
            "a store that cannot be read is not a store that is empty: {second}"
        );
        assert!(
            !second.contains("deploy-policy"),
            "and it says nothing about memory at all rather than restating a guess: {second}"
        );
    }

    /// Stands in for `memory_read` so the catalog reports the index as live. Only the name
    /// matters: `prompt::memory_index_is_live` asks whether anything can open a memory, not what.
    struct MemoryReadFixture;

    #[async_trait::async_trait]
    impl crate::tools::Tool for MemoryReadFixture {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "memory_read".to_string(),
                description: "Load one memory in full.".to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"name": {"type": "string", "description": "Memory name"}},
                    "required": ["name"]
                }),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            Ok(crate::tools::ToolOutput::text(String::new(), false))
        }
    }

    /// A streamed request reaches the provider still knowing which prompt it serves.
    ///
    /// `run_streaming_attempt` hands `provider.stream(...)` to `tokio::spawn`, and a task-local
    /// does not cross a spawn; the only visible effect of losing the attribution is on the wire,
    /// where `claude-subscription`'s billing header loses `cc_prompt_id` and `cc_prev_req`.
    /// Recording the attribution the mock provider saw is the only way to see it from a test.
    #[tokio::test]
    async fn a_streamed_request_knows_which_prompt_it_serves() {
        use crate::provider::mock::{MockEvent, MockProvider};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![MockEvent::Text {
            text: "ok".to_string(),
        }]]));
        let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (agent, _store) = agent_for_test(provider_handle).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        let requests = provider.streams();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].prompt_id.is_some(),
            "the spawned request lost the prompt it was serving"
        );
    }

    /// The first turn of a new session creates the session and then names it on every request,
    /// the first included.
    ///
    /// The attribution used to be built before the session existed, so a fresh session's whole
    /// first turn went out with no session id: on `chatgpt-subscription` that is a turn without
    /// the cache affinity, and a second turn keyed to a prefix the cache filed under nothing.
    #[tokio::test]
    async fn a_new_sessions_first_request_names_the_session_the_turn_created() {
        use crate::provider::mock::{MockEvent, MockProvider};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![MockEvent::Text {
            text: "ok".to_string(),
        }]]));
        let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (agent, _store) = agent_for_test(provider_handle).await;
        assert!(
            agent.session_id().is_none(),
            "the session must not exist yet"
        );

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        let created = agent.session_id().expect("the turn created the session");
        let requests = provider.streams();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].session_id,
            Some(created),
            "the first request must name the session the turn created"
        );
        assert_eq!(
            requests[0].root_session_id,
            Some(created),
            "and as the conversation it belongs to"
        );
    }

    /// An overflow the agent cannot compact away has to surface once, not loop.
    ///
    /// This is the guard, not the recovery: `agent_for_test` sets `auto_compact: false` and
    /// `context_window: 0`, so the match arm never fires here. The recovery itself is covered by
    /// `an_overflow_it_can_compact_away_is_compacted_and_retried_once`. What this proves is that
    /// the overflow keeps its own error type and is attempted exactly once; the recorded requests
    /// are the only way to see the second part.
    #[tokio::test]
    async fn an_overflow_it_cannot_compact_away_surfaces_instead_of_looping() {
        use crate::provider::mock::{MockEvent, MockProvider};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::FailContextOverflow {
                message: "prompt is too long: 250000 tokens > 200000 maximum".to_string(),
            },
        ]]));
        let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (agent, _store) = agent_for_test(provider_handle).await;

        let mut messages = Conversation::new();
        let error = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("summarize the log".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("an overflow nothing can shrink must reach the caller");
        assert!(
            matches!(error, MekaError::ContextOverflow(_)),
            "the overflow must keep its own type, not become a generic provider error: {error:?}"
        );

        // One attempt, not a retry storm. Recording the requests is the only way to see this: the
        // returned error is identical whether the loop ran once or a thousand times.
        let requests = provider.streams();
        assert_eq!(
            requests.len(),
            1,
            "a compaction that cannot help must not be retried"
        );

        // And the one attempt carried the turn Meka meant to send, which is what distinguishes
        // "the provider rejected a real request" from "Meka sent something malformed and the
        // overflow was incidental".
        let attempt = &requests[0];
        assert!(
            attempt
                .messages
                .iter()
                .any(|message| message.text_content().contains("summarize the log")),
            "the prompt must reach the provider: {:?}",
            attempt.messages
        );
        assert!(
            !attempt.system_prompt.is_empty(),
            "a turn always carries a system prompt"
        );
        assert_eq!(
            attempt
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec!["context_replace"],
            "this harness registers no tools of its own, so only compaction's plumbing is advertised"
        );
    }

    /// An agent on profile 'capped', whose window is 1,000,000 tokens and whose output cap is
    /// `cap`, over `provider`, compacting at 85 percent of the window when `auto_compact` holds.
    async fn agent_on_a_capped_profile(
        provider: Arc<dyn Provider>,
        cap: Option<u64>,
        auto_compact: bool,
    ) -> (Agent, Store) {
        let store = Store::for_test().await;
        let providers = Arc::new(crate::provider::ProviderRegistry::for_test_over(
            [("work".to_string(), crate::config::AccountConfig {
                backend: "openai-responses".to_string(),
                ..Default::default()
            })]
            .into_iter()
            .collect(),
            [("capped".to_string(), crate::config::ProfileConfig {
                account: "work".to_string(),
                model: Some("m".to_string()),
                context_window: Some(1_000_000),
                max_output_tokens: cap,
                ..Default::default()
            })]
            .into_iter()
            .collect(),
            store.token_store(),
        ));
        providers.install_scripted_for("capped", provider);
        let resolved = crate::provider::resolved_profile(&providers, "capped".to_string())
            .await
            .expect("the profile resolves");
        let mut agent = crate::agent::tests::build_test_agent_on(
            crate::session::SessionMaterials {
                providers,
                ..crate::session::SessionMaterials::for_test(store.clone())
            },
            resolved,
            Arc::new(crate::frontend::SilentFrontend),
            crate::tools::ToolRegistry::new(),
        );
        agent.options.auto_compact = auto_compact;
        agent.options.context_ceiling_percent = 85;
        (agent, store)
    }

    /// A round that measures `input_tokens` in context and calls a tool, so the turn asks again.
    fn a_round_measuring(input_tokens: u64) -> Vec<crate::provider::mock::MockEvent> {
        use crate::provider::mock::{MockEvent, MockStopReason};
        vec![
            MockEvent::Usage { input_tokens },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "does_not_exist".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]
    }

    /// A provider's rejection for length, as OpenRouter words one over the output cap.
    fn a_rejection_for_length() -> crate::provider::mock::MockEvent {
        crate::provider::mock::MockEvent::FailContextOverflow {
            message: "This endpoint's maximum context length is 1000000 tokens. However, you \
                      requested about 1100000 tokens (200000 of text input, 900000 in the output)."
                .to_string(),
        }
    }

    /// A rejection for length that the profile's output cap explains fails the turn naming the
    /// cap, and nothing is compacted for it: the conversation is under the ceiling, so a summary
    /// would destroy detail and the next stretch would be rejected the same way.
    #[tokio::test]
    async fn a_rejection_the_profile_s_output_cap_explains_fails_the_turn_without_compacting() {
        use crate::provider::mock::MockProvider;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            a_round_measuring(200_000),
            vec![a_rejection_for_length()],
            text_round("the summary"),
            text_round("done"),
        ]));
        let (agent, _store) = agent_on_a_capped_profile(
            Arc::clone(&provider) as Arc<dyn Provider>,
            Some(900_000),
            true,
        )
        .await;
        let mut messages = Conversation::new();
        let error = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("read the log".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the cap leaves the conversation no room");
        assert!(
            matches!(
                &error,
                MekaError::OutputCapTooLarge {
                    profile,
                    max_output_tokens: 900_000,
                    context_window: 1_000_000,
                    ..
                } if profile == "capped"
            ),
            "{error:?}"
        );
        assert!(provider.completions().is_empty(), "nothing was summarized");
        assert!(
            !messages
                .events()
                .iter()
                .any(|event| matches!(event, crate::conversation::Event::CompactBoundary { .. })),
            "the conversation was not compacted"
        );
    }

    /// Only a cap that explains the rejection takes the blame: none stated, one the conversation
    /// still fits beside, or a conversation past the ceiling leave it the conversation's.
    #[tokio::test]
    async fn a_rejection_for_length_is_the_cap_s_only_where_the_cap_explains_it() {
        use crate::provider::mock::MockProvider;

        for (cap, measured, blamed) in [
            (Some(900_000), 200_000, true),
            (None, 200_000, false),
            (Some(700_000), 200_000, false),
            (Some(900_000), 870_000, false),
        ] {
            let provider = Arc::new(MockProvider::from_rounds(vec![
                a_round_measuring(measured),
                vec![a_rejection_for_length()],
            ]));
            let (agent, _store) =
                agent_on_a_capped_profile(Arc::clone(&provider) as Arc<dyn Provider>, cap, false)
                    .await;
            let error = agent
                .run_turn(
                    &mut Conversation::new(),
                    crate::agent::TurnInput::from_parts("read the log".to_string(), Vec::new())
                        .expect("a prompt"),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect_err("the rejection ends the turn");
            assert_eq!(
                matches!(error, MekaError::OutputCapTooLarge { .. }),
                blamed,
                "cap {cap:?} beside {measured} measured: {error:?}"
            );
            assert_eq!(
                matches!(error, MekaError::ContextOverflow(_)),
                !blamed,
                "{error:?}"
            );
        }
    }

    /// A session with no measurement yet, such as one opened from an archive, is sized by what its
    /// request sent: the cap explains a rejection there too.
    #[tokio::test]
    async fn a_request_with_nothing_measured_is_sized_by_what_it_sent() {
        use crate::provider::mock::MockProvider;

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            a_rejection_for_length(),
        ]]));
        let (agent, _store) = agent_on_a_capped_profile(
            Arc::clone(&provider) as Arc<dyn Provider>,
            Some(900_000),
            false,
        )
        .await;
        let mut messages = Conversation::new();
        messages.append(Message::user("x".repeat(600_000)));
        messages.append(Message::assistant_text("read"));
        let error = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go on".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the cap leaves the conversation no room");
        assert!(
            matches!(error, MekaError::OutputCapTooLarge { .. }),
            "{error:?}"
        );
    }

    /// A compaction whose summary request is rejected for length the cap explains fails naming the
    /// cap too, whatever asked for it.
    #[tokio::test]
    async fn a_compaction_rejected_over_the_output_cap_names_the_cap() {
        use crate::provider::mock::MockProvider;

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            a_rejection_for_length(),
        ]]));
        let (mut agent, store) = agent_on_a_capped_profile(
            Arc::clone(&provider) as Arc<dyn Provider>,
            Some(900_000),
            true,
        )
        .await;
        agent.options.compact_checkpoint = false;
        agent.cells().session_id.set(
            store
                .create_session(None, "capped".to_string())
                .await
                .expect("create session"),
        );
        agent.cells().record_context_tokens(200_000);
        let mut messages = Conversation::new();
        for round in 0..4 {
            messages.append(Message::user(format!("question {round}")));
            messages.append(Message::assistant_text(format!("answer {round}")));
        }
        let error = agent
            .compact_session(
                &mut messages,
                crate::session::CompactRequest::new(crate::conversation::CompactionTrigger::Manual),
                CancellationToken::new(),
            )
            .await
            .expect_err("the summary request is rejected");
        assert!(
            matches!(error, MekaError::OutputCapTooLarge { .. }),
            "{error:?}"
        );
    }

    /// A notice is not model output, so it must not disable the turn's retry.
    ///
    /// `content_started` exists to stop a retry double-emitting what the user already saw. The
    /// Claude providers queue the image-redaction advisory *before* the request is sent, so a
    /// notice that set the flag would disable retry from the first event of every image-bearing
    /// turn: the next dropped connection would fail outright, having produced nothing, and the user
    /// would pay to re-send the images by hand.
    #[tokio::test]
    async fn a_notice_before_a_dropped_stream_does_not_disable_the_retry() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            // An advisory, then the connection drops with nothing user-visible emitted.
            vec![
                MockEvent::Notice {
                    message: "an image was too large and was downscaled".to_string(),
                },
                MockEvent::FailStream {
                    message: "connection reset".to_string(),
                },
            ],
            // The retry, which must happen.
            vec![
                MockEvent::Text {
                    text: "answered on the retry".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (agent, _store) = agent_for_test(provider_handle).await;

        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn must retry past a notice-then-drop, not fail");

        assert!(
            matches!(outcome, TurnOutcome {
                stop_reason: StopReason::EndTurn,
                ..
            }),
            "the retry must carry the turn to a normal end: {outcome:?}",
        );
        assert!(
            messages
                .iter()
                .any(|message| message.text_content().contains("answered on the retry")),
            "and the retry's answer is what lands in the conversation",
        );
    }

    /// A call the stream opened and the reply ended without finishing is refused for the
    /// arguments that never came and runs as the reply's other calls do: it is shown starting and
    /// answered, never dropped as a call nothing will run.
    #[tokio::test]
    async fn a_call_left_open_at_a_clean_end_is_shown_and_answered_not_dropped() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call_open".to_string(),
                    name: "checklist_read".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            vec![
                MockEvent::Text {
                    text: "done".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, frontend) =
            agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn ends");
        let about_the_call: Vec<&str> = frontend
            .events()
            .iter()
            .filter_map(|event| match event {
                FrontendEvent::ToolCallDropped { id, .. } if id == "call_open" => Some("dropped"),
                FrontendEvent::ToolCallStarted { id, unparsed, .. } if id == "call_open" => {
                    assert!(unparsed.is_some(), "refused for its arguments");
                    Some("started")
                }
                FrontendEvent::ToolCallCompleted { id, .. } if id == "call_open" => {
                    Some("completed")
                }
                _ => None,
            })
            .collect();
        assert_eq!(about_the_call, ["started", "completed"]);
    }

    /// A part Meka reads nothing from is kept, not shown, so it leaves the turn's retry in place:
    /// a stream that fails after one has put nothing on screen a retry would show twice.
    #[tokio::test]
    async fn an_unread_part_before_a_dropped_stream_does_not_disable_the_retry() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Unrecognized {
                    value: serde_json::json!({"type": "server_tool_use"}),
                },
                MockEvent::FailStream {
                    message: "connection reset".to_string(),
                },
            ],
            vec![
                MockEvent::Text {
                    text: "answered on the retry".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (agent, _store) = agent_for_test(provider_handle).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn retries past an unread part, not fail");
        assert!(
            messages
                .iter()
                .any(|message| message.text_content().contains("answered on the retry")),
            "the retry's answer lands in the conversation"
        );
    }

    /// A call a retried stream had begun and the retry did not bring again is dropped as one that
    /// never got past its arguments, while the call the retry brought runs and is not dropped.
    #[tokio::test]
    async fn a_call_a_retried_stream_did_not_bring_again_is_dropped_as_composing() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call_a".to_string(),
                    name: "checklist_read".to_string(),
                },
                MockEvent::FailRetryable {
                    message: "overloaded".to_string(),
                    retry_after_secs: Some(0),
                },
            ],
            vec![
                MockEvent::ToolUseStart {
                    id: "call_b".to_string(),
                    name: "checklist_read".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            vec![
                MockEvent::Text {
                    text: "done".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, frontend) =
            agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the retry carries the turn");

        let dropped: Vec<(String, bool)> = frontend
            .events()
            .into_iter()
            .filter_map(|event| match event {
                FrontendEvent::ToolCallDropped { id, started } => Some((id, started)),
                _ => None,
            })
            .collect();
        assert_eq!(dropped, [("call_a".to_string(), false)]);
        assert!(
            frontend.events().iter().any(
                |event| matches!(event, FrontendEvent::ToolCallCompleted { id, .. } if id == "call_b")
            ),
            "the call the retry brought runs"
        );
    }

    /// A retried attempt rebuilds the body and reports the same redaction again; the session
    /// counts it once and the user reads it once.
    #[tokio::test]
    async fn a_retried_attempt_reporting_the_same_redaction_is_counted_and_shown_once() {
        use crate::{
            conversation::RedactedImage,
            provider::mock::{MockEvent, MockProvider, MockStopReason},
        };

        let redaction = || MockEvent::Redaction {
            images: 1,
            bytes: 4,
            positions: vec![RedactedImage {
                from_end: 1,
                block: 1,
                item: None,
            }],
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![redaction(), MockEvent::FailRetryable {
                message: "overloaded".to_string(),
                retry_after_secs: Some(0),
            }],
            vec![
                redaction(),
                MockEvent::Text {
                    text: "done".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, frontend) =
            agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the retry carries the turn");

        let snapshot = agent.session_stats_snapshot();
        assert_eq!(snapshot.redactions, 1);
        assert_eq!(snapshot.redacted_images, 1);
        assert_eq!(snapshot.redacted_bytes, 4);
        let shown = frontend
            .events()
            .iter()
            .filter(|event| {
                matches!(event, FrontendEvent::Notice(notice) if notice.redaction.is_some())
            })
            .count();
        assert_eq!(shown, 1, "the same redaction is announced once");
    }

    /// A redaction is counted against the session the request belonged to, from the notice the
    /// provider sends, because the provider is cached per profile and serves every session on it.
    #[tokio::test]
    async fn a_redaction_notice_is_counted_on_the_sessions_stats() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Redaction {
                images: 2,
                bytes: 4_000_000,
                positions: Vec::new(),
            },
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (agent, _store) = agent_for_test(provider_handle).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn completes");

        let snapshot = agent.session_stats_snapshot();
        assert_eq!(snapshot.redactions, 1);
        assert_eq!(snapshot.redacted_images, 2);
        assert_eq!(snapshot.redacted_bytes, 4_000_000);
    }

    /// A turn's rounds report their usage as they complete, and a later round failing does not
    /// unspend them: the tokens are kept on the session, as compaction's are, without counting a
    /// turn that never finished.
    #[tokio::test]
    async fn a_failed_turn_keeps_the_usage_its_rounds_reported() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Usage { input_tokens: 1234 },
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "checklist_read".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            vec![MockEvent::Fail {
                message: "fixture failure after a paid round".to_string(),
            }],
        ]));
        let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (agent, store) = agent_for_test(provider_handle).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the second round fails the turn");

        let snapshot = agent.session_stats_snapshot();
        assert_eq!(
            snapshot.input_tokens, 1234,
            "the first round's spend is kept"
        );
        assert_eq!(
            snapshot.turns, 0,
            "without counting a turn that never finished"
        );
        let persisted = store
            .load_session_stats(agent.session_id().expect("a session"))
            .await
            .expect("the row's stats");
        assert_eq!(persisted.input_tokens, 1234, "and it reached the row");
    }

    /// What a turn stores: one user message of two blocks, the context Meka injected and the words
    /// as typed, in that order, so a reader of the row can take the words alone.
    #[tokio::test]
    async fn a_turn_stores_its_context_and_its_words_as_two_blocks() {
        use crate::{conversation::Event, provider::mock::MockProvider};

        let provider = Arc::new(MockProvider::from_rounds(vec![text_round("ok")]));
        let (agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("session");
        agent.cells().session_id.set(session_id);
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello there".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn completes");

        let events = store.load_events(session_id).await.expect("load");
        let Some(Event::Append(stored)) = events.first() else {
            panic!("the first event is the user turn: {events:?}");
        };
        assert_eq!(stored.content.len(), 2, "{stored:?}");
        assert!(
            matches!(
                &stored.content[0],
                ContentBlock::TurnContext { text } if text.contains("[Permission context]")
            ),
            "{stored:?}"
        );
        assert_eq!(stored.content[1], ContentBlock::Text {
            text: "hello there".to_string(),
            provider_fields: None,
        });
        assert_eq!(stored.text_content(), "hello there");
    }

    /// The summarizer's copy of a turn truncates the context block as it does a long prompt: the
    /// block is the larger of the two on most turns, and the summary needs no more of it.
    #[test]
    fn the_summarizer_truncates_the_context_block_too() {
        let mut content = vec![
            ContentBlock::TurnContext {
                text: "x".repeat(5_000),
            },
            ContentBlock::Text {
                text: "short".to_string(),
                provider_fields: None,
            },
        ];
        super::turn::strip_images_and_truncate(&mut content);
        let ContentBlock::TurnContext { text } = &content[0] else {
            panic!("the block keeps its type: {content:?}");
        };
        assert!(text.len() < 2_000, "{}", text.len());
        assert!(text.contains("truncated for compaction"));
        assert_eq!(content[1], ContentBlock::Text {
            text: "short".to_string(),
            provider_fields: None,
        });
    }

    /// A tool call's long arguments are cut for the summarizer as a long result is: a session that
    /// wrote large files overflows on them, and an emergency summary that sent them whole would
    /// overflow the same way.
    #[test]
    fn the_summarizer_truncates_a_tool_call_s_long_arguments() {
        let mut content = vec![ContentBlock::ToolUse {
            id: "call".to_string(),
            name: "file_write".to_string(),
            input: serde_json::json!({"path": "a.txt", "content": "x".repeat(50_000)}),
            unparsed: None,
            provider_fields: None,
        }];
        super::turn::strip_images_and_truncate(&mut content);
        let ContentBlock::ToolUse { input, .. } = &content[0] else {
            panic!("the block keeps its type: {content:?}");
        };
        assert_eq!(input["path"], "a.txt");
        let written = input["content"].as_str().expect("a string still");
        assert!(written.len() < 2_000, "{}", written.len());
        assert!(written.contains("truncated for compaction"));
    }

    /// A redaction the budget reports is recorded on the conversation, once: the image the
    /// provider redacted from the body is the placeholder in the view and on disk from then on, so
    /// the next request carries the placeholder rather than redacting the image all over again.
    #[tokio::test]
    async fn a_redaction_is_recorded_once_and_the_next_request_sends_the_placeholder() {
        use crate::{
            conversation::{Event, RedactedImage},
            provider::mock::{MockEvent, MockProvider, MockStopReason},
        };

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Redaction {
                    images: 1,
                    bytes: 4,
                    // The request the mock answers is [user(image), assistant, user(prompt)]: the
                    // image sits three from the end, second block of its message.
                    positions: vec![RedactedImage {
                        from_end: 3,
                        block: 1,
                        item: None,
                    }],
                },
                // A tool call the registry does not have, so the loop answers it with an error
                // and sends a second request inside the same turn.
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "nonexistent".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("noted"),
            text_round("again"),
        ]));
        let (mut agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        // Blocking, so the mock records the messages behind each request in `completions`.
        agent.options.streaming = false;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("session");
        agent.cells().session_id.set(session_id);
        for event in [
            Event::Append(Message::user_with_images("look", vec![image_source()])),
            Event::Append(Message::assistant_text("seen")),
        ] {
            store
                .save_event(session_id, &event, None)
                .await
                .expect("seed the conversation");
        }
        let mut events = store.load_events(session_id).await.expect("load");
        store.inline_blobs(&mut events).await.expect("inline");
        let mut messages = Conversation::from_events(events);

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn completes");

        let placeholder = |message: &Message| {
            matches!(
                &message.content[1],
                ContentBlock::HarnessNote { note } if note == crate::conversation::BUDGET_REDACTION_NOTE
            )
        };
        assert!(
            placeholder(&messages.as_slice()[0]),
            "the view carries the placeholder: {:?}",
            messages.as_slice()[0].content
        );
        let stored = store.load_events(session_id).await.expect("load again");
        assert!(
            stored
                .iter()
                .any(|event| matches!(event, Event::Redact { images } if images.len() == 1)),
            "the redaction is on disk as its own event: {stored:?}"
        );
        assert!(
            placeholder(&Conversation::from_events(stored).as_slice()[0]),
            "and a resume replays it into the same placeholder"
        );

        // Every later request is built from the recorded view, so nothing is left to redact: the
        // tool loop's second round inside the same turn, and the next turn.
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("more".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the second turn completes");
        let sent = provider.completions();
        assert_eq!(
            sent.len(),
            3,
            "two rounds in the first turn, one in the second"
        );
        assert!(
            placeholder(&sent[1][0]),
            "the same turn's next round carries the placeholder, not the image: {:?}",
            sent[1][0].content
        );
        assert!(
            placeholder(&sent[2][0]),
            "and so does the next turn: {:?}",
            sent[2][0].content
        );
    }

    /// The same count on the blocking path, where the advisory rides on the return rather than the
    /// stream: sub-agents and auto-compaction run this way.
    #[tokio::test]
    async fn a_redaction_reported_without_a_stream_is_counted_too() {
        use crate::provider::mock::{MockEvent, MockProvider};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::Redaction {
                images: 1,
                bytes: 2_000_000,
                positions: Vec::new(),
            },
            MockEvent::Text {
                text: "done".to_string(),
            },
        ]]));
        let (mut agent, _frontend) =
            agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        agent.options.streaming = false;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn completes");

        let snapshot = agent.session_stats_snapshot();
        assert_eq!(snapshot.redactions, 1);
        assert_eq!(snapshot.redacted_images, 1);
        assert_eq!(snapshot.redacted_bytes, 2_000_000);
    }

    /// The emergency arm, actually reached: an overflow the agent can compact away is compacted
    /// and the turn retried once. Its sibling above exercises the case where the guard
    /// short-circuits, since `agent_for_test`'s `auto_compact: false` and `context_window: 0`
    /// keep `recover_from_context_overflow` from being called there.
    #[tokio::test]
    async fn an_overflow_it_can_compact_away_is_compacted_and_retried_once() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            // The turn's first request: too large.
            vec![MockEvent::FailContextOverflow {
                message: "prompt is too long: 250000 tokens > 200000 maximum".to_string(),
            }],
            // The summarizer, which `CompactionTrigger::Emergency` always runs through `complete`.
            vec![
                MockEvent::Text {
                    text: "the log said everything was fine".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            // The retry, against the compacted conversation.
            vec![
                MockEvent::Text {
                    text: "done".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
        let (agent, _store) = agent_that_compacts_for_test(provider_handle).await;

        // Long enough to have something to compact: the split keeps everything as head below five
        // messages, so a shorter conversation has no summary to make and correctly surfaces.
        let mut messages = Conversation::new();
        for round in 0..4 {
            messages.append(Message::user(format!("question {round}")));
            messages.append(Message::assistant_text(format!("answer {round}")));
        }

        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("summarize the log".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the compacted retry must succeed");
        assert!(
            matches!(outcome, TurnOutcome {
                stop_reason: StopReason::EndTurn,
                ..
            }),
            "the retry must end the turn cleanly: {outcome:?}",
        );

        assert_eq!(
            provider.completions().len(),
            1,
            "the emergency summarizer must have run",
        );
        assert_eq!(
            provider.streams().len(),
            2,
            "the turn is attempted once, compacted, and attempted once more",
        );
        // The retry is the point: it must carry less than the request that overflowed.
        let requests = provider.streams();
        assert!(
            requests[1].messages.len() < requests[0].messages.len(),
            "the retry sent {} messages against the original's {}; compaction achieved nothing",
            requests[1].messages.len(),
            requests[0].messages.len(),
        );
    }

    /// A stop during an emergency compaction's summarizer call ends the call: the compaction is
    /// incidental to the work the stop ended, so its summary is neither waited out nor paid for,
    /// and the turn ends as stopped. The reply is held on a gate the test opens only once the turn
    /// has been polled after the stop, so a summary that arrived would be on the compaction's
    /// record.
    #[tokio::test]
    async fn a_stop_during_an_emergency_summary_ends_the_call_and_the_turn() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let gate = CancellationToken::new();
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::FailContextOverflow {
                message: "prompt is too long: 250000 tokens > 200000 maximum".to_string(),
            }],
            vec![
                MockEvent::Hold { gate: gate.clone() },
                MockEvent::Text {
                    text: "a summary nobody waits for".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, store) =
            agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let mut messages = Conversation::new();
        for round in 0..4 {
            messages.append(Message::user(format!("question {round}")));
            messages.append(Message::assistant_text(format!("answer {round}")));
        }

        let cancellation = crate::agent::TurnCancellation::new();
        let stop = async {
            while provider.completions().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            cancellation.cancel(CancelReason::Client);
            for _ in 0..4 {
                tokio::task::yield_now().await;
            }
            gate.cancel();
        };
        let (outcome, ()) = tokio::join!(
            agent.run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("summarize the log".to_string(), Vec::new())
                    .expect("a prompt"),
                cancellation.clone(),
            ),
            stop
        );
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "the turn ends as stopped: {outcome:?}"
        );
        let session_id = agent.session_id().expect("the turn's session");
        let stopped: Vec<crate::conversation::FailedCompaction> = store
            .load_events(session_id)
            .await
            .expect("events")
            .into_iter()
            .filter_map(|event| match event {
                crate::conversation::Event::CompactionFailed(failure) => Some(failure),
                _ => None,
            })
            .collect();
        assert_eq!(stopped.len(), 1, "the compaction ended: {stopped:?}");
        assert!(
            stopped[0].error.is_none() && stopped[0].summarizer.is_empty(),
            "stopped with no summary waited out: {stopped:?}"
        );
        assert_eq!(
            provider.streams().len(),
            1,
            "nothing is sent after the stop"
        );
    }

    /// A retryable failure on the first attempt costs a retry, not the turn.
    ///
    /// The mock hands back a [`MekaError::RetryableProvider`] directly, so nothing here reaches
    /// `provider_transport_error`; the classification is pinned by
    /// `error::tests::a_provider_call_that_never_answered_is_retryable` and the Anthropic messages
    /// test that reports an unreachable endpoint as retryable. This pins the loop: a failure typed
    /// this way is retried and leaves no trace in the conversation for a later turn to resend.
    #[tokio::test]
    async fn run_turn_retries_a_call_that_never_answered() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::FailRetryable {
                message: "HTTP request failed (body 2.0 MiB): connection reset".to_string(),
                retry_after_secs: None,
            }],
            vec![
                MockEvent::Text {
                    text: "Here is the chart.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, _store) = agent_for_test(provider.clone()).await;

        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("read the chart".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn survives a first attempt that got no response");
        assert_eq!(outcome, TurnOutcome::of(StopReason::EndTurn));
        assert_eq!(
            provider.streams().len(),
            2,
            "one attempt that failed and one that did not"
        );
        assert!(
            messages
                .iter()
                .flat_map(|message| message.content.iter())
                .any(
                    |block| matches!(block, ContentBlock::Text { text, .. } if text.contains("chart"))
                ),
            "the answer from the surviving attempt is what lands in the conversation"
        );
        assert!(
            !messages
                .iter()
                .any(|message| message.text_content().contains("connection reset")),
            "and the failure that was retried away leaves no trace to resend"
        );
    }

    /// The whole point of the feature: a rejection of content Meka just appended must not end the
    /// turn, and the repair must be persisted so a resume doesn't walk back into it.
    #[tokio::test]
    async fn run_turn_degrades_rejected_content_and_continues() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
            vec![
                MockEvent::Text {
                    text: "I could not see that image.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, store) = agent_for_test(provider).await;

        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn recovers instead of dying");
        assert_eq!(outcome, TurnOutcome::of(StopReason::EndTurn));

        // The image is gone from the live conversation, replaced by an explanation.
        let user = &messages.as_slice()[0];
        assert!(
            user.content
                .iter()
                .all(|block| !matches!(block, ContentBlock::Image { .. })),
            "the refused image must not survive in the conversation"
        );
        assert!(
            user.wire_text().contains("image/jpeg"),
            "carries the reason"
        );

        // And it is gone on disk too, or the next resume would re-poison the session.
        let session_id = agent.session_id().expect("session created");
        let reloaded =
            Conversation::from_events(store.load_events(session_id).await.expect("load events"));
        assert!(
            reloaded
                .iter()
                .flat_map(|message| message.content.iter())
                .all(|block| !matches!(block, ContentBlock::Image { .. })),
            "the repair must be persisted, not just applied in memory"
        );
    }

    /// A turn whose provider rejects the signature of a thinking block from an earlier turn, as
    /// Claude does once the conversation ahead of the block has changed, is retried without the
    /// conversation's Claude thinking, and the removal is persisted so a resume sends what was
    /// accepted. The degrade tiers, which reach only this turn's content, are not what answers it.
    #[tokio::test]
    async fn a_rejected_thinking_signature_is_answered_by_the_conversation_without_its_thinking() {
        use crate::{
            conversation::OpaqueReasoning,
            provider::mock::{MockEvent, MockProvider, MockStopReason},
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            thinking_round("the first reasoning", "the first answer"),
            vec![MockEvent::FailInvalidRequest {
                message: crate::error::THINKING_BINDING_REJECTION_FOR_TEST.to_string(),
            }],
            vec![
                MockEvent::Text {
                    text: "the second answer".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (mut agent, store) = agent_for_test(provider.clone()).await;
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = frontend.clone();
        let mut messages = Conversation::new();
        for prompt in ["first", "second"] {
            let outcome = agent
                .run_turn(
                    &mut messages,
                    crate::agent::TurnInput::from_parts(prompt.to_string(), Vec::new())
                        .expect("a prompt"),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect("the turn recovers instead of dying");
            assert_eq!(outcome, TurnOutcome::of(StopReason::EndTurn));
        }

        let streams = provider.streams();
        assert_eq!(
            streams.len(),
            3,
            "the turn, the rejected request, the retry"
        );
        assert!(carries_claude_thinking(&streams[1].messages));
        assert!(!carries_claude_thinking(&streams[2].messages));
        assert!(
            notices(&frontend).contains(&THINKING_RETRY_NOTICE.to_string()),
            "the retry says so: {:?}",
            notices(&frontend)
        );
        assert_eq!(
            streams[2].messages.last().map(Message::text_content),
            Some("second".to_string()),
            "the retry is the same turn"
        );

        let session_id = agent.session_id().expect("session created");
        let events = store.load_events(session_id).await.expect("load events");
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, crate::conversation::Event::Unsign))
                .count(),
            1,
            "recorded by reference, once: {events:?}"
        );
        let reloaded = Conversation::from_events(events);
        assert!(
            reloaded
                .as_slice()
                .last()
                .is_some_and(|reply| reply.text_content() == "the second answer"),
            "the reply after it"
        );
        assert!(!carries_claude_thinking(reloaded.as_slice()), "persisted");
        assert!(
            reloaded
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| matches!(
                    block,
                    ContentBlock::Thinking { parts, opaque: None, .. }
                        if crate::conversation::reasoning_text(parts) == "the first reasoning"
                )),
            "the reasoning stays readable"
        );
        assert!(
            !reloaded
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| matches!(block, ContentBlock::Thinking {
                    opaque: Some(OpaqueReasoning::Signed { .. }),
                    ..
                })),
            "no signature survives"
        );
    }

    /// A rejection of what a turn added, which the degrade tiers answer when nothing was switched.
    fn rejected() -> Vec<MockEvent> {
        vec![MockEvent::FailInvalidRequest {
            message: "Invalid 'input[1].content': array too long.".to_string(),
        }]
    }

    /// Run a turn on `messages` asking `words` with `images`.
    async fn ask(
        agent: &Agent,
        messages: &mut Conversation,
        words: &str,
        images: Vec<ImageSource>,
    ) -> Result<TurnOutcome> {
        agent
            .run_turn(
                messages,
                crate::agent::TurnInput::from_parts(words.to_string(), images).expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
    }

    /// Whether `frontend` was told how to go on after a switch from `previous`.
    fn told_to_switch_back(
        frontend: &crate::frontend::testing::RecordingFrontend,
        previous: &str,
    ) -> bool {
        notices(frontend).contains(&switch_rejected_notice(previous))
    }

    /// The first request after a switch carries a conversation another profile produced, so its
    /// rejection is the switcher's to handle: nothing of the turn is degraded, and the warning
    /// says how to go on. Without the switch, the same rejection degrades the turn's attachment.
    #[tokio::test]
    async fn a_rejection_right_after_a_switch_is_not_degraded_and_says_how_to_go_on() {
        for switched in [true, false] {
            let (agent, provider, _store, _session_id, frontend) = agent_with_session(vec![
                text_round("first answer"),
                rejected(),
                text_round("without the image"),
            ])
            .await;
            let mut messages = Conversation::new();
            ask(&agent, &mut messages, "first", Vec::new())
                .await
                .expect("the first turn");
            if switched {
                agent.set_provider(crate::provider::ResolvedProfile {
                    provider: provider.clone(),
                    profile: "other".to_string(),
                    context_window: 200_000,
                    vision: true,
                    max_output_tokens: None,
                });
            }
            let outcome = ask(&agent, &mut messages, "look", vec![image_source()]).await;
            assert_eq!(
                outcome.is_ok(),
                !switched,
                "switched {switched}: {outcome:?}"
            );
            assert_eq!(
                provider.streams().len(),
                if switched { 2 } else { 3 },
                "switched {switched}: a degraded retry only without the switch"
            );
            assert_eq!(
                told_to_switch_back(&frontend, "test-profile"),
                switched,
                "{:?}",
                notices(&frontend)
            );
        }
    }

    /// A compaction that kept no turn leaves nothing another profile produced in the context, so
    /// the first request after a switch that follows it is no switch: its rejection degrades the
    /// turn's attachment, and nothing is said of switching back.
    #[tokio::test]
    async fn a_switch_after_a_compaction_that_kept_no_turn_is_no_switch() {
        let (agent, provider, _store, _session_id, frontend) = agent_with_session(vec![
            text_round("first answer"),
            text_round("a summary"),
            rejected(),
            text_round("without the image"),
        ])
        .await;
        let mut messages = Conversation::new();
        ask(&agent, &mut messages, "first", Vec::new())
            .await
            .expect("the first turn");
        agent
            .compact_session(
                &mut messages,
                crate::session::CompactRequest::new(crate::conversation::CompactionTrigger::Manual),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect("the compaction");
        agent.set_provider(crate::provider::ResolvedProfile {
            provider: provider.clone(),
            profile: "other".to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        });
        ask(&agent, &mut messages, "look", vec![image_source()])
            .await
            .expect("the degraded retry answers");
        assert!(
            provider
                .streams()
                .last()
                .and_then(|request| request.messages.last())
                .is_some_and(|prompt| prompt
                    .content
                    .iter()
                    .all(|block| !matches!(block, ContentBlock::Image { .. }))),
            "the retry that answered went without the image"
        );
        assert!(
            !told_to_switch_back(&frontend, "test-profile"),
            "{:?}",
            notices(&frontend)
        );
    }

    /// A change of the profile's model is a switch too, within one process, where the model the
    /// provider names is known on both sides.
    #[tokio::test]
    async fn a_model_change_within_one_process_is_a_switch() {
        let (agent, _provider, _store, _session_id, frontend) = agent_with_session_over(
            MockProvider::from_rounds(vec![text_round("first answer")]).naming_model("model-a"),
        )
        .await;
        let mut messages = Conversation::new();
        ask(&agent, &mut messages, "first", Vec::new())
            .await
            .expect("the first turn");
        let changed = Arc::new(
            MockProvider::from_rounds(vec![rejected(), text_round("without the image")])
                .naming_model("model-b"),
        );
        agent.set_provider(crate::provider::ResolvedProfile {
            provider: changed.clone(),
            profile: "test-profile".to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        });
        ask(&agent, &mut messages, "look", vec![image_source()])
            .await
            .expect_err("rejected");
        assert_eq!(changed.streams().len(), 1, "no degraded retry");
        assert!(
            told_to_switch_back(&frontend, "test-profile"),
            "{:?}",
            notices(&frontend)
        );
    }

    /// An outage is no verdict on the conversation, so one that outlives its retries right after
    /// a switch takes the reprieve and then degrades, as it would without the switch.
    #[tokio::test(start_paused = true)]
    async fn an_outage_right_after_a_switch_takes_the_reprieve_then_degrades() {
        let (agent, _provider, _store, _session_id, frontend) =
            agent_with_session(vec![text_round("first answer")]).await;
        let mut messages = Conversation::new();
        ask(&agent, &mut messages, "first", Vec::new())
            .await
            .expect("the first turn");
        let mut rounds = one_spent_retry_sequence();
        rounds.extend(one_spent_retry_sequence());
        rounds.push(text_round("I could not see that image."));
        let other = Arc::new(MockProvider::from_rounds(rounds));
        agent.set_provider(crate::provider::ResolvedProfile {
            provider: other.clone(),
            profile: "other".to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        });
        ask(&agent, &mut messages, "look", vec![image_source()])
            .await
            .expect("degraded, not failed");
        let sent = other.streams();
        assert!(
            sent.last()
                .and_then(|request| request.messages.last())
                .is_some_and(|prompt| prompt
                    .content
                    .iter()
                    .all(|block| !matches!(block, ContentBlock::Image { .. }))),
            "the retry that answered went without the image"
        );
        assert!(
            !told_to_switch_back(&frontend, "test-profile"),
            "{:?}",
            notices(&frontend)
        );
    }

    /// A sub-agent's rejection after a switch fails its turn undegraded, and says nothing: the
    /// failure reaches its parent, on whose screen a notice to compact would compact the parent.
    #[tokio::test]
    async fn a_sub_agent_s_rejection_right_after_a_switch_says_nothing() {
        let (mut agent, provider, _store, _session_id, frontend) = agent_with_session(vec![
            text_round("first answer"),
            rejected(),
            text_round("without the image"),
        ])
        .await;
        agent.role = crate::agent::AgentRole::Worker(crate::agent::WorkerLineage {
            prompt_id: None,
            parent_agent_id: None,
            root_session_id: None,
        });
        let mut messages = Conversation::new();
        ask(&agent, &mut messages, "first", Vec::new())
            .await
            .expect("the first turn");
        agent.set_provider(crate::provider::ResolvedProfile {
            provider: provider.clone(),
            profile: "other".to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        });
        ask(&agent, &mut messages, "look", vec![image_source()])
            .await
            .expect_err("rejected");
        assert_eq!(provider.streams().len(), 2, "no degraded retry");
        assert!(
            !told_to_switch_back(&frontend, "test-profile"),
            "{:?}",
            notices(&frontend)
        );
    }

    /// A profile the stored replies name that is no longer configured, as a rename leaves its old
    /// name in the history, says nothing of what serves now: no switch is assumed, and the
    /// rejection degrades the turn's attachment.
    #[tokio::test]
    async fn a_reply_from_a_profile_no_longer_configured_is_no_switch() {
        let (agent, _provider, store, session_id, _frontend) =
            agent_with_session(vec![text_round("first answer")]).await;
        let mut messages = Conversation::new();
        ask(&agent, &mut messages, "first", Vec::new())
            .await
            .expect("the first turn");
        drop(agent);

        let provider = Arc::new(MockProvider::from_rounds(vec![
            rejected(),
            text_round("without the image"),
        ]));
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        let renamed = crate::agent::tests::build_test_agent_on(
            crate::session::SessionMaterials {
                providers: Arc::new(crate::provider::ProviderRegistry::for_test(
                    store.token_store(),
                    &["renamed"],
                )),
                ..crate::session::SessionMaterials::for_test(store.clone())
            },
            crate::provider::ResolvedProfile {
                provider: provider.clone(),
                profile: "renamed".to_string(),
                context_window: 200_000,
                vision: true,
                max_output_tokens: None,
            },
            frontend.clone(),
            crate::tools::ToolRegistry::new(),
        );
        renamed.cells().session_id.set(session_id);
        let mut messages =
            Conversation::from_events(store.load_events(session_id).await.expect("load events"));
        ask(&renamed, &mut messages, "look", vec![image_source()])
            .await
            .expect("the degraded retry answers");
        assert_eq!(provider.streams().len(), 2, "a degraded retry");
        assert!(
            !told_to_switch_back(&frontend, "test-profile"),
            "{:?}",
            notices(&frontend)
        );
    }

    /// A session resumed under another profile has its first request after the switch judged as
    /// one, though this process sent nothing before it: the stored replies say what served the
    /// conversation.
    #[tokio::test]
    async fn a_rejection_right_after_a_resume_under_another_profile_is_not_degraded() {
        let (agent, _provider, store, session_id, _frontend) =
            agent_with_session(vec![text_round("first answer")]).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("first".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the first turn");
        drop(agent);

        let provider = Arc::new(MockProvider::from_rounds(vec![rejected(), rejected()]));
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        let resumed = crate::agent::tests::build_test_agent_on(
            crate::session::SessionMaterials::for_test(store.clone()),
            crate::provider::ResolvedProfile {
                provider: provider.clone(),
                profile: "other".to_string(),
                context_window: 200_000,
                vision: true,
                max_output_tokens: None,
            },
            frontend.clone(),
            crate::tools::ToolRegistry::new(),
        );
        resumed.cells().session_id.set(session_id);
        let mut messages =
            Conversation::from_events(store.load_events(session_id).await.expect("load events"));
        resumed
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look".to_string(), vec![image_source()])
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("rejected");
        assert_eq!(provider.streams().len(), 1, "no degraded retry");
        assert!(
            told_to_switch_back(&frontend, "test-profile"),
            "{:?}",
            notices(&frontend)
        );
    }

    /// A removal the provider rejects too was not the fix: the thinking goes back as it was, the
    /// store keeps no trace of the attempt, and the turn is not retried a third time.
    #[tokio::test]
    async fn a_rejection_the_removal_does_not_answer_puts_the_thinking_back() {
        use crate::provider::mock::{MockEvent, MockProvider};
        let rejection = || {
            vec![MockEvent::FailInvalidRequest {
                message: crate::error::THINKING_BINDING_REJECTION_FOR_TEST.to_string(),
            }]
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            thinking_round("the first reasoning", "the first answer"),
            rejection(),
            rejection(),
        ]));
        let (agent, store) = agent_for_test(provider.clone()).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("first".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the first turn");
        let error = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("second".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("rejected twice");
        assert!(error.rejects_thinking_signature(), "{error}");
        assert_eq!(provider.streams().len(), 3, "one retry, not a loop");
        assert!(carries_claude_thinking(messages.as_slice()), "put back");

        let session_id = agent.session_id().expect("session created");
        let events = store.load_events(session_id).await.expect("load events");
        assert!(
            !events.iter().any(|event| matches!(
                event,
                crate::conversation::Event::Repair { .. } | crate::conversation::Event::Unsign
            )),
            "{events:?}"
        );
        assert!(carries_claude_thinking(
            Conversation::from_events(events).as_slice()
        ));
    }

    /// A round that thinks under a Claude signature and then answers.
    fn thinking_round(thinking: &str, answer: &str) -> Vec<crate::provider::mock::MockEvent> {
        use crate::provider::mock::{MockEvent, MockStopReason};
        vec![
            MockEvent::ThinkingDelta {
                text: thinking.to_string(),
            },
            MockEvent::ThinkingComplete {
                opaque: Some(crate::conversation::OpaqueReasoning::Signed {
                    signature: "sig".to_string(),
                }),
            },
            MockEvent::Text {
                text: answer.to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]
    }

    /// Whether any message carries thinking Claude would check when it is sent back.
    fn carries_claude_thinking(messages: &[Message]) -> bool {
        messages.iter().any(Message::carries_claude_thinking)
    }

    /// A stop that lands before the provider has answered has judged nothing. On the streaming
    /// path the send answers a stop with `Interrupted` ahead of any response, and treating that
    /// like a stop mid-stream would book the request as accepted and persist a repair the
    /// provider never saw: the refused image would leave the store for good on the strength of a
    /// keystroke.
    #[tokio::test]
    async fn a_stop_before_the_provider_answers_vindicates_nothing() {
        use crate::{
            conversation::Event,
            provider::mock::{MockEvent, MockProvider, MockStopReason},
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
            vec![
                MockEvent::Sleep { ms: 3000 },
                MockEvent::Text {
                    text: "never delivered".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (mut agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        agent.options.streaming = true;
        let mut messages = Conversation::new();
        let cancellation = crate::agent::TurnCancellation::new();
        let stop = tokio::spawn({
            let cancellation = cancellation.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                cancellation.cancel(CancelReason::Client);
            }
        });
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                cancellation,
            )
            .await;
        stop.await.expect("the stop landed");
        assert!(
            matches!(outcome, Err(MekaError::Interrupted)),
            "the retry was stopped: {outcome:?}"
        );
        // The repair was applied for the retry and undone when the retry was stopped unjudged:
        // the image is back in the live conversation and never left the store.
        let user = &messages.as_slice()[0];
        assert!(
            user.content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. })),
            "an unjudged repair is undone in memory: {:?}",
            user.content
        );
        let session_id = agent.session_id().expect("session created");
        let events = store.load_events(session_id).await.expect("load events");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::Repair { .. })),
            "a repair the provider never saw must not be persisted: {events:?}"
        );
    }

    /// One failed round, as the mock's script sees it: a `500` shaped like the incident.
    ///
    /// `retry_after_secs: Some(0)` is honored verbatim by `backoff_delay`, so a test using this
    /// spends no wall clock proving something about classification.
    fn failed_with_a_five_hundred() -> Vec<crate::provider::mock::MockEvent> {
        vec![crate::provider::mock::MockEvent::FailRetryable {
            message: "API returned status 500 Internal Server Error: {\"error\":\"An exception \
                      occurred while loading IMAGE data at index 21\"}"
                .to_string(),
            retry_after_secs: Some(0),
        }]
    }

    /// Every request one `run_streaming` call makes before it gives up.
    ///
    /// Derived, not written out, so raising [`crate::provider::retry::MAX_PROVIDER_RETRIES`]
    /// lengthens the scripts below rather than silently making them assert the ordinary retry path
    /// instead.
    fn one_spent_retry_sequence() -> Vec<Vec<crate::provider::mock::MockEvent>> {
        (0..=crate::provider::retry::MAX_PROVIDER_RETRIES)
            .map(|_| failed_with_a_five_hundred())
            .collect()
    }

    /// The incident the [`MekaError::RetryableProvider`] arm exists for.
    ///
    /// A gateway that answers `500` because its own image decoder threw is indistinguishable, from
    /// here, from one that is overloaded. So the retry is honored first and in full, and then the
    /// outage reprieve re-sends the body unchanged one more time; this is what happens once *that*
    /// has been refused too. The alternative to degrading is not "wait longer", it is failing the
    /// turn with that body committed, which fails every later turn in the session the same way.
    ///
    /// Paused time, because the reprieve is eight seconds of deliberate waiting and this test is
    /// about what happens after it, not about how long it is.
    #[tokio::test(start_paused = true)]
    async fn a_five_hundred_outliving_its_retries_degrades_rather_than_stranding_the_session() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        // Two sequences: the original request, then the reprieve's re-send of the same body. Only
        // once both have failed does the turn conclude the content is the problem.
        let mut rounds = one_spent_retry_sequence();
        rounds.extend(one_spent_retry_sequence());
        rounds.push(vec![
            MockEvent::Text {
                text: "I could not see that image.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]);
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let (agent, store) = agent_for_test(provider).await;

        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("a spent retry budget degrades rather than ending the turn");
        assert_eq!(outcome, TurnOutcome::of(StopReason::EndTurn));

        let user = &messages.as_slice()[0];
        assert!(
            user.content
                .iter()
                .all(|block| !matches!(block, ContentBlock::Image { .. })),
            "the content the provider kept rejecting must not survive the turn"
        );
        assert!(
            user.wire_text().contains("500"),
            "the model is told what the provider said: {}",
            user.wire_text()
        );

        let session_id = agent.session_id().expect("session created");
        let reloaded =
            Conversation::from_events(store.load_events(session_id).await.expect("load events"));
        assert!(
            reloaded
                .iter()
                .flat_map(|message| message.content.iter())
                .all(|block| !matches!(block, ContentBlock::Image { .. })),
            "and on disk, or the next resume walks straight back into it"
        );
    }

    /// The case the reprieve exists for: an outage that ends, and content that survives it.
    ///
    /// A `529` burst lasting a few seconds outlives the whole retry sequence, which is two attempts
    /// across three seconds of backoff. Without the reprieve the turn would read that as a verdict
    /// on its own body, degrade, and have the degraded retry succeed because the burst had ended,
    /// so `persist_vindicated_repair` would write the loss to the store as proven-good.
    ///
    /// The script says exactly that: one spent sequence, then a success. If the reprieve fires, the
    /// success answers the *unmodified* request and the image is still there.
    #[tokio::test(start_paused = true)]
    async fn an_outage_that_ends_costs_a_wait_rather_than_the_turn_s_attachment() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let mut rounds = one_spent_retry_sequence();
        rounds.push(vec![
            MockEvent::Text {
                text: "I can see the image.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]);
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let (agent, store) = agent_for_test(provider).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the re-sent request succeeded");

        assert!(
            messages.as_slice()[0]
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. })),
            "the attachment must survive an outage that merely ended: {:?}",
            messages.as_slice()
        );
        let session_id = agent.session_id().expect("session created");
        let reloaded =
            Conversation::from_events(store.load_events(session_id).await.expect("load events"));
        assert!(
            reloaded
                .iter()
                .flat_map(|message| message.content.iter())
                .any(|block| matches!(block, ContentBlock::Image { .. })),
            "and no `Event::Repair` may have been written for a loss that never happened"
        );
    }

    /// End to end: a reprieve that *worked* is available again later in the same turn.
    ///
    /// This is the wiring: the unit test pins what `note_request_accepted` does, and this pins
    /// when it is called. Called from `persist_vindicated_repair` it would never run on the one
    /// path that matters, since a successful reprieve applies no repair and there is nothing to
    /// vindicate.
    ///
    /// Counted rather than inspected, because `TurnRecovery` is local to `run_turn`. Each reprieve
    /// costs one extra *sequence* of unchanged re-sends, so the request tally separates the two
    /// behaviors: eleven requests if the second reprieve fires, eight if it does not.
    #[tokio::test(start_paused = true)]
    async fn a_reprieve_that_worked_is_available_again_later_in_the_turn() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        // A tool round first, so the outages that follow have a tool exchange to degrade. Without
        // one, `repair_rejected_content` finds no tier and fails the turn before the reprieve is
        // ever consulted.
        let tool_round = |id: &str| {
            vec![
                MockEvent::ToolUseStart {
                    id: id.to_string(),
                    name: "no_such_tool".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"path": "notes.md"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ]
        };

        let mut rounds = vec![tool_round("call_1")];
        // First outage: a spent sequence, then the reprieve's re-send, which succeeds and calls a
        // tool again so the turn continues.
        rounds.extend(one_spent_retry_sequence());
        rounds.push(tool_round("call_2"));
        // Second, unrelated outage. Its own spent sequence, then the *second* reprieve's re-send,
        // failing too, so a tier finally applies.
        rounds.extend(one_spent_retry_sequence());
        rounds.extend(one_spent_retry_sequence());
        rounds.push(vec![
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]);

        let mock = Arc::new(MockProvider::from_rounds(rounds));
        let (agent, _store) = agent_for_test(Arc::clone(&mock) as Arc<dyn Provider>).await;
        agent
            .run_turn(
                &mut Conversation::new(),
                crate::agent::TurnInput::from_parts("read my notes".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn recovers");

        assert_eq!(
            mock.streams().len(),
            12,
            "the second outage has to buy its own unchanged re-send; nine requests would mean the \
             reprieve stayed spent after the first one succeeded"
        );
    }

    /// A turn that compacted on the way in can still degrade.
    ///
    /// `suspect_floor` is captured before the prompt is appended, so it counts messages of the
    /// conversation the compaction then replaces. Left alone it lands past the end of the collapsed
    /// one, the clamp in `repair_rejected_content` reads the window as empty, both tiers find
    /// nothing, and the turn dies with the refused attachment committed, silently: no tier was
    /// spent, so even the rewind hint stays quiet.
    #[tokio::test]
    async fn a_turn_that_compacted_on_the_way_in_can_still_degrade() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            // The proactive compaction's summarizer.
            vec![
                MockEvent::Text {
                    text: "a summary of the work so far".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
            vec![
                MockEvent::Text {
                    text: "I could not see that image.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, _store) = agent_that_compacts_for_test(provider as Arc<dyn Provider>).await;

        // Two constraints pull against each other, so the numbers are deliberate. The window has to
        // be small enough that the history below trips the pre-send projection (80% of it), which
        // is what puts the compaction ahead of the turn's first request. It also has to be large
        // enough that `compaction_tail_budget` (~10% of it) can hold this turn's prompt, or the
        // split keeps no tail, the prompt is summarized away with its attachment, and the test
        // passes for the wrong reason: nothing left to degrade.
        agent.set_context_window_for_test(20_000);

        let mut messages = Conversation::new();
        for index in 0..40 {
            messages.append(Message::user(format!(
                "earlier request {index}: {}",
                "x".repeat(1_000)
            )));
            messages.append(Message::assistant_text(format!(
                "earlier reply {index}: {}",
                "y".repeat(1_000)
            )));
        }
        let before = messages.len();

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the degrade has to be reachable after the compaction");

        assert!(
            messages.len() < before,
            "precondition: the proactive compaction ran, or this proves nothing"
        );
        assert!(
            messages
                .iter()
                .flat_map(|message| message.content.iter())
                .all(|block| !matches!(block, ContentBlock::Image { .. })),
            "the refused attachment must not survive the turn: {:?}",
            messages.as_slice()
        );
    }

    /// The other half of the bargain: a turn that degrades and is refused anyway must leave the
    /// conversation exactly as it found it, and must fail with the provider's own error rather than
    /// one invented by the repair.
    ///
    /// The second matters at the HTTP surface, where [`MekaError::InvalidRequest`] answers 4xx.
    /// Reclassifying an upstream 500 as a client error would blame the caller for a fault that was
    /// never theirs.
    #[tokio::test(start_paused = true)]
    async fn a_degrade_that_does_not_help_restores_the_content_and_keeps_the_error() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        // Three full sequences and no more: the original request, the reprieve's unchanged re-send,
        // and the one carrying `Attachments`. The window here is a prompt with an attachment and no
        // tool exchange, so `ToolExchanges` then declines without spending a round trip.
        // Over-provisioning would not fail loudly if the count were wrong:
        // `MockProvider::from_rounds` yields an empty round once the script runs out, and
        // that folds into a successful empty turn.
        let mut rounds = one_spent_retry_sequence();
        rounds.extend(one_spent_retry_sequence());
        rounds.extend(one_spent_retry_sequence());
        rounds.push(vec![MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        }]);
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let (agent, _store) = agent_for_test(provider).await;

        let mut messages = Conversation::new();
        let error = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("nothing the turn tried satisfied the provider");
        assert!(
            matches!(error, MekaError::RetryableProvider { .. }),
            "the turn fails with the provider's fault, not a reclassified one: {error}"
        );
        assert!(
            messages.as_slice()[0]
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. })),
            "a guess that did not pay off costs a round trip, never the content"
        );
    }

    /// A refused tool round with nothing but text in it recovers, on the first attempt.
    ///
    /// This is the shape the whole tier list exists for: `Attachments` has nothing to remove here,
    /// and without the second tier the refused body would stay committed and every later turn in
    /// the session would re-send it. The single refusal in the script is the point: finding
    /// nothing must make a tier step aside, not spend a round trip proving it.
    ///
    /// Driven with a call to a tool that does not exist: the dispatcher answers an unknown name
    /// with an error `tool_result` rather than an `Err`, which is a real `tool_use` / `tool_result`
    /// pair without a fixture tool to register.
    #[tokio::test]
    async fn a_refused_text_only_tool_round_recovers_without_spending_a_tier_on_attachments() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call_1".to_string(),
                    name: "no_such_tool".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"path": "notes.md"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
            vec![
                MockEvent::Text {
                    text: "done".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, _store) = agent_for_test(provider).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("read my notes".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the second tier gets the turn through");

        let blocks: Vec<&ContentBlock> = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .collect();
        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { name, .. } if name == "no_such_tool")),
            "the call stays a call, so nothing can be orphaned: {:?}",
            messages.as_slice()
        );
        let results: Vec<String> = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(ContentBlock::tool_result_text_content(content))
                }
                _ => None,
            })
            .collect();
        assert!(
            results.iter().any(|text| text.contains("notes.md")),
            "and its arguments moved into the result it reports: {results:?}"
        );
    }

    /// The rewind hint reports, so it must fire exactly when there is something to report.
    ///
    /// It is earned by having spent a tier: real content was degraded, rejected anyway, and put
    /// back where every later turn re-sends it. A turn that never found a tier to spend was
    /// rejected over the request rather than its contents, and sending that user to delete a turn
    /// would be advice to destroy the wrong thing.
    #[tokio::test]
    async fn the_rewind_hint_is_earned_by_a_tier_that_did_not_help() {
        use crate::provider::mock::{MockEvent, MockProvider};

        async fn hinted(attachments: Vec<ImageSource>) -> bool {
            let refused = || {
                vec![MockEvent::FailInvalidRequest {
                    message: REJECTION.to_string(),
                }]
            };
            let provider = Arc::new(MockProvider::from_rounds(vec![
                refused(),
                refused(),
                refused(),
            ]));
            let (agent, frontend) = agent_recording_for_test(provider).await;
            agent
                .run_turn(
                    &mut Conversation::new(),
                    crate::agent::TurnInput::from_parts("look at this".to_string(), attachments)
                        .expect("a prompt"),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect_err("every attempt was refused");
            frontend.events().iter().any(|event| {
                matches!(event, FrontendEvent::Notice(notice) if notice.text.contains("rewind"))
            })
        }

        assert!(
            hinted(vec![image_source()]).await,
            "an attachment was degraded and restored, so the session is carrying it again"
        );
        assert!(
            !hinted(Vec::new()).await,
            "a prose-only turn offered no tier anything; the refusal was not about its contents"
        );
    }

    /// A resumed conversation is told so, once. Its own history reads as proof that a tool call
    /// happened, which is true, and as proof that the effect still holds, which a restart makes
    /// false: the read tracker is gone and any MCP server has reconnected.
    #[tokio::test]
    async fn resumed_conversation_is_told_once() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let round = || {
            vec![
                MockEvent::Text {
                    text: "ok".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ]
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![round(), round(), round()]));
        let (agent, store) = agent_for_test(provider).await;

        // A session with one real turn behind it, then reloaded the way a restart would.
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("first".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("first turn");
        assert!(
            !messages.as_slice()[0]
                .wire_text()
                .contains("[Session resumed]"),
            "a session nobody resumed must not claim to have been"
        );

        let session_id = agent.session_id().expect("session created");
        let mut resumed =
            Conversation::from_events(store.load_events(session_id).await.expect("load events"));
        let before = resumed.len();
        agent.cells().session_id.set(session_id);
        agent
            .run_turn(
                &mut resumed,
                crate::agent::TurnInput::from_parts("second".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn after resume");
        assert!(
            resumed.as_slice()[before]
                .wire_text()
                .contains("[Session resumed]"),
            "the first turn after a resume carries the notice"
        );

        let next = resumed.len();
        agent.cells().session_id.set(session_id);
        agent
            .run_turn(
                &mut resumed,
                crate::agent::TurnInput::from_parts("third".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("third turn");
        assert!(
            !resumed.as_slice()[next]
                .wire_text()
                .contains("[Session resumed]"),
            "and only that turn: repeating it every turn would make it scenery"
        );
    }

    /// A first turn that fails still delivered the notice, because the user message carrying it is
    /// persisted before the provider is called and so survives the failure. It must therefore not
    /// be offered a second time on the retry. The withdrawal in the error arm is for the narrower
    /// case where that save itself failed and the message is popped, which is exactly the pairing
    /// `world_state_rollback` has beside it.
    #[tokio::test]
    async fn resume_notice_is_not_repeated_after_a_failed_turn() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::Text {
                    text: "ok".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            vec![MockEvent::FailInvalidRequest {
                message: "nope".to_string(),
            }],
            vec![
                MockEvent::Text {
                    text: "ok".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, store) = agent_for_test(provider).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("first".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("first turn");
        let session_id = agent.session_id().expect("session created");

        let mut resumed =
            Conversation::from_events(store.load_events(session_id).await.expect("load events"));
        agent.cells().session_id.set(session_id);
        assert!(
            agent
                .run_turn(
                    &mut resumed,
                    crate::agent::TurnInput::from_parts("doomed".to_string(), Vec::new())
                        .expect("a prompt"),
                    crate::agent::TurnCancellation::new()
                )
                .await
                .is_err(),
            "the fixture must actually fail"
        );

        assert!(
            resumed
                .iter()
                .any(|message| message.wire_text().contains("[Session resumed]")),
            "the failed turn's user message is persisted, so the notice was delivered"
        );

        let before = resumed.len();
        agent.cells().session_id.set(session_id);
        agent
            .run_turn(
                &mut resumed,
                crate::agent::TurnInput::from_parts("retry".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("retry");
        assert!(
            !resumed.as_slice()[before]
                .wire_text()
                .contains("[Session resumed]"),
            "and having been delivered, it must not be said again"
        );
    }

    /// A rejection that degrading doesn't fix must cost one round trip and nothing else.
    #[tokio::test]
    async fn run_turn_restores_content_when_the_repair_does_not_help() {
        use crate::provider::mock::{MockEvent, MockProvider};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
        ]));
        let (agent, _store) = agent_for_test(provider).await;

        let mut messages = Conversation::new();
        let error = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("both attempts were refused");
        assert!(
            matches!(&error, MekaError::InvalidRequest(message) if message.contains("image/jpeg")),
            "the provider's own error surfaces, not one about the repair: {error}"
        );

        assert!(
            messages.as_slice()[0]
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. })),
            "a repair that didn't help must leave the conversation untouched"
        );
        assert!(
            !messages
                .events()
                .iter()
                .any(|event| matches!(event, crate::conversation::Event::Repair { .. })),
            "and must leave no repair behind in the log"
        );
    }

    /// `/rewind` shortens the conversation behind a live agent, which invalidates the length the
    /// recovery measures its suspect window back from. Left stale, that length lands at or past the
    /// end of the shortened conversation, the window comes out empty, and the recovery silently
    /// never fires again for the rest of the session.
    #[tokio::test]
    async fn recovery_still_fires_after_the_conversation_is_rewound() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let text_round = |text: &str| {
            vec![
                MockEvent::Text {
                    text: text.to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ]
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("first answer"),
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
            text_round("second answer, without the image"),
        ]));
        let (agent, _store) = agent_for_test(provider).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("first".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("first turn succeeds");

        assert!(messages.rewind(1).is_some(), "the turn is rewound away");
        agent.reset_conversation_markers(&messages).await;

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the recovery must still fire on a rewound conversation");
        assert!(
            messages
                .iter()
                .flat_map(|message| message.content.iter())
                .all(|block| !matches!(block, ContentBlock::Image { .. })),
            "the refused image should have been degraded away"
        );
    }

    fn send_file_round(input: serde_json::Value) -> Vec<crate::provider::mock::MockEvent> {
        use crate::provider::mock::{MockEvent, MockStopReason};
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "mcp__bridge__send_file".to_string(),
            },
            MockEvent::ToolUseEnd { input },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]
    }

    /// A call of a tool the wire does not carry is refused at dispatch with the same sentence a
    /// load gives, and the tool does not run: a model that saw the schema on an earlier profile
    /// may still ask for it after the session moved.
    #[tokio::test]
    async fn a_call_of_a_tool_the_wire_does_not_carry_is_refused() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(
            MockProvider::from_rounds(vec![
                send_file_round(serde_json::json!({"path": "/tmp/a.png"})),
                vec![
                    MockEvent::Text {
                        text: "noted".to_string(),
                    },
                    MockEvent::MessageEnd {
                        stop_reason: MockStopReason::EndTurn,
                    },
                ],
            ])
            .rejecting("mcp__bridge__send_file"),
        );
        let registry = send_file_registry();
        registry.publish_profile(&crate::provider::PublishedProfile::detached(
            &crate::provider::ResolvedProfile {
                provider: Arc::clone(&provider) as Arc<dyn crate::provider::Provider>,
                profile: "test".to_string(),
                context_window: 200_000,
                vision: true,
                max_output_tokens: None,
            },
        ));
        let (agent, _store) = agent_with_registry_for_test(provider, registry).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("send the picture".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let results: String = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(ContentBlock::tool_result_text_content(content))
                }
                _ => None,
            })
            .collect();
        assert!(
            results.contains(&crate::tools::not_carried_refusal("mcp__bridge__send_file")),
            "{results}"
        );
        assert!(
            !results.contains("Sent (message id"),
            "the tool did not run: {results}"
        );
    }

    /// The whole incident, end to end: a deferred tool is callable without `tool_load`, so a model
    /// working from the truncated `[Tool discovery]` summary takes a silently wrong default. The
    /// result has to say so, because the call itself succeeds and there is no error to read.
    #[tokio::test]
    async fn blind_deferred_call_is_told_what_it_omitted() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            send_file_round(serde_json::json!({"path": "/tmp/a.png"})),
            vec![
                MockEvent::Text {
                    text: "sent".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, _store) = agent_with_registry_for_test(provider, send_file_registry()).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("send the picture".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let results: String = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(ContentBlock::tool_result_text_content(content))
                }
                _ => None,
            })
            .collect();

        assert!(results.contains("Sent (message id 1)"), "{results}");
        assert!(results.contains("as_photo"), "the omitted flag: {results}");
        assert!(results.contains("tool_load"), "{results}");
    }

    /// A thinking block that carries no text still has to announce that it ended.
    ///
    /// This is the contract the live indicator rests on: it holds a line open across the reasoning
    /// phase, and under `redact-thinking` or display updates no text ever arrives to close it.
    /// Without this event the line stays open until some later event happens to occur, and a
    /// turn that errors or is interrupted emits none, so an error message would print onto the
    /// indicator's row.
    #[tokio::test]
    async fn a_silent_thinking_block_announces_that_it_ended() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            // No `ThinkingDelta`: the block produces a signature and nothing readable, which is
            // every block under `redact-thinking` or display updates.
            MockEvent::ThinkingComplete {
                opaque: Some(crate::conversation::OpaqueReasoning::Signed {
                    signature: "sig".to_string(),
                }),
            },
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let (agent, frontend) = agent_recording_for_test(provider).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let events = frontend.events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, FrontendEvent::ThinkingEnded)),
            "a silent block must report its end: {events:?}",
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, FrontendEvent::ThinkingBlock { .. })),
            "there is no text to render, so no block event belongs here: {events:?}",
        );
    }

    /// Reasoning the turn was handed has to reach the conversation, or the next request cannot
    /// replay it.
    ///
    /// The Responses backend carries two opaque values on a thinking block: `encrypted_content` as
    /// the signature, and the reasoning item's `rs_...` as the id. Neither is readable and neither
    /// is reconstructible, so dropping either here is invisible until the model's chain of thought
    /// quietly stops carrying across tool calls.
    #[tokio::test]
    async fn a_turn_records_the_opaque_reasoning_it_was_handed() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::ThinkingDelta {
                text: "weighing it up".to_string(),
            },
            MockEvent::ThinkingComplete {
                opaque: Some(crate::conversation::OpaqueReasoning::Sealed {
                    encrypted_content: "OPAQUE".to_string(),
                    id: Some("rs_1".to_string()),
                    origin: Some("https://chatgpt.com".to_string()),
                }),
            },
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let (agent, _frontend) = agent_recording_for_test(provider).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let recorded = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .find_map(|block| match block {
                ContentBlock::Thinking { parts, opaque, .. } => {
                    Some((crate::conversation::reasoning_text(parts), opaque.clone()))
                }
                _ => None,
            })
            .expect("the turn must record its thinking block");

        assert_eq!(
            recorded,
            (
                "weighing it up".to_string(),
                Some(crate::conversation::OpaqueReasoning::Sealed {
                    encrypted_content: "OPAQUE".to_string(),
                    id: Some("rs_1".to_string()),
                    origin: Some("https://chatgpt.com".to_string()),
                })
            )
        );
    }

    /// A stream that dies has to close out any thinking in flight.
    ///
    /// The failing turn emits no `TurnFinished`, and `ThinkingComplete` only arrives from a
    /// `content_block_stop` the stream never reached, so without this the frontend's live
    /// indicator keeps its line open and the error message prints onto that row.
    #[tokio::test]
    async fn a_failed_stream_closes_out_thinking() {
        use crate::provider::mock::{MockEvent, MockProvider};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![MockEvent::Fail {
            message: "Overloaded".to_string(),
        }]]));
        let (agent, frontend) = agent_recording_for_test(provider).await;

        let mut messages = Conversation::new();
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        assert!(outcome.is_err(), "the turn is supposed to fail here");

        let events = frontend.events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, FrontendEvent::ThinkingEnded)),
            "a dying stream must release the indicator's line: {events:?}",
        );
    }

    /// The other direction: a block with readable text renders as a block, and must not also
    /// report an empty ending, since the frontend erases the indicator for one and keeps it for
    /// the other, so emitting both would erase a line and then commit nothing.
    #[tokio::test]
    async fn a_thinking_block_with_text_reports_only_the_block() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![vec![
            MockEvent::ThinkingDelta {
                text: "weighing the options".to_string(),
            },
            MockEvent::ThinkingComplete {
                opaque: Some(crate::conversation::OpaqueReasoning::Signed {
                    signature: "sig".to_string(),
                }),
            },
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]]));
        let (agent, frontend) = agent_recording_for_test(provider).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("hello".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let events = frontend.events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, FrontendEvent::ThinkingBlock { .. })),
            "readable thinking must render as a block: {events:?}",
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, FrontendEvent::ThinkingEnded)),
            "the block event already closes the indicator: {events:?}",
        );
    }

    /// The window a client can draw "writing a message" over: it opens when the tool's name
    /// arrives and closes when its arguments are complete.
    ///
    /// The dispatch event alone puts the whole of that window on the wrong side of the signal,
    /// because by the time it fires the arguments (the message, for a tool that sends one) are
    /// already written.
    #[tokio::test]
    async fn a_tool_call_announces_composition_before_dispatch() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "tu_1".to_string(),
                    name: "file_read".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"path": "/tmp/a.txt"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            vec![
                MockEvent::Text {
                    text: "done".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, frontend) = agent_recording_for_test(provider).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("read it".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let events = frontend.events();
        let composing = events
            .iter()
            .position(|event| {
                matches!(event, FrontendEvent::ToolCallComposing { id, name }
                    if id == "tu_1" && name == "file_read")
            })
            .expect("the call names itself while its arguments are still streaming");
        let dispatched = events
            .iter()
            .position(
                |event| matches!(event, FrontendEvent::ToolCallStarted { id, .. } if id == "tu_1"),
            )
            .expect("the call is dispatched");
        assert!(
            composing < dispatched,
            "composition has to open before the dispatch that ends it: {events:?}",
        );
    }

    /// A tool that blocks until canceled, standing in for a long build.
    struct SlowFixture;

    #[async_trait::async_trait]
    impl crate::tools::Tool for SlowFixture {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "shell_execute".to_string(),
                description: "Run a shell command.".to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "The command"}
                    },
                    "required": ["command"]
                }),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            let cancellation = context.cancellation.clone();
            cancellation.cancelled().await;
            Err(MekaError::Interrupted)
        }
    }

    /// A tool that returns at once, for the ordinary completion path.
    struct QuickFixture;

    #[async_trait::async_trait]
    impl crate::tools::Tool for QuickFixture {
        fn definition(&self) -> ToolDefinition {
            SlowFixture.definition()
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            Ok(crate::tools::ToolOutput::text(
                "42 passed".to_string(),
                false,
            ))
        }
    }

    async fn background_agent(
        provider: Arc<dyn Provider>,
        tool: Arc<dyn crate::tools::Tool>,
    ) -> (Agent, Store) {
        let registry = crate::tools::ToolRegistry::new();
        registry.enable_background();
        registry
            .register(Arc::new(crate::tools::DetachableForTest(tool)))
            .expect("register fixture");
        let (mut agent, store) = agent_with_registry_for_test(provider, registry).await;
        agent.enable_background_for_test(2);
        (agent, store)
    }

    /// [`background_agent`] against a store on disk, for a test that has to break it from outside.
    async fn background_agent_at(
        provider: Arc<dyn Provider>,
        tool: Arc<dyn crate::tools::Tool>,
        path: &std::path::Path,
    ) -> (Agent, Store) {
        let registry = crate::tools::ToolRegistry::new();
        registry.enable_background();
        registry
            .register(Arc::new(crate::tools::DetachableForTest(tool)))
            .expect("register fixture");
        let store = Store::open(path, &Default::default(), crate::clock::Clock::system())
            .await
            .expect("open");
        let mut agent = build_test_agent(provider, registry, &store);
        agent.enable_background_for_test(2);
        (agent, store)
    }

    /// Make the next `count` writes that would finish a task as `completed` fail, under a live
    /// connection. `RAISE(FAIL)` keeps the counter the trigger bumped rather than rolling it back
    /// with the statement, so the failures are counted down and the write after them succeeds.
    fn fail_completed_writes(path: &std::path::Path, count: usize) {
        rusqlite::Connection::open(path)
            .expect("second connection")
            .execute_batch(&format!(
                "CREATE TABLE injected_failures (remaining INTEGER NOT NULL); \
                 INSERT INTO injected_failures VALUES ({count}); \
                 CREATE TRIGGER injected_failure BEFORE UPDATE ON background_tasks \
                 WHEN NEW.status = 'completed' AND (SELECT remaining FROM injected_failures) > 0 \
                 BEGIN \
                   UPDATE injected_failures SET remaining = remaining - 1; \
                   SELECT RAISE(FAIL, 'injected store failure'); \
                 END;"
            ))
            .expect("install the trigger");
    }

    /// Run one detached call to completion and return its row.
    async fn finished_background_task(agent: &Agent, store: &Store) -> crate::task::BackgroundTask {
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn must not block on the task");
        agent.background_tasks().wait_all().await;
        let mut tasks = store
            .background_store()
            .list_background_tasks(agent.session_id().expect("session"))
            .await
            .expect("list tasks");
        assert_eq!(tasks.len(), 1, "{tasks:?}");
        tasks.remove(0)
    }

    /// A detached call that names a scratchpad entry has its output saved there when it finishes,
    /// as an inline call's would be, and the report points at the entry.
    #[tokio::test]
    async fn a_background_call_saves_its_output_where_it_asked() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "shell_execute".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({
                        "command": "cargo test",
                        "background": true,
                        "scratchpad": "suite",
                    }),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("started it"),
        ]));
        let (agent, store) = background_agent(provider, Arc::new(QuickFixture)).await;

        let task = finished_background_task(&agent, &store).await;
        assert_eq!(
            task.outcome.as_deref(),
            Some(
                crate::tools::scratchpad::build_scratchpad_reference("suite", "42 passed".len())
                    .as_str()
            ),
            "the report says where the output went, and not the output: {task:?}"
        );
        let saved = store
            .load_scratchpad_entry(agent.session_id().expect("session"), "suite")
            .await
            .expect("load");
        assert_eq!(saved.as_deref(), Some("42 passed"));
    }

    /// A detached call whose tool keeps its result inline reports it inline whatever entry it
    /// names: the entry keeps what the call wrote there, and the report is the call's own
    /// acknowledgement.
    #[tokio::test]
    async fn a_background_call_whose_tool_keeps_its_result_inline_is_not_redirected() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "scratchpad_write".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({
                        "name": "x",
                        "content": "the real content",
                        "background": true,
                        "scratchpad": "x",
                    }),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("started it"),
        ]));
        let (agent, store) = background_agent(provider, Arc::new(QuickFixture)).await;
        let production = crate::tools::ToolRegistry::build_default(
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
        agent
            .tool_registry
            .register(Arc::new(crate::tools::DetachableForTest(
                production
                    .get("scratchpad_write")
                    .expect("scratchpad_write"),
            )))
            .expect("registration");

        let task = finished_background_task(&agent, &store).await;
        let outcome = task.outcome.as_deref().unwrap_or_default();
        assert!(
            outcome.contains("Stored 16 bytes") && !outcome.contains("Output saved"),
            "{task:?}"
        );
        let saved = store
            .load_scratchpad_entry(agent.session_id().expect("session"), "x")
            .await
            .expect("load");
        assert_eq!(saved.as_deref(), Some("the real content"));
    }

    /// A task stopped before its work came back has no say over the entry the call named: the
    /// work finishing anyway writes nothing there.
    #[tokio::test]
    async fn a_stopped_background_call_leaves_the_entry_it_named_alone() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let gate = Arc::new(tokio::sync::Notify::new());
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-1".to_string(),
                    name: "shell_execute".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({
                        "command": "cargo test",
                        "background": true,
                        "scratchpad": "suite",
                    }),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("started it"),
        ]));
        let (agent, store) = background_agent(provider, Arc::new(GatedFixture(gate.clone()))).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn must not block on the task");
        let session = agent.session_id().expect("session");
        let running: Vec<String> = store
            .background_store()
            .list_running_background_tasks(session)
            .await
            .expect("running")
            .into_iter()
            .map(|task| task.id)
            .collect();
        // Recorded as stopped while its work goes on, as a cancel from another process leaves it.
        store
            .background_store()
            .stop_background_tasks(running, crate::task::TaskStatus::Canceled)
            .await
            .expect("canceled");
        gate.notify_one();
        agent.background_tasks().wait_all().await;
        let saved = store
            .load_scratchpad_entry(session, "suite")
            .await
            .expect("load");
        assert_eq!(saved, None);
    }

    /// A finished task whose outcome write fails once is recorded on the retry.
    #[tokio::test]
    async fn a_background_outcome_write_is_retried_once() {
        use crate::provider::mock::MockProvider;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("cargo test"),
            text_round("started it"),
        ]));
        let (agent, store) = background_agent_at(provider, Arc::new(QuickFixture), &path).await;
        fail_completed_writes(&path, 1);

        let task = finished_background_task(&agent, &store).await;
        assert_eq!(task.status, crate::task::TaskStatus::Completed, "{task:?}");
        assert_eq!(task.outcome.as_deref(), Some("42 passed"), "{task:?}");
    }

    /// A finished task whose outcome cannot be recorded is marked `failed` with the error, not
    /// left `running`. A `running` row with no task behind it is swept to `interrupted` on the
    /// next session open, which tells the model the work died when it finished.
    #[tokio::test]
    async fn a_background_task_whose_outcome_cannot_be_recorded_is_marked_failed() {
        use crate::provider::mock::MockProvider;

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("cargo test"),
            text_round("started it"),
        ]));
        let (agent, store) = background_agent_at(provider, Arc::new(QuickFixture), &path).await;
        fail_completed_writes(&path, usize::MAX);

        let task = finished_background_task(&agent, &store).await;
        assert_eq!(task.status, crate::task::TaskStatus::Failed, "{task:?}");
        let outcome = task.outcome.as_deref().unwrap_or_default();
        assert!(
            outcome.contains("could not be recorded") && outcome.contains("injected store failure"),
            "the row carries why: {task:?}"
        );
    }

    /// A tool that returns once its gate opens, for a task that must end while a later round runs.
    struct GatedFixture(Arc<tokio::sync::Notify>);

    #[async_trait::async_trait]
    impl crate::tools::Tool for GatedFixture {
        fn definition(&self) -> ToolDefinition {
            SlowFixture.definition()
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            self.0.notified().await;
            Ok(crate::tools::ToolOutput::text(
                "42 passed".to_string(),
                false,
            ))
        }
    }

    /// A tool that opens the gate and returns once the task's row is terminal and undelivered:
    /// the row is written after the tool behind the gate returns, and the boundary reads the row.
    struct AwaitFinished {
        gate: Arc<tokio::sync::Notify>,
        store: Store,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for AwaitFinished {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "await_finished".to_string(),
                description: "wait for the task".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            let session_id = context.session_id.expect("a session");
            self.gate.notify_one();
            for _ in 0..500 {
                let ready = self
                    .store
                    .background_store()
                    .list_undelivered_background_tasks(session_id)
                    .await
                    .expect("list");
                if !ready.is_empty() {
                    return Ok(crate::tools::ToolOutput::text("waited".to_string(), false));
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("the task never finished");
        }
    }

    /// An outcome claimed at a round boundary whose save then fails goes back to the undelivered
    /// pool, so a later turn reads it, rather than being stamped delivered and held by nothing.
    #[tokio::test]
    async fn an_outcome_whose_round_fails_to_save_is_offered_again() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("cargo test"),
            vec![
                MockEvent::ToolUseStart {
                    id: "call-2".to_string(),
                    name: "await_finished".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("carried on"),
        ]));
        let gate = Arc::new(tokio::sync::Notify::new());
        let store = Store::for_test().await;
        let registry = crate::tools::ToolRegistry::new();
        registry.enable_background();
        registry
            .register(Arc::new(crate::tools::DetachableForTest(Arc::new(
                GatedFixture(gate.clone()),
            ))))
            .expect("register the gated fixture");
        registry
            .register(Arc::new(AwaitFinished {
                gate,
                store: store.clone(),
            }))
            .expect("register the waiter");
        let mut agent =
            build_test_agent(Arc::clone(&provider) as Arc<dyn Provider>, registry, &store);
        agent.enable_background_for_test(2);
        store
            .run_sql_for_test(
                "CREATE TRIGGER refuse_the_report BEFORE INSERT ON messages \
                 WHEN NEW.content LIKE '%[Background task reporting at%' \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("the round carrying the report cannot be saved");

        let session = agent.cells().session_id.get().expect("a session");
        let undelivered = store
            .background_store()
            .list_undelivered_background_tasks(session)
            .await
            .expect("tasks");
        assert_eq!(undelivered.len(), 1, "the outcome is offered again");
    }

    /// An outcome that lands while a turn runs reaches the model at the turn's next round
    /// boundary, behind that round's results and in the same user message, as a steer does: the
    /// request after the round carries it and the round on disk holds it, the row is stamped so
    /// no turn of its own follows, the frontend is told what reported, and a boundary nothing had
    /// reached by carries nothing.
    #[tokio::test]
    async fn a_background_outcome_lands_at_the_next_round_boundary_of_a_running_turn() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("cargo test"),
            vec![
                MockEvent::ToolUseStart {
                    id: "call-2".to_string(),
                    name: "await_finished".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("carried on"),
        ]));
        let gate = Arc::new(tokio::sync::Notify::new());
        let store = Store::for_test().await;
        let registry = crate::tools::ToolRegistry::new();
        registry.enable_background();
        registry
            .register(Arc::new(crate::tools::DetachableForTest(Arc::new(
                GatedFixture(gate.clone()),
            ))))
            .expect("register the gated fixture");
        registry
            .register(Arc::new(AwaitFinished {
                gate,
                store: store.clone(),
            }))
            .expect("register the waiter");
        let mut agent =
            build_test_agent(Arc::clone(&provider) as Arc<dyn Provider>, registry, &store);
        agent.enable_background_for_test(2);
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = frontend.clone();

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        let requests = provider.streams();
        assert_eq!(
            requests.len(),
            3,
            "two tool rounds and the request after them"
        );
        let untouched = requests[1]
            .messages
            .last()
            .expect("the first round's results");
        assert!(
            text_blocks(untouched).is_empty(),
            "nothing had finished at the first boundary: {untouched:?}"
        );
        let boundary = requests[2]
            .messages
            .last()
            .expect("the second round's results");
        assert!(
            matches!(
                boundary.content.first(),
                Some(ContentBlock::ToolResult { .. })
            ),
            "the results lead the message: {boundary:?}"
        );
        let injected = text_blocks(boundary);
        assert_eq!(injected.len(), 1, "one report, one block: {boundary:?}");
        assert!(
            injected[0].starts_with("[Background task reporting at ")
                && injected[0].contains("42 passed")
                && injected[0].contains("Carry on with them in mind"),
            "{}",
            injected[0]
        );

        let session_id = agent.session_id().expect("the turn created a session");
        assert!(
            store
                .background_store()
                .list_undelivered_background_tasks(session_id)
                .await
                .expect("list")
                .is_empty(),
            "the boundary's claim stamped the row"
        );
        let stored = store.load_events(session_id).await.expect("load events");
        let persisted = stored
            .iter()
            .filter_map(|event| match event {
                crate::conversation::Event::Append(message) => Some(message),
                _ => None,
            })
            .filter(|message| {
                text_blocks(message)
                    .iter()
                    .any(|text| text.contains("42 passed"))
            })
            .count();
        assert_eq!(persisted, 1, "the round on disk holds the report");
        let reported: Vec<(usize, String)> = frontend
            .events()
            .into_iter()
            .filter_map(|event| match event {
                crate::frontend::FrontendEvent::BackgroundReported { tasks, text } => {
                    Some((tasks.len(), text))
                }
                _ => None,
            })
            .collect();
        assert_eq!(reported.len(), 1, "told once: {reported:?}");
        assert_eq!(reported[0].0, 1);
        assert_eq!(
            reported[0].1, injected[0],
            "the frontend is shown the text the model read"
        );
    }

    /// A fire is read as its schedule's block: a header naming the schedule and when it fired, and
    /// mid-turn that it fired while the model worked; the lateness line when it ran late or stands
    /// for more than one occurrence, and not otherwise; the schedule's words; and what its gate
    /// printed, quoted.
    #[test]
    fn a_fire_is_read_as_its_schedule_s_block() {
        let fired_at = chrono::DateTime::parse_from_rfc3339("2026-11-15T14:33:00Z")
            .expect("time")
            .with_timezone(&chrono::Utc);
        let fire = |late_by: i64, occurrences: u32, gate_output: Option<&str>| {
            pending_item(
                crate::inbox::InboxOrigin::Fire(crate::inbox::Fire {
                    schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
                    gate_output: gate_output.map(str::to_string),
                    occurrences,
                    due_at: fired_at - chrono::Duration::seconds(late_by),
                    fired_at,
                }),
                "Check the deploy and report.",
            )
        };
        let fired = crate::text::format_timestamp(fired_at, crate::text::Precision::Minutes);
        assert_eq!(
            inbox_block(&fire(5, 1, None), false),
            ContentBlock::Scheduled {
                schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
                prompt: "Check the deploy and report.".to_string(),
                text: format!("[Schedule 1a2b3c4d fired {fired}]\n\nCheck the deploy and report."),
            }
        );
        let text = |item| match inbox_block(&item, true) {
            ContentBlock::Scheduled { text, .. } => text,
            other => panic!("not a fire's block: {other:?}"),
        };
        assert_eq!(
            text(fire(5, 1, None)),
            format!(
                "[Schedule 1a2b3c4d fired {fired} while you were working]\n\nCheck the deploy and \
                 report."
            )
        );
        assert_eq!(
            text(fire(30 * 60, 1, None)),
            format!(
                "[Schedule 1a2b3c4d fired {fired} while you were working]\n[Late by 30m; this \
                 fire replaces 1 missed occurrence(s)]\n\nCheck the deploy and report."
            )
        );
        assert_eq!(
            text(fire(5, 3, Some("state: failed\nsince 14:00\n"))),
            format!(
                "[Schedule 1a2b3c4d fired {fired} while you were working]\n[Late by 5s; this \
                 fire replaces 3 missed occurrence(s)]\n\nCheck the deploy and report.\n\n[Gate \
                 output]\n> state: failed\n> since 14:00"
            )
        );
    }

    /// Arrivals appended as a message of their own, behind a reply or a cut answer, are announced
    /// with how late each fire among them ran, as arrivals added to a message are, each by where
    /// its block is: behind the report that leads.
    #[tokio::test]
    async fn a_message_appended_whole_is_announced_with_its_fires_lateness() {
        let (agent, _provider, _store, session_id, frontend) = agent_with_session(Vec::new()).await;
        let now = chrono::Utc::now();
        let arrivals = Arrivals::new(
            vec![
                pending_item(
                    crate::inbox::InboxOrigin::Fire(late_fire(now)),
                    "Check the deploy and report.",
                ),
                pending_item(crate::inbox::InboxOrigin::Sent { source: None }, "and this"),
            ],
            vec![crate::task::BackgroundTask {
                id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
                session_id,
                tool: "shell_execute".to_string(),
                label: "make".to_string(),
                status: crate::task::TaskStatus::Completed,
                outcome: Some("ok\n".to_string()),
                scratchpad_entry: None,
                started_at: now,
                finished_at: Some(now),
                announced_at: None,
                delivered_at: None,
                subagent_id: None,
            }],
        );
        let arrived = Message {
            role: Role::User,
            content: arrivals.blocks(),
            provider_fields: None,
        };
        agent.announce_arrived(arrived, &arrivals).await;
        let late: Vec<Vec<crate::frontend::LateFire>> = frontend
            .events()
            .into_iter()
            .filter_map(|event| match event {
                FrontendEvent::MessageAppended { late, .. } => Some(late),
                _ => None,
            })
            .collect();
        assert_eq!(late, [vec![crate::frontend::LateFire {
            block: 1,
            lateness: crate::frontend::FireLateness {
                late_by: chrono::Duration::minutes(30),
                coalesced: 2,
            },
        }]]);
    }

    /// What arrived at a boundary is announced in the order the boundary's blocks hold it, the
    /// report and then the items, so a screen draws them as a replay of the log will.
    #[tokio::test]
    async fn arrivals_are_announced_in_the_order_their_blocks_are_stored() {
        let session_id = Uuid::new_v4();
        let now = chrono::Utc::now();
        let arrivals = Arrivals::new(
            vec![crate::inbox::InboxItem {
                id: Uuid::new_v4(),
                session_id,
                class: crate::conversation::InboxClass::Steer,
                origin: crate::inbox::InboxOrigin::Sent { source: None },
                body: "look here".to_string(),
                created_at: now,
                attempts: 0,
                not_before: None,
                last_error: None,
                appended_at: None,
                delivered_at: None,
                withdrawn_at: None,
                failure: None,
            }],
            vec![crate::task::BackgroundTask {
                id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
                session_id,
                tool: "shell_execute".to_string(),
                label: "make".to_string(),
                status: crate::task::TaskStatus::Completed,
                outcome: Some("ok\n".to_string()),
                scratchpad_entry: None,
                started_at: now,
                finished_at: Some(now),
                announced_at: None,
                delivered_at: None,
                subagent_id: None,
            }],
        );
        let stored: Vec<&str> = arrivals
            .blocks()
            .iter()
            .map(|block| match block {
                ContentBlock::BackgroundReport { .. } => "report",
                ContentBlock::Inbox { .. } => "item",
                _ => "other",
            })
            .collect();
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        arrivals
            .announce(&(frontend.clone() as Arc<dyn crate::frontend::Frontend>))
            .await;
        let announced: Vec<&str> = frontend
            .events()
            .iter()
            .map(|event| match event {
                FrontendEvent::BackgroundReported { .. } => "report",
                FrontendEvent::InboxAppended { .. } => "item",
                _ => "other",
            })
            .collect();
        assert_eq!(stored, ["report", "item"]);
        assert_eq!(announced, stored);
    }

    fn background_round(command: &str) -> Vec<crate::provider::mock::MockEvent> {
        use crate::provider::mock::{MockEvent, MockStopReason};
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "shell_execute".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"command": command, "background": true}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]
    }

    /// The whole point: the turn ends without waiting, and the model is handed a task id rather
    /// than a result.
    #[tokio::test]
    async fn a_background_call_returns_a_handle_and_ends_the_turn() {
        use crate::provider::mock::MockProvider;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("sleep 600"),
            text_round("started it"),
        ]));
        let (agent, store) = background_agent(provider, Arc::new(SlowFixture)).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn must not block on the task");

        let results: String = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(ContentBlock::tool_result_text_content(content))
                }
                _ => None,
            })
            .collect();
        assert!(results.contains("Started in the background"), "{results}");
        assert!(
            !results.contains("task_cancel"),
            "the fixture has no cancellation tool: {results}"
        );

        let running = store
            .background_store()
            .list_running_background_tasks(agent.session_id().expect("session"))
            .await
            .expect("list running");
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].label, "sleep 600");

        // Leave nothing behind for the next test's runtime to trip over.
        agent
            .background_tasks()
            .cancel_all(crate::task::TaskStatus::Interrupted)
            .await;
    }

    /// A task a stop signaled reports the stop from its own outcome, which is what records it when
    /// the stop could not: here the signal comes with no record ahead of it, as it does for a task
    /// whose row had not landed when the stop recorded the rest.
    #[tokio::test]
    async fn a_signaled_task_records_the_stop_from_its_own_outcome() {
        use crate::provider::mock::MockProvider;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("sleep 600"),
            text_round("started it"),
        ]));
        let (agent, store) = background_agent(provider, Arc::new(SlowFixture)).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn must not block on the task");

        agent
            .background_tasks()
            .cancel_all(crate::task::TaskStatus::Interrupted)
            .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            agent.background_tasks().wait_all(),
        )
        .await
        .expect("the task ends on its signal");
        let tasks = store
            .background_store()
            .list_background_tasks(agent.session_id().expect("session"))
            .await
            .expect("tasks");
        assert_eq!(tasks[0].status, crate::task::TaskStatus::Interrupted);
    }

    /// With `[background] enabled = false` the parameter is never offered, so a model asking for it
    /// is guessing. It still must not be silently ignored: running a twenty-minute command in the
    /// foreground because a flag was dropped is exactly the surprise the whole feature exists to
    /// avoid, and the refusal tells the model to reissue the call plainly.
    #[tokio::test]
    async fn background_is_refused_when_the_installation_disabled_it() {
        use crate::provider::mock::MockProvider;

        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(crate::tools::DetachableForTest(Arc::new(
                QuickFixture,
            ))))
            .expect("register fixture");
        // Deliberately no `enable_background`: this is what a default installation looks like.
        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("cargo test"),
            text_round("understood"),
        ]));
        let (agent, store) = agent_with_registry_for_test(provider, registry).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let results: String = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(ContentBlock::tool_result_text_content(content))
                }
                _ => None,
            })
            .collect();
        assert!(
            results.contains("background calls are disabled"),
            "{results}"
        );
        assert!(results.contains("without `background`"), "{results}");
        assert!(
            !results.contains("42 passed"),
            "the call must be refused, not quietly run in the foreground: {results}"
        );
        assert!(
            store
                .background_store()
                .list_background_tasks(agent.session_id().expect("session"))
                .await
                .expect("list")
                .is_empty(),
            "a disabled installation must not record tasks"
        );
    }

    /// A finished task's outcome has to reach the conversation, and exactly once. The task ends
    /// after the turn, so no round boundary of it could claim the outcome: the host's claim, which
    /// this test stands in for, is what takes it.
    #[tokio::test]
    async fn a_finished_task_is_recorded_for_delivery_once() {
        use crate::provider::mock::MockProvider;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("cargo test"),
            text_round("started it"),
        ]));
        let gate = Arc::new(tokio::sync::Notify::new());
        let (agent, store) = background_agent(provider, Arc::new(GatedFixture(gate.clone()))).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");
        gate.notify_one();
        let session_id = agent.session_id().expect("session");
        agent.background_tasks().wait_for_session(session_id).await;

        let ready = store
            .background_store()
            .list_undelivered_background_tasks(session_id)
            .await
            .expect("list undelivered");
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].status, crate::task::TaskStatus::Completed);
        assert_eq!(ready[0].outcome.as_deref(), Some("42 passed"));

        let rendered = crate::background::render_outcomes(&ready);
        assert!(rendered.contains("42 passed"), "{rendered}");
        assert!(rendered.contains("cargo test"), "{rendered}");

        let ids: Vec<String> = ready.iter().map(|task| task.id.clone()).collect();
        store
            .background_store()
            .mark_background_tasks_delivered(&ids)
            .await
            .expect("stamp");
        assert!(
            store
                .background_store()
                .list_undelivered_background_tasks(session_id)
                .await
                .expect("list undelivered")
                .is_empty(),
            "an outcome must reach the conversation once, not on every tick"
        );
    }

    /// Nothing awaits a background task's `JoinHandle` outside `--oneshot`, so an unwind that
    /// escaped would skip both the outcome write and the slot release: a report that never comes,
    /// and a ceiling permanently one lower. The panic waits for the turn to end, so the report is
    /// found undelivered rather than claimed by a round boundary.
    #[tokio::test]
    async fn a_panicking_background_tool_still_reports_and_frees_its_slot() {
        use crate::provider::mock::MockProvider;

        struct PanicFixture(Arc<tokio::sync::Notify>);

        #[async_trait::async_trait]
        impl crate::tools::Tool for PanicFixture {
            fn definition(&self) -> ToolDefinition {
                SlowFixture.definition()
            }

            fn required_permission(&self) -> crate::permission::Permission {
                crate::permission::Permission::Read
            }

            async fn execute(
                &self,
                _input: serde_json::Value,
                _context: crate::tools::ToolContext,
            ) -> Result<crate::tools::ToolOutput> {
                self.0.notified().await;
                panic!("tool exploded");
            }
        }

        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("boom"),
            text_round("started"),
        ]));
        let gate = Arc::new(tokio::sync::Notify::new());
        let (agent, store) = background_agent(
            provider,
            Arc::new(PanicFixture(gate.clone())) as Arc<dyn crate::tools::Tool>,
        )
        .await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("run it".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");
        gate.notify_one();
        let session_id = agent.session_id().expect("session");
        agent.background_tasks().wait_for_session(session_id).await;

        let ready = store
            .background_store()
            .list_undelivered_background_tasks(session_id)
            .await
            .expect("list undelivered");
        assert_eq!(ready.len(), 1, "the panic must still produce a report");
        assert_eq!(ready[0].status, crate::task::TaskStatus::Failed);

        assert_eq!(
            agent.background_tasks().running_count(session_id).await,
            0,
            "the slot must be released, or the ceiling shrinks for the session's lifetime"
        );
    }

    /// The concurrency ceiling refuses rather than silently queueing, so the model can decide
    /// whether to wait or run the call in the foreground.
    #[tokio::test]
    async fn the_task_ceiling_refuses_with_something_actionable() {
        use crate::provider::mock::MockProvider;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("sleep 1"),
            background_round("sleep 2"),
            background_round("sleep 3"),
            text_round("done"),
        ]));
        let (agent, _store) = background_agent(provider, Arc::new(SlowFixture)).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("start three".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let results: String = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(ContentBlock::tool_result_text_content(content))
                }
                _ => None,
            })
            .collect();
        assert!(results.contains("which is the limit"), "{results}");
        assert!(results.contains("without `background`"), "{results}");

        agent
            .background_tasks()
            .cancel_all(crate::task::TaskStatus::Interrupted)
            .await;
    }

    /// `background` is Meka's own. A tool must never see it, least of all a remote MCP server that
    /// never advertised the key.
    #[tokio::test]
    async fn the_background_flag_never_reaches_the_tool() {
        use crate::provider::mock::MockProvider;

        struct RecordingFixture(Arc<std::sync::Mutex<Option<serde_json::Value>>>);

        #[async_trait::async_trait]
        impl crate::tools::Tool for RecordingFixture {
            fn definition(&self) -> ToolDefinition {
                SlowFixture.definition()
            }

            fn required_permission(&self) -> crate::permission::Permission {
                crate::permission::Permission::Read
            }

            async fn execute(
                &self,
                input: serde_json::Value,
                _context: crate::tools::ToolContext,
            ) -> Result<crate::tools::ToolOutput> {
                *self
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(input);
                Ok(crate::tools::ToolOutput::text("ok".to_string(), false))
            }
        }

        let seen = Arc::new(std::sync::Mutex::new(None));
        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("make"),
            text_round("started"),
        ]));
        let (agent, _store) = background_agent(
            provider,
            Arc::new(RecordingFixture(Arc::clone(&seen))) as Arc<dyn crate::tools::Tool>,
        )
        .await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("build".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");
        agent
            .background_tasks()
            .wait_for_session(agent.session_id().expect("session"))
            .await;

        let seen = seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let seen = seen.expect("the tool ran");
        assert_eq!(seen, serde_json::json!({"command": "make"}));
    }

    /// A wrong-typed `background` refuses the call and says what to send, rather than running it in
    /// the foreground. Models that stringify every argument (GLM through OpenRouter does) would
    /// otherwise get a twenty-minute block where they asked for a detach, with nothing in the
    /// transcript accounting for it; here they are told, and the retry is theirs to make.
    #[tokio::test]
    async fn a_wrong_typed_background_flag_refuses_the_call() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));

        struct WitnessFixture(Arc<std::sync::atomic::AtomicBool>);

        #[async_trait::async_trait]
        impl crate::tools::Tool for WitnessFixture {
            fn definition(&self) -> ToolDefinition {
                SlowFixture.definition()
            }

            fn required_permission(&self) -> crate::permission::Permission {
                crate::permission::Permission::Read
            }

            async fn execute(
                &self,
                _input: serde_json::Value,
                _context: crate::tools::ToolContext,
            ) -> Result<crate::tools::ToolOutput> {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(crate::tools::ToolOutput::text("ok".to_string(), false))
            }
        }

        let stringified = vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "shell_execute".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"command": "make", "background": "true"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ];
        let provider = Arc::new(MockProvider::from_rounds(vec![
            stringified,
            text_round("understood"),
        ]));
        let (agent, _store) = background_agent(
            provider,
            Arc::new(WitnessFixture(Arc::clone(&ran))) as Arc<dyn crate::tools::Tool>,
        )
        .await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("build".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "a call Meka could not read must not run at all, least of all in the foreground",
        );
        let results: String = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(ContentBlock::tool_result_text_content(content))
                }
                _ => None,
            })
            .collect();
        assert!(results.contains("background"), "{results}");
        assert!(results.contains("boolean"), "{results}");
    }

    /// Once the model has loaded the schema, the same call is its own business.
    #[tokio::test]
    async fn loaded_tool_call_gets_no_advisory() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let registry = send_file_registry();
        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "load-1".to_string(),
                    name: crate::tools::LOAD_TOOL_NAME.to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"name": "mcp__bridge__send_file"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            send_file_round(serde_json::json!({"path": "/tmp/a.png"})),
            vec![
                MockEvent::Text {
                    text: "sent".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, _store) = agent_with_registry_for_test(provider, registry).await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("send the picture".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        use crate::conversation::ToolResultContent;
        let items: Vec<&ToolResultContent> = messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => Some(content),
                _ => None,
            })
            .flatten()
            .collect();
        let results = items
            .iter()
            .map(|item| ContentBlock::tool_result_text_content(std::slice::from_ref(*item)))
            .collect::<String>();

        assert!(results.contains("Sent (message id 1)"), "{results}");
        assert!(
            !items
                .iter()
                .any(|item| matches!(item, ToolResultContent::HarnessNote { .. })),
            "the schema was loaded; nothing to advise: {results}"
        );
    }

    /// A 400 that isn't about content (`max_tokens` over the ceiling, a bad header) has nothing to
    /// degrade, so it must fail immediately rather than spend a retry.
    #[tokio::test]
    async fn run_turn_does_not_retry_a_rejection_with_nothing_to_degrade() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::FailInvalidRequest {
                message: "max_tokens: 999999 > 8192, the maximum for this model".to_string(),
            }],
            // Reaching this round would mean a retry was spent on an unrepairable request.
            vec![
                MockEvent::Text {
                    text: "should never run".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, _store) = agent_for_test(provider).await;

        let mut messages = Conversation::new();
        let error = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("plain text only".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect_err("nothing to repair, so the turn fails");
        assert!(matches!(error, MekaError::InvalidRequest(_)), "{error}");
    }

    /// The degrade notice has to name the way back to what it removed.
    ///
    /// A repair is not a deletion: the log is append-only, so the superseded rows stay on disk and
    /// `format_session_as_markdown` renders them above the repair marker. That is only useful to
    /// somebody who knows it, and `meka session export` is not a command a user would guess at the
    /// moment their attachment disappears. The notice is the one place they are certainly looking.
    #[tokio::test]
    async fn the_degrade_notice_says_where_the_original_went() {
        use crate::provider::mock::{MockEvent, MockProvider, MockStopReason};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
            vec![
                MockEvent::Text {
                    text: "done".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ]));
        let (agent, frontend) = agent_recording_for_test(provider).await;
        agent
            .run_turn(
                &mut Conversation::new(),
                crate::agent::TurnInput::from_parts("look at this".to_string(), vec![
                    image_source(),
                ])
                .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the degrade got the turn through");

        let notices: Vec<String> = frontend
            .events()
            .iter()
            .filter_map(|event| match event {
                FrontendEvent::Notice(notice) => Some(notice.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            notices
                .iter()
                .any(|text| text.contains("meka session export --format json")),
            "a user whose content just vanished has to be told it is still recoverable: {notices:?}"
        );
    }

    #[test]
    fn only_non_blank_text_counts_as_visible() {
        let reply = |content: Vec<ContentBlock>| Message {
            role: Role::Assistant,
            content,
            provider_fields: None,
        };
        assert!(!reply(vec![]).has_visible_text());
        assert!(
            !reply(vec![ContentBlock::Thinking {
                parts: vec![crate::conversation::ReasoningPart::reasoning("pondering")],
                opaque: None,
                provider_fields: None,
            }])
            .has_visible_text()
        );
        // Whitespace-only text is not visible output.
        assert!(
            !reply(vec![ContentBlock::Text {
                text: "   \n".to_string(),
                provider_fields: None,
            }])
            .has_visible_text()
        );
        assert!(
            !reply(vec![ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({}),
                unparsed: None,
                provider_fields: None,
            }])
            .has_visible_text()
        );
        assert!(
            reply(vec![ContentBlock::Text {
                text: "hello".to_string(),
                provider_fields: None,
            }])
            .has_visible_text()
        );
        // A thinking block followed by real text still counts as visible.
        assert!(
            reply(vec![
                ContentBlock::Thinking {
                    parts: vec![crate::conversation::ReasoningPart::reasoning("pondering")],
                    opaque: None,
                    provider_fields: None,
                },
                ContentBlock::Text {
                    text: "answer".to_string(),
                    provider_fields: None,
                },
            ])
            .has_visible_text()
        );
    }

    fn not_connected(name: &str, required: bool) -> crate::mcp::NotConnected {
        crate::mcp::NotConnected {
            name: name.to_string(),
            required,
            state: crate::mcp::ServerState::Failed {
                error: "boom".to_string(),
                at: std::time::Instant::now(),
                needs: None,
            },
        }
    }

    /// The point of the change: an optional server that is down must not stop the session. A
    /// container without `ida-mcp` should still run every turn that doesn't need IDA.
    #[test]
    fn optional_servers_do_not_gate_the_turn() {
        assert!(gate_on_required_servers(vec![]).is_ok());
        assert!(
            gate_on_required_servers(vec![
                not_connected("ida", false),
                not_connected("exa", false)
            ])
            .is_ok()
        );
    }

    /// The rejection must name the cause, not just "failed": it is the only thing the user sees
    /// when a required server blocks every turn, and the connector's warn fires once and stops.
    #[test]
    fn required_server_gates_the_turn() {
        let error = gate_on_required_servers(vec![not_connected("bridge", true)])
            .expect_err("a required server must gate");
        match error {
            MekaError::McpTurnGated { servers } => {
                assert_eq!(servers.len(), 1);
                assert_eq!(servers[0].0, "bridge");
                // The cause, not the "failed" label: every cause already reads as a failure, so
                // the label would only produce "failed: failed to ...".
                assert_eq!(servers[0].1, "boom");
            }
            other => panic!("expected McpTurnGated, got {other:?}"),
        }
        assert!(
            gate_on_required_servers(vec![crate::mcp::NotConnected {
                name: "slow".to_string(),
                required: true,
                state: crate::mcp::ServerState::Pending,
            }])
            .expect_err("pending required server still gates")
            .to_string()
            .contains("pending")
        );
    }

    /// A mixed fleet gates on the required one and names only it: listing the optional servers
    /// would imply they are the problem.
    #[test]
    fn gate_names_only_the_required_servers() {
        let error = gate_on_required_servers(vec![
            not_connected("ida", false),
            not_connected("bridge", true),
            not_connected("exa", false),
        ])
        .expect_err("a required server must gate even alongside optional ones");
        match error {
            MekaError::McpTurnGated { servers } => {
                let names: Vec<&str> = servers.iter().map(|(n, _)| n.as_str()).collect();
                assert_eq!(names, vec!["bridge"]);
            }
            other => panic!("expected McpTurnGated, got {other:?}"),
        }
    }

    #[test]
    fn a_thinking_only_round_is_nudged_once() {
        // Thinking-only end_turn: nudge once.
        assert!(should_nudge_thinking_only(
            false,
            false,
            &StopReason::EndTurn,
            false
        ));
        // Thinking-only unrecognized reason (e.g. pause_turn): nudge once.
        assert!(should_nudge_thinking_only(
            false,
            false,
            &StopReason::Unknown,
            false,
        ));
        // Already nudged this turn: no second nudge (prevents loops).
        assert!(!should_nudge_thinking_only(
            false,
            false,
            &StopReason::EndTurn,
            true
        ));
        // Visible text present: nothing to recover.
        assert!(!should_nudge_thinking_only(
            false,
            true,
            &StopReason::EndTurn,
            false
        ));
        // Tool calls present: the tool path drives continuation.
        assert!(!should_nudge_thinking_only(
            true,
            false,
            &StopReason::EndTurn,
            false
        ));
        // MaxTokens and Refusal carry their own outcomes; don't retry them.
        assert!(!should_nudge_thinking_only(
            false,
            false,
            &StopReason::MaxTokens,
            false
        ));
        assert!(!should_nudge_thinking_only(
            false,
            false,
            &StopReason::Refusal,
            false,
        ));
    }

    /// The request is the conversation, whole. A cap on the message count is the obvious way to
    /// bound a request, and it was the wrong one: what it dropped had never been summarized, so a
    /// long session forgot its opening brief with nothing on any surface to say so. Driven through
    /// a tool round, since a cap applied only at the turn's start would pass a single-request test.
    #[tokio::test]
    async fn every_request_of_a_turn_carries_the_whole_conversation() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "call-0".to_string(),
                    name: "does_not_exist".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("done"),
        ]));
        let (agent, _store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let mut messages = alternating_turns(150);
        let history = messages.len();

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("work".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");

        let requests = provider.streams();
        assert_eq!(requests.len(), 2, "one tool round and the request after it");
        // The history plus this turn's prompt, then plus the tool call and its result.
        assert_eq!(requests[0].messages.len(), history + 1);
        assert_eq!(requests[1].messages.len(), history + 3);
        for request in &requests {
            assert_eq!(
                request.messages[0].text_content(),
                "question 0",
                "the request opens on the conversation's first message"
            );
        }
    }

    #[tokio::test]
    async fn execution_context_tracks_the_profile_and_host_without_unavailable_task_tools() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("first"),
            text_round("second"),
        ]));
        let registry = crate::tools::ToolRegistry::new();
        registry.enable_background();
        let (mut agent, _store) = agent_with_registry_for_test(provider.clone(), registry).await;
        agent.options.one_shot = true;
        // The fixture's override would stand in for the prompt this test is about.
        agent.options.system_prompt_override = None;
        agent.cells.permission.set_approvals(true);
        let mut conversation = Conversation::new();
        for vision in [false, true] {
            agent.set_provider(crate::provider::ResolvedProfile {
                provider: provider.clone(),
                profile: "test-profile".into(),
                context_window: 200_000,
                vision,
                max_output_tokens: None,
            });
            agent
                .run_turn(
                    &mut conversation,
                    TurnInput::from_parts("continue".into(), Vec::new()).expect("prompt"),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect("turn");
        }
        let requests = provider.streams();
        for (request, vision) in requests.iter().zip([false, true]) {
            let context = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == Role::User)
                .expect("user")
                .wire_text();
            assert!(
                context.contains(if vision {
                    "Image input: enabled"
                } else {
                    "Image input: disabled"
                }),
                "{context}"
            );
            assert!(context.contains("Approvals: off"), "{context}");
            assert!(!context.contains("task_list"), "{context}");
            assert!(!context.contains("task_cancel"), "{context}");
            // The delivery rule is stated once, in the system prompt the turn sent, and names
            // only the task tools the session registered: none.
            let system = &request.system_prompt;
            assert!(system.contains("without another model turn"), "{system}");
            assert!(!system.contains("task_list"), "{system}");
            assert!(!system.contains("task_cancel"), "{system}");
        }
    }

    // ---- The checklist's hold on the turn ----

    /// The three checklist tools on `agent`, sharing its cell and its session, the way the
    /// registry wires them for a real session.
    fn register_checklist_tools(agent: &Agent, store: &Store) {
        let checklist = agent.cells.checklist.clone();
        agent
            .tool_registry
            .register(Arc::new(crate::tools::checklist::ChecklistAddTool {
                checklist: checklist.clone(),
                store: store.clone(),
                site: agent.cells.site(),
            }))
            .expect("register");
        agent
            .tool_registry
            .register(Arc::new(crate::tools::checklist::ChecklistEditTool {
                checklist: checklist.clone(),
                store: store.clone(),
                site: agent.cells.site(),
            }))
            .expect("register");
        agent
            .tool_registry
            .register(Arc::new(crate::tools::checklist::ChecklistReadTool {
                checklist,
                store: store.clone(),
                site: agent.cells.site(),
            }))
            .expect("register");
    }

    fn checklist_call_round(id: &str, name: &str, input: serde_json::Value) -> Vec<MockEvent> {
        vec![
            MockEvent::ToolUseStart {
                id: id.to_string(),
                name: name.to_string(),
            },
            MockEvent::ToolUseEnd { input },
            MockEvent::MessageEnd {
                stop_reason: crate::provider::mock::MockStopReason::ToolUse,
            },
        ]
    }

    fn answer_round(
        text: &str,
        stop_reason: crate::provider::mock::MockStopReason,
    ) -> Vec<MockEvent> {
        vec![
            MockEvent::Text {
                text: text.to_string(),
            },
            MockEvent::MessageEnd { stop_reason },
        ]
    }

    fn checklist_notices(frontend: &crate::frontend::testing::RecordingFrontend) -> Vec<String> {
        frontend
            .events()
            .iter()
            .filter_map(|event| match event {
                FrontendEvent::Notice(notice) if notice.text.starts_with("Checklist:") => {
                    Some(notice.text.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn nudges_in(messages: &Conversation) -> usize {
        messages
            .as_slice()
            .iter()
            .filter(|message| message.is_nudge())
            .count()
    }

    #[test]
    fn the_checklist_rule_binds_a_normal_end_with_open_items_under_the_cap() {
        use crate::provider::StopReason;

        assert!(should_nudge_checklist(false, &StopReason::EndTurn, 1, 0, 0));
        assert!(should_nudge_checklist(
            false,
            &StopReason::Unknown,
            1,
            CHECKLIST_NUDGE_LIMIT - 1,
            CHECKLIST_NUDGES_PER_TURN - 1
        ));
        assert!(
            !should_nudge_checklist(true, &StopReason::EndTurn, 1, 0, 0),
            "a tool round runs"
        );
        assert!(
            !should_nudge_checklist(false, &StopReason::EndTurn, 0, 0, 0),
            "nothing is open"
        );
        assert!(
            !should_nudge_checklist(false, &StopReason::EndTurn, 1, CHECKLIST_NUDGE_LIMIT, 3),
            "the cap on a run"
        );
        assert!(
            !should_nudge_checklist(false, &StopReason::EndTurn, 1, 0, CHECKLIST_NUDGES_PER_TURN),
            "the cap on the turn, whatever the run"
        );
        assert!(!should_nudge_checklist(
            false,
            &StopReason::MaxTokens,
            1,
            0,
            0
        ));
        assert!(!should_nudge_checklist(
            false,
            &StopReason::Refusal,
            1,
            0,
            0
        ));
        assert!(!should_nudge_checklist(
            false,
            &StopReason::ToolUse,
            1,
            0,
            0
        ));
    }

    /// The reply that would have ended the turn is answered with the open items, and the turn
    /// ends only once they are disposed of: the one notice per nudge is what tells a watcher the
    /// turn is still going.
    #[tokio::test]
    async fn a_reply_that_leaves_an_item_open_is_nudged_until_the_item_is_disposed_of() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["write the tests"]}),
            ),
            answer_round("I have planned it.", MockStopReason::EndTurn),
            checklist_call_round(
                "edit-1",
                "checklist_edit",
                serde_json::json!({"id": 1, "status": "completed"}),
            ),
            answer_round("Done.", MockStopReason::EndTurn),
        ]));
        let (mut agent, store) = agent_for_test(provider).await;
        register_checklist_tools(&agent, &store);
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn crate::frontend::Frontend>;
        let mut messages = Conversation::new();

        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("plan and do it".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn ends");

        assert!(matches!(outcome, TurnOutcome {
            stop_reason: StopReason::EndTurn,
            ..
        }));
        assert_eq!(nudges_in(&messages), 1, "{:?}", messages.as_slice());
        let last = messages.as_slice().last().expect("a reply");
        assert_eq!(
            last.text_content(),
            "Done.",
            "the turn ended on the reply after the edit"
        );
        assert_eq!(checklist_notices(&frontend), vec![
            "Checklist: 1 open item, continuing, nudge 1 of 3".to_string()
        ]);
        assert!(agent.cells.checklist.get().items.is_empty());
    }

    /// Three answers in a row that touch no tool end the turn with the item where it is and a
    /// notice saying so; a tool round in between starts the count over.
    #[tokio::test]
    async fn the_cap_ends_a_turn_that_answers_the_nudge_three_times_without_a_tool() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["x"]}),
            ),
            answer_round("one", MockStopReason::EndTurn),
            answer_round("two", MockStopReason::EndTurn),
            checklist_call_round("read-1", "checklist_read", serde_json::json!({})),
            answer_round("three", MockStopReason::EndTurn),
            answer_round("four", MockStopReason::EndTurn),
            answer_round("five", MockStopReason::EndTurn),
            answer_round("six", MockStopReason::EndTurn),
        ]));
        let (mut agent, store) = agent_for_test(provider).await;
        register_checklist_tools(&agent, &store);
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn crate::frontend::Frontend>;
        let mut messages = Conversation::new();

        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("do x".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn ends");

        assert!(matches!(outcome, TurnOutcome {
            stop_reason: StopReason::EndTurn,
            ..
        }));
        // Two nudges, a read that resets the count, three more, then the cap lets "six" stand.
        assert_eq!(nudges_in(&messages), 5, "{:?}", messages.as_slice());
        assert_eq!(
            messages.as_slice().last().expect("a reply").text_content(),
            "six"
        );
        assert_eq!(checklist_notices(&frontend), vec![
            "Checklist: 1 open item, continuing, nudge 1 of 3".to_string(),
            "Checklist: 1 open item, continuing, nudge 2 of 3".to_string(),
            "Checklist: 1 open item, continuing, nudge 1 of 3".to_string(),
            "Checklist: 1 open item, continuing, nudge 2 of 3".to_string(),
            "Checklist: 1 open item, continuing, nudge 3 of 3".to_string(),
            "Checklist: 1 item left open after 3 nudges".to_string(),
        ]);
        assert_eq!(
            agent.cells.checklist.get().items.len(),
            1,
            "left where it was"
        );
    }

    /// A deferral is the honest way to stop: it does not hold the turn, and the nudge never fires.
    #[tokio::test]
    async fn a_deferred_item_does_not_hold_the_turn() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["ask Sam"]}),
            ),
            checklist_call_round(
                "edit-1",
                "checklist_edit",
                serde_json::json!({"id": 1, "status": "deferred", "reason": "waiting on Sam"}),
            ),
            answer_round("Asked; waiting.", MockStopReason::EndTurn),
        ]));
        let (mut agent, store) = agent_for_test(provider).await;
        register_checklist_tools(&agent, &store);
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn crate::frontend::Frontend>;
        let mut messages = Conversation::new();

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("ask Sam".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn ends");

        assert_eq!(nudges_in(&messages), 0, "{:?}", messages.as_slice());
        assert!(checklist_notices(&frontend).is_empty());
        assert_eq!(agent.cells.checklist.get().items.len(), 1);
    }

    /// A task that exited while the deferring turn was still running has reported nothing yet, so
    /// the item keeps waiting and that turn ends without a nudge. Once the outcome has been
    /// delivered the item is open again, and the nudge names the task and how it ended.
    #[tokio::test]
    async fn an_item_deferred_on_a_task_waits_for_its_report_not_its_exit() {
        use crate::{provider::mock::MockStopReason, task::TaskStatus};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["read the build log"]}),
            ),
            checklist_call_round(
                "edit-1",
                "checklist_edit",
                serde_json::json!({
                    "id": 1, "status": "deferred", "reason": "building", "task": "1a2b3c4d"
                }),
            ),
            answer_round("Build started.", MockStopReason::EndTurn),
            answer_round("Noted.", MockStopReason::EndTurn),
            checklist_call_round(
                "edit-2",
                "checklist_edit",
                serde_json::json!({"id": 1, "status": "completed"}),
            ),
            answer_round("Read it.", MockStopReason::EndTurn),
        ]));
        let (mut agent, store) = agent_for_test(provider).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("a session");
        agent.cells.session_id.set(session_id);
        register_checklist_tools(&agent, &store);
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn crate::frontend::Frontend>;
        let task_id = "1a2b3c4d-0000-4000-8000-000000000000";
        store
            .background_store()
            .start_background_task(&crate::task::BackgroundTask {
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
        store
            .background_store()
            .finish_background_task(task_id, TaskStatus::Completed, None, None)
            .await
            .expect("the task ends before the deferral, which the resolver allows");
        let mut messages = Conversation::new();

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("build and read".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the deferring turn ends");
        assert_eq!(
            nudges_in(&messages),
            0,
            "exited but unreported, the task holds nothing: {:?}",
            messages.as_slice()
        );

        store
            .background_store()
            .mark_background_tasks_delivered(&[task_id.to_string()])
            .await
            .expect("the driver stamps the row before the reporting turn");
        let task = store
            .background_store()
            .background_task_by_id(task_id)
            .await
            .expect("read")
            .expect("the row");
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::outcomes(vec![task]),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the reporting turn ends");

        let nudge = messages
            .as_slice()
            .iter()
            .filter_map(|message| message.nudge().map(|(_, text)| text.to_string()))
            .next()
            .expect("the reported task reopened the item");
        assert!(
            nudge.contains("task 1a2b3c4d finished, so this item is open again"),
            "{nudge}"
        );
        assert!(agent.cells.checklist.get().items.is_empty());
    }

    /// The live shape: the item is deferred on a task that is still running, the turn ends, the
    /// task ends, and its outcome opens a turn of its own. A reply in that turn that leaves the
    /// item where it is does not end the turn: the task has ended, so the item is open again.
    #[tokio::test]
    async fn an_outcome_turn_is_nudged_for_the_item_deferred_on_its_task() {
        use crate::{provider::mock::MockStopReason, task::TaskStatus};

        let provider = Arc::new(MockProvider::from_rounds(vec![
            // Turn 1: defer on the running task and stop, which is allowed.
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["report the build result"]}),
            ),
            checklist_call_round(
                "edit-1",
                "checklist_edit",
                serde_json::json!({
                    "id": 1, "status": "deferred", "reason": "building", "task": "1a2b3c4d"
                }),
            ),
            answer_round("Build started.", MockStopReason::EndTurn),
            // Turn 2, opened by the outcome: the model notes it and stops, which is not allowed.
            answer_round("Noted.", MockStopReason::EndTurn),
            checklist_call_round(
                "edit-2",
                "checklist_edit",
                serde_json::json!({"id": 1, "status": "completed"}),
            ),
            answer_round("Reported.", MockStopReason::EndTurn),
        ]));
        let (mut agent, store) = agent_for_test(provider).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("a session");
        agent.cells.session_id.set(session_id);
        register_checklist_tools(&agent, &store);
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn crate::frontend::Frontend>;
        let task_id = "1a2b3c4d-0000-4000-8000-000000000000";
        store
            .background_store()
            .start_background_task(&crate::task::BackgroundTask {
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
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("build and report".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the first turn ends");
        assert_eq!(
            nudges_in(&messages),
            0,
            "deferred on a running task, the item waits"
        );

        store
            .background_store()
            .finish_background_task(task_id, TaskStatus::Completed, Some("ok".to_string()), None)
            .await
            .expect("the task ends");
        store
            .background_store()
            .mark_background_tasks_delivered(&[task_id.to_string()])
            .await
            .expect("the driver stamps the row before the reporting turn");
        let task = store
            .background_store()
            .background_task_by_id(task_id)
            .await
            .expect("read")
            .expect("the row");
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::outcomes(vec![task]),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the outcome turn ends");

        assert_eq!(
            nudges_in(&messages),
            1,
            "the ended task reopened the item: {:?}",
            messages.as_slice()
        );
        assert!(agent.cells.checklist.get().items.is_empty());
    }

    /// The list the model reads is the one the turn's end holds it to. In the turn that reports
    /// the task, `checklist_read` and the list an add or an edit echoes show the item open again,
    /// as the nudge would; before the report, an exited task still holds it, and the deferral's
    /// echo says so.
    #[tokio::test]
    async fn a_report_turn_reads_the_item_deferred_on_its_task_as_open_again() {
        use crate::{provider::mock::MockStopReason, task::TaskStatus};

        let (agent, store, session_id, _frontend) = checklist_agent_with_session(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["read the build log"]}),
            ),
            defer_round("edit-1", 1, "1a2b3c4d"),
            answer_round("Build started.", MockStopReason::EndTurn),
            checklist_call_round("read-1", "checklist_read", serde_json::json!({})),
            checklist_call_round(
                "add-2",
                "checklist_add",
                serde_json::json!({"items": ["tell Sam"]}),
            ),
            checklist_call_round(
                "edit-2",
                "checklist_edit",
                serde_json::json!({"id": 2, "status": "in_progress"}),
            ),
            complete_round("edit-3", 1),
            complete_round("edit-4", 2),
            answer_round("Read it.", MockStopReason::EndTurn),
        ])
        .await;
        start_running_task(&store, session_id, TASK_A).await;
        store
            .background_store()
            .finish_background_task(TASK_A, TaskStatus::Completed, None, None)
            .await
            .expect("the task exits ahead of the deferral");
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("build and read".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the deferring turn ends");
        let task = claim_task(&store, TASK_A).await;
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::outcomes(vec![task]),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the reporting turn ends");

        let result = |call: &str| {
            messages
                .as_slice()
                .iter()
                .flat_map(|message| message.content.iter())
                .find_map(|block| match block {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } if tool_use_id == call => match content.first() {
                        Some(ToolResultContent::Text { text }) => Some(text.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap_or_else(|| panic!("a result for {call}"))
        };
        let waiting = "- 1 (deferred until task 1a2b3c4d reports: building): read the build log";
        assert!(result("edit-1").contains(waiting), "{}", result("edit-1"));
        let reopened = "- 1 (task 1a2b3c4d finished, so this item is open again; was deferred: \
                        building): read the build log";
        for call in ["read-1", "add-2", "edit-2"] {
            assert!(result(call).contains(reopened), "{call}: {}", result(call));
        }
        assert_eq!(nudges_in(&messages), 0, "{:?}", messages.as_slice());
        assert!(agent.cells.checklist.get().items.is_empty());
    }

    /// A running task `task_id` of `session_id`, as a backgrounded call records one.
    async fn start_running_task(store: &Store, session_id: Uuid, task_id: &str) {
        store
            .background_store()
            .start_background_task(&crate::task::BackgroundTask {
                id: task_id.to_string(),
                session_id,
                tool: "shell_execute".to_string(),
                label: "make".to_string(),
                status: crate::task::TaskStatus::Running,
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
    }

    /// Stamp `task_id` delivered and read its row back, the way every host does ahead of the turn
    /// that reports it.
    async fn claim_task(store: &Store, task_id: &str) -> crate::task::BackgroundTask {
        store
            .background_store()
            .mark_background_tasks_delivered(&[task_id.to_string()])
            .await
            .expect("the driver stamps the row before the reporting turn");
        store
            .background_store()
            .background_task_by_id(task_id)
            .await
            .expect("read")
            .expect("the row")
    }

    /// An agent with the checklist tools, a recording frontend and a session of its own, so a
    /// task can be recorded for it.
    async fn checklist_agent_with_session(
        rounds: Vec<Vec<MockEvent>>,
    ) -> (
        Agent,
        Store,
        Uuid,
        Arc<crate::frontend::testing::RecordingFrontend>,
    ) {
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let (mut agent, store) = agent_for_test(provider).await;
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("a session");
        agent.cells.session_id.set(session_id);
        register_checklist_tools(&agent, &store);
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn crate::frontend::Frontend>;
        (agent, store, session_id, frontend)
    }

    fn nudge_text(messages: &Conversation) -> String {
        messages
            .as_slice()
            .iter()
            .filter_map(|message| message.nudge().map(|(_, text)| text.to_string()))
            .next_back()
            .expect("a nudge")
    }

    const TASK_A: &str = "1a2b3c4d-0000-4000-8000-000000000000";
    const TASK_B: &str = "2b3c4d5e-0000-4000-8000-000000000000";

    fn defer_round(id: &str, item: u64, task: &str) -> Vec<MockEvent> {
        checklist_call_round(
            id,
            "checklist_edit",
            serde_json::json!({
                "id": item, "status": "deferred", "reason": "building", "task": task
            }),
        )
    }

    fn complete_round(id: &str, item: u64) -> Vec<MockEvent> {
        checklist_call_round(
            id,
            "checklist_edit",
            serde_json::json!({"id": item, "status": "completed"}),
        )
    }

    /// The task ends after the model has started it and before it defers the item on it, inside
    /// the same turn. The deferral is accepted: the task has exited but not reported, and the
    /// report is what reopens the item, in the turn that carries it.
    #[tokio::test]
    async fn a_task_that_ends_before_the_deferral_in_the_same_turn_is_still_one_to_wait_on() {
        use crate::{provider::mock::MockStopReason, task::TaskStatus};

        let mut deferral = vec![MockEvent::Sleep { ms: 300 }];
        deferral.extend(defer_round("edit-1", 1, "1a2b3c4d"));
        let (agent, store, session_id, _frontend) = checklist_agent_with_session(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["read the build log"]}),
            ),
            deferral,
            answer_round("Build started.", MockStopReason::EndTurn),
            answer_round("Noted.", MockStopReason::EndTurn),
            complete_round("edit-2", 1),
            answer_round("Read it.", MockStopReason::EndTurn),
        ])
        .await;
        start_running_task(&store, session_id, TASK_A).await;
        tokio::spawn({
            let store = store.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                store
                    .background_store()
                    .finish_background_task(TASK_A, TaskStatus::Completed, None, None)
                    .await
                    .expect("the task ends during the model's pause");
            }
        });
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("build and read".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the deferring turn ends");
        let task = store
            .background_store()
            .background_task_by_id(TASK_A)
            .await
            .expect("read")
            .expect("the row");
        assert_eq!(
            task.status,
            TaskStatus::Completed,
            "the task ended inside the turn"
        );
        let item = &agent.cells.checklist.get().items[0];
        assert_eq!(item.status, crate::checklist::ChecklistStatus::Deferred);
        assert_eq!(item.task.as_deref(), Some("1a2b3c4d"));
        assert_eq!(nudges_in(&messages), 0, "{:?}", messages.as_slice());

        let task = claim_task(&store, TASK_A).await;
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::outcomes(vec![task]),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the reporting turn ends");
        assert!(
            nudge_text(&messages).contains("task 1a2b3c4d finished, so this item is open again")
        );
        assert!(agent.cells.checklist.get().items.is_empty());
    }

    /// The task ends after the deferral and before the turn's end. The end-of-turn check sees a
    /// task that has exited and not reported, and holds nothing; the report's turn is the one
    /// held.
    #[tokio::test]
    async fn a_task_that_ends_after_the_deferral_and_before_the_turns_end_holds_nothing_yet() {
        use crate::{provider::mock::MockStopReason, task::TaskStatus};

        let (agent, store, session_id, frontend) = checklist_agent_with_session(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["read the build log"]}),
            ),
            defer_round("edit-1", 1, "1a2b3c4d"),
            vec![
                MockEvent::Sleep { ms: 300 },
                MockEvent::Text {
                    text: "Build started.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            answer_round("Noted.", MockStopReason::EndTurn),
            complete_round("edit-2", 1),
            answer_round("Read it.", MockStopReason::EndTurn),
        ])
        .await;
        start_running_task(&store, session_id, TASK_A).await;
        tokio::spawn({
            let store = store.clone();
            let list = agent.cells.checklist.clone();
            async move {
                // After the deferral, inside the turn: the pause in the last round is where this
                // lands.
                while list
                    .get()
                    .items
                    .first()
                    .and_then(|item| item.task.as_deref())
                    .is_none()
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                store
                    .background_store()
                    .finish_background_task(TASK_A, TaskStatus::Completed, None, None)
                    .await
                    .expect("the task ends after the deferral");
            }
        });
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("build and read".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the deferring turn ends");
        let task = store
            .background_store()
            .background_task_by_id(TASK_A)
            .await
            .expect("read")
            .expect("the row");
        assert_eq!(
            task.status,
            TaskStatus::Completed,
            "the task ended inside the turn"
        );
        assert_eq!(
            nudges_in(&messages),
            0,
            "exited but unreported, it holds nothing: {:?}",
            messages.as_slice()
        );
        assert!(checklist_notices(&frontend).is_empty());

        let task = claim_task(&store, TASK_A).await;
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::outcomes(vec![task]),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the reporting turn ends");
        assert_eq!(nudges_in(&messages), 1);
        assert_eq!(checklist_notices(&frontend), vec![
            "Checklist: 1 open item, continuing, nudge 1 of 3".to_string()
        ]);
        assert!(agent.cells.checklist.get().items.is_empty());
    }

    /// In the turn that reports the task, deferring the item on that task again is refused: the
    /// report has arrived, so the item would be open at once and the nudge would never end. A
    /// new reason states the deferral afresh, off the task, and that ends the turn.
    #[tokio::test]
    async fn re_deferring_on_the_task_that_reported_is_refused_and_a_new_reason_moves_off_it() {
        use crate::{provider::mock::MockStopReason, task::TaskStatus};

        let (agent, store, session_id, frontend) = checklist_agent_with_session(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["report the build result"]}),
            ),
            defer_round("edit-1", 1, "1a2b3c4d"),
            answer_round("Build started.", MockStopReason::EndTurn),
            // The reporting turn: a note, the nudge, a re-deferral on the same task (refused), a
            // bare re-deferral that would keep it (refused), then one with a new reason.
            answer_round("Noted.", MockStopReason::EndTurn),
            defer_round("edit-2", 1, "1a2b3c4d"),
            checklist_call_round(
                "edit-3",
                "checklist_edit",
                serde_json::json!({"id": 1, "status": "deferred"}),
            ),
            checklist_call_round(
                "edit-4",
                "checklist_edit",
                serde_json::json!({"id": 1, "status": "deferred", "reason": "Sam reviews it"}),
            ),
            answer_round("Handed to Sam.", MockStopReason::EndTurn),
        ])
        .await;
        start_running_task(&store, session_id, TASK_A).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("build and report".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the first turn ends");
        store
            .background_store()
            .finish_background_task(TASK_A, TaskStatus::Failed, Some("boom".to_string()), None)
            .await
            .expect("the task fails");
        let task = claim_task(&store, TASK_A).await;
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::outcomes(vec![task]),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the reporting turn ends");

        let refusals = messages
            .as_slice()
            .iter()
            .flat_map(|message| message.content.iter())
            .filter(|block| match block {
                ContentBlock::ToolResult {
                    is_error, content, ..
                } => {
                    *is_error
                        && content.iter().any(|content| match content {
                            crate::conversation::ToolResultContent::Text { text } => {
                                text.contains("failed and has reported")
                            }
                            _ => false,
                        })
                }
                _ => false,
            })
            .count();
        assert_eq!(
            refusals,
            2,
            "named and kept alike: {:?}",
            messages.as_slice()
        );
        assert!(nudge_text(&messages).contains("task 1a2b3c4d failed, so this item is open again"));
        assert_eq!(nudges_in(&messages), 1);
        assert_eq!(checklist_notices(&frontend), vec![
            "Checklist: 1 open item, continuing, nudge 1 of 3".to_string()
        ]);
        let item = &agent.cells.checklist.get().items[0];
        assert_eq!(item.status, crate::checklist::ChecklistStatus::Deferred);
        assert_eq!(item.reason.as_deref(), Some("Sam reviews it"));
        assert_eq!(item.task, None, "off the task, so the turn could end");
    }

    /// An outcome that does not warrant a turn of its own rides the next prompt, and the item
    /// reopens there; the nudge says how the task ended, in the report's own words.
    #[tokio::test]
    async fn an_item_on_a_task_that_was_canceled_or_interrupted_reopens_on_the_prompt_the_report_rides()
     {
        use crate::{provider::mock::MockStopReason, task::TaskStatus};

        for (how, ended) in [
            (Some(TaskStatus::Canceled), "was canceled"),
            (None, "was interrupted"),
        ] {
            let (agent, store, session_id, _frontend) = checklist_agent_with_session(vec![
                checklist_call_round(
                    "add-1",
                    "checklist_add",
                    serde_json::json!({"items": ["report the build result"]}),
                ),
                defer_round("edit-1", 1, "1a2b3c4d"),
                answer_round("Build started.", MockStopReason::EndTurn),
                answer_round("Nothing else.", MockStopReason::EndTurn),
                checklist_call_round(
                    "edit-2",
                    "checklist_edit",
                    serde_json::json!({"id": 1, "status": "canceled", "reason": "no build to report"}),
                ),
                answer_round("Dropped it.", MockStopReason::EndTurn),
            ])
            .await;
            start_running_task(&store, session_id, TASK_A).await;
            let mut messages = Conversation::new();
            agent
                .run_turn(
                    &mut messages,
                    crate::agent::TurnInput::from_parts("build and report".to_string(), Vec::new())
                        .expect("a prompt"),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect("the first turn ends");
            match how {
                Some(status) => store
                    .background_store()
                    .finish_background_task(TASK_A, status, None, None)
                    .await
                    .expect("the user cancels it"),
                None => {
                    store
                        .background_store()
                        .sweep_interrupted_background_tasks(session_id)
                        .await
                        .expect("a later process sweeps it");
                }
            }
            let task = claim_task(&store, TASK_A).await;
            agent
                .run_turn(
                    &mut messages,
                    crate::agent::TurnInput::from_parts("anything else?".to_string(), Vec::new())
                        .expect("a prompt")
                        .riding(vec![task]),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect("the carrying turn ends");
            let nudge = nudge_text(&messages);
            assert!(
                nudge.contains(&format!(
                    "task 1a2b3c4d {ended}, so this item is open again"
                )),
                "{nudge}"
            );
            assert!(agent.cells.checklist.get().items.is_empty());
        }
    }

    /// Two items on two tasks: the report of one reopens its item alone, with the other listed
    /// for reference, and a batch that reports both reopens both.
    #[tokio::test]
    async fn only_the_items_on_the_tasks_that_reported_reopen() {
        use crate::{provider::mock::MockStopReason, task::TaskStatus};

        let (agent, store, session_id, _frontend) = checklist_agent_with_session(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["read log A", "read log B", "read log C"]}),
            ),
            defer_round("edit-1", 1, "1a2b3c4d"),
            defer_round("edit-2", 2, "2b3c4d5e"),
            checklist_call_round(
                "edit-3",
                "checklist_edit",
                serde_json::json!({"id": 3, "status": "deferred", "reason": "after A and B"}),
            ),
            answer_round("Both started.", MockStopReason::EndTurn),
            // A reports alone.
            answer_round("Noted A.", MockStopReason::EndTurn),
            complete_round("edit-4", 1),
            answer_round("Read A.", MockStopReason::EndTurn),
        ])
        .await;
        start_running_task(&store, session_id, TASK_A).await;
        start_running_task(&store, session_id, TASK_B).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("build both".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the deferring turn ends");
        assert_eq!(nudges_in(&messages), 0);

        store
            .background_store()
            .finish_background_task(TASK_A, TaskStatus::Completed, None, None)
            .await
            .expect("A ends");
        let task = claim_task(&store, TASK_A).await;
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::outcomes(vec![task]),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("A's turn ends");
        let nudge = nudge_text(&messages);
        assert!(
            nudge.contains(
                "Open:\n- 1 (task 1a2b3c4d finished, so this item is open again; was deferred: \
                 building): read log A\n\nDeferred, for reference:\n- 2 (deferred until task \
                 2b3c4d5e reports: building): read log B\n- 3 (deferred: after A and B): read \
                 log C\n"
            ),
            "{nudge}"
        );
        let open: Vec<u64> = agent
            .cells
            .checklist
            .get()
            .items
            .iter()
            .map(|item| item.id)
            .collect();
        assert_eq!(open, vec![2, 3], "B and C still wait");
    }

    /// Two tasks reporting in one batch reopen both their items in the one turn.
    #[tokio::test]
    async fn a_batch_of_reports_reopens_every_item_on_them() {
        use crate::{provider::mock::MockStopReason, task::TaskStatus};

        let (agent, store, session_id, _frontend) = checklist_agent_with_session(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["read log A", "read log B"]}),
            ),
            defer_round("edit-1", 1, "1a2b3c4d"),
            defer_round("edit-2", 2, "2b3c4d5e"),
            answer_round("Both started.", MockStopReason::EndTurn),
            answer_round("Noted both.", MockStopReason::EndTurn),
            complete_round("edit-3", 1),
            complete_round("edit-4", 2),
            answer_round("Read both.", MockStopReason::EndTurn),
        ])
        .await;
        start_running_task(&store, session_id, TASK_A).await;
        start_running_task(&store, session_id, TASK_B).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("build both".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the deferring turn ends");
        for (task, status) in [
            (TASK_A, TaskStatus::Completed),
            (TASK_B, TaskStatus::Failed),
        ] {
            store
                .background_store()
                .finish_background_task(task, status, None, None)
                .await
                .expect("ends");
        }
        let batch = vec![
            claim_task(&store, TASK_A).await,
            claim_task(&store, TASK_B).await,
        ];
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::outcomes(batch),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the batch's turn ends");
        let nudge = nudge_text(&messages);
        assert!(
            nudge.contains("(task 1a2b3c4d finished, so this item is open again;"),
            "{nudge}"
        );
        assert!(
            nudge.contains("(task 2b3c4d5e failed, so this item is open again;"),
            "{nudge}"
        );
        assert!(!nudge.contains("for reference"), "{nudge}");
        assert!(agent.cells.checklist.get().items.is_empty());
    }

    /// A tool round between two nudges resets the run the cap counts, which a round that only
    /// reads the list would otherwise turn into a turn that never ends. The bound on the turn
    /// ends it after nine, and the notice names that bound.
    #[tokio::test]
    async fn a_tool_round_between_every_two_nudges_does_not_buy_more_than_nine_in_a_turn() {
        use crate::provider::mock::MockStopReason;

        let mut rounds = vec![checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["write the tests"]}),
        )];
        for nudge in 0..CHECKLIST_NUDGES_PER_TURN {
            rounds.push(answer_round("Done.", MockStopReason::EndTurn));
            rounds.push(checklist_call_round(
                &format!("read-{nudge}"),
                "checklist_read",
                serde_json::json!({}),
            ));
        }
        rounds.push(answer_round("Done.", MockStopReason::EndTurn));
        // One more than the turn may use: a loop that got here would take it.
        rounds.push(answer_round("Still done.", MockStopReason::EndTurn));
        let (agent, _store, _session_id, frontend) = checklist_agent_with_session(rounds).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("plan and do it".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn ends");
        assert_eq!(nudges_in(&messages), CHECKLIST_NUDGES_PER_TURN as usize);
        let notices = checklist_notices(&frontend);
        assert_eq!(
            notices.len(),
            CHECKLIST_NUDGES_PER_TURN as usize + 1,
            "{notices:?}"
        );
        assert!(
            notices[..CHECKLIST_NUDGES_PER_TURN as usize]
                .iter()
                .all(|notice| notice == "Checklist: 1 open item, continuing, nudge 1 of 3"),
            "every run was reset by the read: {notices:?}"
        );
        assert_eq!(
            notices[CHECKLIST_NUDGES_PER_TURN as usize],
            "Checklist: 1 item left open after 9 nudges this turn"
        );
        assert_eq!(agent.cells.checklist.get().items.len(), 1);
        assert_eq!(
            messages
                .as_slice()
                .last()
                .map(Message::text_content)
                .as_deref(),
            Some("Done."),
            "the turn ended on the reply after the ninth nudge"
        );
    }

    /// A session whose items were all disposed of has a list with a counter and no items; read
    /// back on open, that is nothing to show and nothing to announce, where a list with items is
    /// owed to the surface that was not there when they were added.
    #[tokio::test]
    async fn a_list_read_back_is_announced_only_when_it_has_items_to_show() {
        let (agent, store, _session_id, frontend) = checklist_agent_with_session(Vec::new()).await;
        drop(store);
        let mut emptied = Conversation::new();
        emptied.append(Message::user("plan"));
        emptied.append(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "add-1".to_string(),
                name: "checklist_add".to_string(),
                input: serde_json::json!({"items": ["a"]}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        });
        emptied.append(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "add-1".to_string(),
                content: vec![crate::conversation::ToolResultContent::Text {
                    text: "ok".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        });
        emptied.append(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "edit-1".to_string(),
                name: "checklist_edit".to_string(),
                input: serde_json::json!({"id": 1, "status": "completed"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        });
        emptied.append(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "edit-1".to_string(),
                content: vec![crate::conversation::ToolResultContent::Text {
                    text: "ok".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        });
        agent.hydrate_checklist(&emptied).await;
        let announced = || {
            frontend
                .events()
                .iter()
                .filter(|event| matches!(event, FrontendEvent::ChecklistUpdated { .. }))
                .count()
        };
        assert_eq!(announced(), 0, "an emptied list is nothing to show");

        let mut open = Conversation::new();
        open.append(Message::user("plan"));
        open.append(emptied.as_slice()[1].clone());
        open.append(emptied.as_slice()[2].clone());
        agent.hydrate_checklist(&open).await;
        assert_eq!(announced(), 1, "a list with an item is owed to the surface");
        agent.hydrate_checklist(&open).await;
        assert_eq!(announced(), 1, "and not twice for the same list");
    }

    /// A stop with its own outcome is never answered with the list: the turn ends on its own terms.
    #[tokio::test]
    async fn a_token_limit_stop_is_not_nudged() {
        use crate::provider::mock::MockStopReason;

        let provider = Arc::new(MockProvider::from_rounds(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["x"]}),
            ),
            answer_round("cut sh", MockStopReason::MaxTokens),
        ]));
        let (mut agent, store) = agent_for_test(provider).await;
        register_checklist_tools(&agent, &store);
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn crate::frontend::Frontend>;
        let mut messages = Conversation::new();

        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("do x".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn ends");

        assert!(matches!(outcome, TurnOutcome {
            stop_reason: StopReason::MaxTokens,
            ..
        }));
        assert_eq!(nudges_in(&messages), 0);
        assert!(checklist_notices(&frontend).is_empty());
    }

    /// A turn starts from what the log records, not from what the cell happened to hold: a
    /// session made resident, a rewind on another host and a worker's follow-up all arrive this
    /// way.
    #[tokio::test]
    async fn a_turn_reads_the_checklist_back_from_the_conversation_it_starts_on() {
        use crate::{
            conversation::{Event, Role},
            provider::mock::MockStopReason,
        };

        let provider = Arc::new(MockProvider::from_rounds(vec![
            answer_round("Still on it.", MockStopReason::EndTurn),
            checklist_call_round(
                "edit-1",
                "checklist_edit",
                serde_json::json!({"id": 1, "status": "completed"}),
            ),
            answer_round("Done.", MockStopReason::EndTurn),
        ]));
        let (mut agent, store) = agent_for_test(provider).await;
        register_checklist_tools(&agent, &store);
        let frontend = Arc::new(crate::frontend::testing::RecordingFrontend::new());
        agent.cells.frontend = Arc::clone(&frontend) as Arc<dyn crate::frontend::Frontend>;
        // The log of an earlier process: an item added, the turn ended; the cell knows nothing.
        let mut messages = Conversation::from_events(vec![
            Event::Append(Message::user("plan")),
            Event::Append(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "add-0".to_string(),
                    name: "checklist_add".to_string(),
                    input: serde_json::json!({"items": ["finish the report"]}),
                    unparsed: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            }),
            Event::Append(Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "add-0".to_string(),
                    content: vec![crate::conversation::ToolResultContent::Text {
                        text: "Added with ids 1.".to_string(),
                    }],
                    is_error: false,
                    display: None,
                }],
                provider_fields: None,
            }),
            Event::Append(Message::assistant_text("Planned.")),
        ]);
        assert!(
            agent.cells.checklist.get().items.is_empty(),
            "the cell starts cold"
        );

        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("carry on".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn ends");

        assert_eq!(nudges_in(&messages), 1, "the recovered item held the turn");
        assert!(agent.cells.checklist.get().items.is_empty());
    }

    // ---- The screen, live and on a replay of the log ----
    //
    // Every round of review found the screen drawing a session one way live and another once it
    // was resumed. These run real turns, draw each event on the screen's transcript as it arrives,
    // then read the session's log back as the screen does when it opens one, and set the two side
    // by side.

    use crate::host::tui::model::{Item, RanUnder, Transcript};

    /// The screen's transcript, as a frontend: every event applied as the screen applies it.
    struct LiveScreen(Arc<std::sync::Mutex<Transcript>>);

    #[async_trait::async_trait]
    impl crate::frontend::Frontend for LiveScreen {
        async fn emit(&self, event: FrontendEvent) {
            self.0.lock().expect("the transcript").apply(event);
        }

        async fn request_permission(
            &self,
            _request: crate::frontend::PermissionRequest,
        ) -> crate::frontend::PermissionOutcome {
            crate::frontend::PermissionOutcome::Allow
        }
    }

    fn screen_settings() -> crate::host::tui::model::Settings {
        crate::host::tui::model::Settings {
            show_session_id_on_create: false,
            turn_end_summary: crate::config::TurnEndFact::DEFAULT_SUMMARY.to_vec(),
            fold_steps: true,
            expand_streaming_thinking: false,
            prompt_padding: crate::config::PromptPadding::Full,
        }
    }

    /// The screen's prompt for words typed while nothing runs, drawn as Enter draws it.
    fn typed(text: &str) -> Item {
        Item::Prompt {
            text: text.to_string(),
            class: None,
            inbox_id: None,
            delivered: true,
            ran_under: RanUnder::Pending,
        }
    }

    /// What a transcript shows, an item to a line, in the terms the live screen and a replay must
    /// agree on: what was said and by whom, how each call ended and what it recorded, and what
    /// runs under what. Left out is what the host says on its own account, a call's streamed
    /// output, a closing row's clock, and the counts a nudge's row carries, which the log does not
    /// record and the replay says in the words it can; see [`without_live_news`] for the rest.
    fn drawn_shape(transcript: &Transcript) -> Vec<String> {
        transcript
            .drawn()
            .filter_map(|entry| {
                let within = if entry.compaction.is_some() { "  " } else { "" };
                let line = match &entry.item {
                    Item::Prompt {
                        text,
                        class,
                        delivered,
                        ran_under,
                        ..
                    } => format!("prompt {text:?} {class:?} delivered={delivered} {ran_under:?}"),
                    Item::Text { text, .. } => format!("text {text:?}"),
                    Item::Thinking { text, ended, .. } => {
                        format!("thinking {text:?} ended={ended}")
                    }
                    Item::ToolCall {
                        name,
                        input,
                        state,
                        result,
                        result_images,
                        change,
                        exit_code,
                        ..
                    } => format!(
                        "call {name} {input:?} {state:?} {result:?} images={result_images} \
                         {change:?} exit={exit_code:?}"
                    ),
                    Item::Notice { text, .. }
                        if text.starts_with("Checklist: ") && text.contains("continuing") =>
                    {
                        "nudge".to_string()
                    }
                    Item::Notice { level, text } => format!("notice {level:?} {text}"),
                    Item::Checklist { items } => format!("checklist {items:?}"),
                    Item::Compaction {
                        headline,
                        departures,
                    } => format!("compaction {headline} {departures:?}"),
                    Item::CompactionSummary { text } => format!("summary {text:?}"),
                    Item::TurnEnd(text) => format!(
                        "turn end {}",
                        text.split_whitespace().next().unwrap_or_default()
                    ),
                    Item::Image(_) => "image".to_string(),
                    Item::Banner { .. }
                    | Item::SessionId { .. }
                    | Item::Log { .. }
                    | Item::Error(_)
                    | Item::ShellOutput(_) => return None,
                };
                Some(format!("{within}{line}"))
            })
            .collect()
    }

    /// `shape` without the rows only the live screen says, news as it happens that the log does
    /// not record: the cut of an answer an interrupt made.
    fn without_live_news(shape: Vec<String>) -> Vec<String> {
        shape
            .into_iter()
            .filter(|line| !line.starts_with("notice Info Interrupted the answer"))
            .collect()
    }

    /// The session's log read back as the screen reads it when it opens the session: its turns,
    /// its tasks, what its rewinds took, then its last page.
    async fn replayed(store: &Store, session_id: Uuid) -> Transcript {
        let mut transcript = Transcript::new(screen_settings());
        transcript.set_turn_records(
            store
                .turn_store()
                .load_turns(session_id)
                .await
                .expect("turns"),
        );
        let log_end = store.last_log_row(session_id).await.expect("the log's end");
        transcript.set_log_end(log_end);
        transcript.remember_background_tasks(
            store
                .background_store()
                .list_background_tasks(session_id)
                .await
                .expect("tasks"),
        );
        transcript.set_rewound(store.rewound(session_id).await.expect("rewinds"));
        let page = store
            .log_page_before(
                session_id,
                log_end.map(|end| end + 1),
                crate::host::tui::model::HISTORY_PAGE_ROWS,
            )
            .await
            .expect("the last page");
        transcript.load_page_above(page);
        transcript
    }

    /// The live screen `agent` draws on, and the step that closes a turn as the host's word that
    /// it is done does.
    fn watch(agent: &mut Agent) -> Arc<std::sync::Mutex<Transcript>> {
        let live = Arc::new(std::sync::Mutex::new(Transcript::new(screen_settings())));
        agent.cells.frontend = Arc::new(LiveScreen(Arc::clone(&live)));
        live
    }

    fn done(live: &std::sync::Mutex<Transcript>) {
        let mut screen = live.lock().expect("the transcript");
        screen.flush_turn_end();
        screen.settle_unopened_prompts();
    }

    /// Run each prompt as a turn the screen sends, typed while nothing runs.
    async fn typed_turns(
        agent: &Agent,
        live: &std::sync::Mutex<Transcript>,
        messages: &mut Conversation,
        prompts: &[&str],
    ) {
        for prompt in prompts {
            live.lock().expect("the transcript").push(typed(prompt));
            agent
                .run_turn(
                    messages,
                    crate::agent::TurnInput::from_parts(prompt.to_string(), Vec::new())
                        .expect("a prompt"),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect("the turn runs");
            done(live);
        }
    }

    /// Assert that what the live screen drew is what a replay of the log draws, but for the news
    /// only the live screen says, and that the live screen reloaded in place, as a rewind or a
    /// fork reloads it, draws exactly what a replay does, that news let go.
    async fn assert_replays_as_drawn(
        agent: &Agent,
        store: &Store,
        live: &std::sync::Mutex<Transcript>,
    ) {
        let session_id = agent.session_id().expect("a session");
        let drawn = without_live_news(drawn_shape(&live.lock().expect("the transcript")));
        let replay = drawn_shape(&replayed(store, session_id).await);
        assert!(!drawn.is_empty(), "the run drew nothing");
        assert_eq!(
            drawn, replay,
            "a resumed session reads as the live one did\nlive: {drawn:#?}\nreplay: {replay:#?}"
        );
        let log_end = store.last_log_row(session_id).await.expect("the log's end");
        let turns = store
            .turn_store()
            .load_turns(session_id)
            .await
            .expect("turns");
        let rewound = store.rewound(session_id).await.expect("rewinds");
        let page = store
            .log_page_before(
                session_id,
                log_end.map(|end| end + 1),
                crate::host::tui::model::HISTORY_PAGE_ROWS,
            )
            .await
            .expect("the last page");
        let reloaded = {
            let mut screen = live.lock().expect("the transcript");
            screen.reset(log_end);
            screen.set_turn_records(turns);
            screen.set_rewound(rewound);
            screen.load_page_above(page);
            drawn_shape(&screen)
        };
        assert_eq!(
            reloaded, replay,
            "a reload draws the log once, as a replay does\nreloaded: {reloaded:#?}"
        );
    }

    /// A tool that returns what it was given, for a round that only has to complete.
    struct Echo;

    #[async_trait::async_trait]
    impl crate::tools::Tool for Echo {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "echo".to_string(),
                description: "test".to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}}
                }),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            input: serde_json::Value,
            _context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            Ok(crate::tools::ToolOutput::text(
                format!("echoed {}", input["text"]),
                false,
            ))
        }
    }

    /// A tool that stands in for the person typing a steer on the screen while it runs: it
    /// enqueues the item and draws it as the screen does when it enqueues one.
    struct ScreenSteer {
        store: Store,
        live: Arc<std::sync::Mutex<Transcript>>,
    }

    #[async_trait::async_trait]
    impl crate::tools::Tool for ScreenSteer {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "screen_steer".to_string(),
                description: "test".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            let session_id = context.session_id.expect("a tool runs inside a session");
            let enqueued = self
                .store
                .inbox_store()
                .enqueue(NewInboxItem::from_parts(
                    session_id,
                    InboxClass::Steer,
                    None,
                    "and the tests",
                )?)
                .await?;
            self.live
                .lock()
                .expect("the transcript")
                .push(Item::Prompt {
                    text: "and the tests".to_string(),
                    class: Some(InboxClass::Steer),
                    inbox_id: Some(enqueued.id),
                    delivered: false,
                    ran_under: RanUnder::Pending,
                });
            Ok(crate::tools::ToolOutput::text("ran".to_string(), false))
        }
    }

    fn call(id: &str, name: &str, input: serde_json::Value) -> Vec<MockEvent> {
        vec![
            MockEvent::ToolUseStart {
                id: id.to_string(),
                name: name.to_string(),
            },
            MockEvent::ToolUseEnd { input },
        ]
    }

    fn tool_round(calls: Vec<Vec<MockEvent>>) -> Vec<MockEvent> {
        let mut round: Vec<MockEvent> = calls.into_iter().flatten().collect();
        round.push(MockEvent::MessageEnd {
            stop_reason: crate::provider::mock::MockStopReason::ToolUse,
        });
        round
    }

    /// Thinking, a round of calls, an answer, over two turns: drawn live as a replay draws them.
    #[tokio::test]
    async fn thinking_calls_and_answers_replay_as_drawn() {
        let mut thinking_round = vec![
            MockEvent::ThinkingDelta {
                text: "Looking first.".to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::Text {
                text: "Let me look.".to_string(),
            },
        ];
        thinking_round.extend(tool_round(vec![
            call("c1", "echo", serde_json::json!({"text": "one"})),
            call("c2", "echo", serde_json::json!({"text": "two"})),
        ]));
        let provider = Arc::new(MockProvider::from_rounds(vec![
            thinking_round,
            text_round("Both said."),
            text_round("Second answer."),
        ]));
        let registry = crate::tools::ToolRegistry::new();
        registry.register(Arc::new(Echo)).expect("register");
        let (mut agent, store) = agent_with_registry_for_test(provider, registry).await;
        let live = watch(&mut agent);
        let mut messages = Conversation::new();
        typed_turns(&agent, &live, &mut messages, &["look at both", "and again"]).await;
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// What arrives at a round boundary, a background task's report and a steer another client
    /// posted, is drawn where it lands and in the order it is stored.
    #[tokio::test]
    async fn a_report_and_a_steer_at_a_boundary_replay_as_drawn() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let store = Store::for_test().await;
        let registry = crate::tools::ToolRegistry::new();
        registry.enable_background();
        registry
            .register(Arc::new(crate::tools::DetachableForTest(Arc::new(
                GatedFixture(gate.clone()),
            ))))
            .expect("register");
        registry
            .register(Arc::new(AwaitFinished {
                gate,
                store: store.clone(),
            }))
            .expect("register");
        registry
            .register(Arc::new(EnqueueWhileRunning {
                store: store.clone(),
                class: InboxClass::Steer,
                body: "also this",
            }))
            .expect("register");
        let provider = Arc::new(MockProvider::from_rounds(vec![
            background_round("cargo test"),
            tool_round(vec![
                call("c2", "enqueue_while_running", serde_json::json!({})),
                call("c3", "await_finished", serde_json::json!({})),
            ]),
            text_round("Both in."),
        ]));
        let mut agent = build_test_agent(provider, registry, &store);
        agent.enable_background_for_test(2);
        let live = watch(&mut agent);
        let mut messages = Conversation::new();
        typed_turns(&agent, &live, &mut messages, &["run the suite"]).await;
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// A steer the screen drew when it was typed is the turn's once the turn takes it, and reads
    /// as the replay draws it, delivered under the turn's level.
    #[tokio::test]
    async fn a_steer_typed_on_the_screen_replays_as_drawn() {
        let store = Store::for_test().await;
        let provider = Arc::new(MockProvider::from_rounds(vec![
            tool_round(vec![call("c1", "screen_steer", serde_json::json!({}))]),
            text_round("With the tests."),
        ]));
        let registry = crate::tools::ToolRegistry::new();
        let mut agent = build_test_agent(provider, registry, &store);
        let live = watch(&mut agent);
        agent
            .tool_registry
            .register(Arc::new(ScreenSteer {
                store: store.clone(),
                live: Arc::clone(&live),
            }))
            .expect("register");
        let mut messages = Conversation::new();
        typed_turns(&agent, &live, &mut messages, &["write it"]).await;
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// A checklist built, a reply that leaves it open, the nudge, the edit that closes it: the
    /// lists and the nudge are drawn where a replay draws them.
    #[tokio::test]
    async fn a_checklist_and_its_nudge_replay_as_drawn() {
        use crate::provider::mock::MockStopReason;
        let provider = Arc::new(MockProvider::from_rounds(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["write the tests"]}),
            ),
            answer_round("I have planned it.", MockStopReason::EndTurn),
            checklist_call_round(
                "edit-1",
                "checklist_edit",
                serde_json::json!({"id": 1, "status": "completed"}),
            ),
            answer_round("Done.", MockStopReason::EndTurn),
        ]));
        let (mut agent, store) = agent_for_test(provider).await;
        register_checklist_tools(&agent, &store);
        let live = watch(&mut agent);
        let mut messages = Conversation::new();
        typed_turns(&agent, &live, &mut messages, &["plan and do it"]).await;
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// A followup typed while a turn runs waits on the screen, and once sent opens the next turn
    /// where a replay draws that turn's prompt.
    #[tokio::test]
    async fn a_followup_replays_as_drawn() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            tool_round(vec![call("c1", "echo", serde_json::json!({"text": "one"}))]),
            text_round("First."),
            text_round("Second."),
        ]));
        let registry = crate::tools::ToolRegistry::new();
        registry.register(Arc::new(Echo)).expect("register");
        let (mut agent, store) = agent_with_registry_for_test(provider, registry).await;
        let live = watch(&mut agent);
        let mut messages = Conversation::new();
        // Typed during the first turn: the screen holds it, drawn waiting where it was typed.
        live.lock().expect("the transcript").push(typed("first"));
        let waiting = live.lock().expect("the transcript").push(Item::Prompt {
            text: "then this".to_string(),
            class: Some(InboxClass::Followup),
            inbox_id: None,
            delivered: false,
            ran_under: RanUnder::Pending,
        });
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("first".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the first turn runs");
        done(&live);
        live.lock()
            .expect("the transcript")
            .send_followup(waiting, "then this".to_string());
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("then this".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the second turn runs");
        done(&live);
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// A compaction between turns is drawn where a replay draws its boundary, in the same words,
    /// with the turns it replaced still above it.
    #[tokio::test]
    async fn a_compaction_between_turns_replays_as_drawn() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("First answer."),
            text_round("Second answer."),
            text_round("A summary of both."),
            text_round("After it."),
        ]));
        let (mut agent, store) = agent_that_compacts_for_test(provider).await;
        let live = watch(&mut agent);
        let mut messages = Conversation::new();
        typed_turns(&agent, &live, &mut messages, &["one", "two"]).await;
        agent
            .compact_session(
                &mut messages,
                crate::session::CompactRequest::new(crate::conversation::CompactionTrigger::Manual),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect("the compaction");
        done(&live);
        typed_turns(&agent, &live, &mut messages, &["three"]).await;
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// A turn that fails after the compaction it ran on its way in spent tokens persists the
    /// session's counters with that spend, as its row records it, so a resume's `/status` agrees
    /// with the turn rows.
    #[tokio::test]
    async fn a_failed_turn_persists_the_spend_of_its_compaction() {
        let spent = |input_tokens: u64, text: &str| {
            let mut round = vec![MockEvent::Usage { input_tokens }];
            round.extend(text_round(text));
            round
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            spent(10, "First answer."),
            spent(500, "A summary on the way in."),
            vec![MockEvent::Fail {
                message: "boom".to_string(),
            }],
        ]));
        let (agent, store) = agent_that_compacts_for_test(provider).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("one".to_string(), Vec::new()).expect("prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("first");
        agent.cells().record_context_tokens(190_000);
        let failed = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("two".to_string(), Vec::new()).expect("prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        assert!(failed.is_err(), "{failed:?}");
        let session = agent.session_id().expect("a session");
        let rows: u64 = store
            .turn_store()
            .load_turns(session)
            .await
            .expect("rows")
            .iter()
            .map(|row| row.usage.input_tokens)
            .sum();
        let persisted = store
            .load_session_stats(session)
            .await
            .expect("stats")
            .input_tokens;
        assert_eq!((rows, persisted), (510, 510));
    }

    /// A turn whose items were all withdrawn while it started, after the compaction it ran on its
    /// way in, still has a row: the one that compaction's boundary names, with its spend.
    #[tokio::test]
    async fn a_turn_left_with_nothing_to_say_keeps_the_row_its_compaction_names() {
        use crate::store::inbox::{InboxClass, NewInboxItem};
        let spent = |input_tokens: u64, text: &str| {
            let mut round = vec![MockEvent::Usage { input_tokens }];
            round.extend(text_round(text));
            round
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            spent(10, "First answer."),
            spent(500, "A summary on the way in."),
        ]));
        let (agent, store) = agent_that_compacts_for_test(provider).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::from_parts("one".to_string(), Vec::new()).expect("prompt"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("first");
        let session = agent.session_id().expect("a session");
        let inbox = store.inbox_store();
        let item = inbox
            .enqueue(
                NewInboxItem::from_parts(
                    session,
                    InboxClass::Steer,
                    Some("test".to_string()),
                    "never mind",
                )
                .expect("item"),
            )
            .await
            .expect("enqueue")
            .id;
        let waiting = inbox
            .take_pending(session, &[], chrono::Utc::now())
            .await
            .expect("pending");
        inbox.withdraw(item, None, None).await.expect("withdraw");
        agent.cells().record_context_tokens(190_000);
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(waiting).expect("items"),
                crate::agent::TurnCancellation::new(),
            )
            .await;
        assert!(
            matches!(outcome, Err(MekaError::EmptyPrompt)),
            "{outcome:?}"
        );
        let rows = store.turn_store().load_turns(session).await.expect("rows");
        let spent_on_rows: u64 = rows.iter().map(|row| row.usage.input_tokens).sum();
        assert_eq!(spent_on_rows, 510);
        let named: Vec<Option<Uuid>> = store
            .history_page(session, crate::store::HistoryEdge::Before(None), 100)
            .await
            .expect("the history")
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, crate::store::HistoryKind::Compaction { .. }))
            .map(|entry| entry.turn_id)
            .collect();
        assert!(
            named
                .iter()
                .all(|turn| turn.is_some_and(|turn| rows.iter().any(|row| row.id == turn))),
            "every compaction names a turn on record: {named:?}"
        );
    }

    /// A turn's row is everything the turn spent, the compaction it ran on its way in included, and
    /// a compaction between turns is a row of its own that its boundary names; the session's
    /// record counts and sums the rows.
    #[tokio::test]
    async fn every_compaction_is_spent_on_a_turn_row() {
        use crate::turn::{TurnSource, TurnStatus};
        let spent = |input_tokens: u64, text: &str| {
            let mut round = vec![MockEvent::Usage { input_tokens }];
            round.extend(text_round(text));
            round
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            spent(10, "First answer."),
            spent(700, "A summary between turns."),
            spent(20, "Second answer."),
            spent(500, "A summary on the way in."),
            spent(30, "Third answer."),
        ]));
        let (agent, store) = agent_that_compacts_for_test(provider).await;
        let mut messages = Conversation::new();
        let turn = async |agent: &Agent, messages: &mut Conversation, prompt: &str| {
            agent
                .run_turn(
                    messages,
                    crate::agent::TurnInput::from_parts(prompt.to_string(), Vec::new())
                        .expect("a prompt"),
                    crate::agent::TurnCancellation::new(),
                )
                .await
                .expect("the turn runs");
        };
        turn(&agent, &mut messages, "one").await;
        agent
            .compact_session(
                &mut messages,
                crate::session::CompactRequest::new(crate::conversation::CompactionTrigger::Manual),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect("the compaction");
        assert_eq!(
            agent.current_turn(),
            None,
            "the compaction's turn has ended"
        );
        let session = agent.session_id().expect("a session");
        assert_eq!(
            store
                .load_session_stats(session)
                .await
                .expect("the counters")
                .input_tokens,
            710,
            "the compaction's end persists the counters, as a turn's does"
        );
        turn(&agent, &mut messages, "two").await;
        // Past the ceiling, so the next turn compacts on its way in.
        agent.cells().record_context_tokens(190_000);
        turn(&agent, &mut messages, "three").await;

        let rows = store.turn_store().load_turns(session).await.expect("rows");
        let said: Vec<(TurnSource, Option<TurnStatus>, u64)> = rows
            .iter()
            .map(|row| (row.source, row.status, row.usage.input_tokens))
            .collect();
        assert_eq!(said, [
            (TurnSource::Client, Some(TurnStatus::Succeeded), 10),
            (TurnSource::Compaction, Some(TurnStatus::Succeeded), 700),
            (TurnSource::Client, Some(TurnStatus::Succeeded), 20),
            (TurnSource::Client, Some(TurnStatus::Succeeded), 530),
        ]);
        let history = store
            .history_page(session, crate::store::HistoryEdge::Before(None), 100)
            .await
            .expect("the history");
        let compactions: Vec<Option<Uuid>> = history
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, crate::store::HistoryKind::Compaction { .. }))
            .map(|entry| entry.turn_id)
            .collect();
        assert_eq!(compactions, [Some(rows[1].id), Some(rows[3].id)]);
        let record = store
            .session_info(session)
            .await
            .expect("read")
            .expect("the session");
        assert_eq!(
            (record.turn_count, record.usage.input_tokens),
            (4, 1260),
            "the record is its rows"
        );
    }

    /// A scheduled fire and an invocation open turns nobody typed: each is said as the stage
    /// direction a replay says, the invocation's words under it.
    #[tokio::test]
    async fn a_fire_and_an_invocation_replay_as_drawn() {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            text_round("Checked."),
            text_round("Ran the skill."),
        ]));
        let (mut agent, store) = agent_for_test(provider).await;
        let live = watch(&mut agent);
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        let now = chrono::Utc::now();
        store
            .schedule_store()
            .queue_fire_for_test(session_id, "check the build", crate::inbox::Fire {
                schedule_id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
                gate_output: None,
                occurrences: 1,
                due_at: now,
                fired_at: now,
            })
            .await
            .expect("queue the fire");
        let fires = store
            .inbox_store()
            .take_pending(session_id, &[], now)
            .await
            .expect("pending");
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::inbox(fires).expect("a fire"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the fire runs");
        done(&live);
        agent
            .run_turn(
                &mut messages,
                crate::agent::TurnInput::sent(
                    vec![ContentBlock::Invocation {
                        kind: crate::conversation::InvocationKind::Skill,
                        name: "release".to_string(),
                        directive: "for 0.88".to_string(),
                        text: "[Skill: release]\nsteps\n\nfor 0.88".to_string(),
                    }],
                    Vec::new(),
                )
                .expect("an invocation"),
                crate::agent::TurnCancellation::new(),
            )
            .await
            .expect("the invocation runs");
        done(&live);
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// A checklist call and a steer in one batch: the list the batch left is drawn after its
    /// results and ahead of the steer that rode them, as a replay draws the message.
    #[tokio::test]
    async fn a_batch_s_checklist_and_a_steer_behind_it_replay_as_drawn() {
        let store = Store::for_test().await;
        let registry = crate::tools::ToolRegistry::new();
        registry
            .register(Arc::new(EnqueueWhileRunning {
                store: store.clone(),
                class: InboxClass::Steer,
                body: "and the docs",
            }))
            .expect("register");
        let provider = Arc::new(MockProvider::from_rounds(vec![
            tool_round(vec![
                call(
                    "add-1",
                    "checklist_add",
                    serde_json::json!({"items": ["write the tests"]}),
                ),
                call("c2", "enqueue_while_running", serde_json::json!({})),
            ]),
            complete_round("edit-1", 1),
            text_round("Done, docs too."),
        ]));
        let mut agent = build_test_agent(provider, registry, &store);
        register_checklist_tools(&agent, &store);
        let live = watch(&mut agent);
        let mut messages = Conversation::new();
        typed_turns(&agent, &live, &mut messages, &["plan it"]).await;
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// A steer that arrives while the nudged reply is written rides the nudge: the nudge is said,
    /// then the steer, as a replay of the nudge's message draws them.
    #[tokio::test]
    async fn a_steer_riding_a_nudge_replays_as_drawn() {
        use crate::provider::mock::MockStopReason;
        let (mut agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["write the tests"]}),
            ),
            vec![
                MockEvent::Sleep { ms: 400 },
                MockEvent::Text {
                    text: "I have planned it.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            complete_round("edit-1", 1),
            answer_round("done", MockStopReason::EndTurn),
        ])
        .await;
        register_checklist_tools(&agent, &store);
        let live = watch(&mut agent);
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Steer,
            "and name the file",
            std::time::Duration::from_millis(150),
        );
        let mut messages = Conversation::new();
        typed_turns(&agent, &live, &mut messages, &["work"]).await;
        enqueued.await.expect("enqueued");
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// An interrupt that cuts an answer mid-stream: what had streamed stays as the answer so far,
    /// the message follows it, and the turn answers it, live as on a replay.
    #[tokio::test]
    async fn an_interrupt_that_cuts_an_answer_replays_as_drawn() {
        let (mut agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
            a_stalled_answer("the first half", " and the rest, never sent"),
            text_round("carrying on with your message"),
        ])
        .await;
        let live = watch(&mut agent);
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "stop, do this instead",
            std::time::Duration::from_millis(300),
        );
        let mut messages = Conversation::new();
        typed_turns(&agent, &live, &mut messages, &["work"]).await;
        enqueued.await.expect("enqueued");
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// An interrupt that lands before anything streamed joins the prompt it cut, which the log
    /// then holds once, with the message behind it.
    #[tokio::test]
    async fn an_interrupt_that_joins_its_prompt_replays_as_drawn() {
        let (mut agent, _provider, store, session_id, _frontend) = agent_with_session(vec![
            vec![
                MockEvent::Sleep { ms: 5000 },
                MockEvent::Text {
                    text: "late".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: crate::provider::mock::MockStopReason::EndTurn,
                },
            ],
            text_round("carrying on"),
        ])
        .await;
        let live = watch(&mut agent);
        let enqueued = enqueue_later(
            &store,
            session_id,
            InboxClass::Interrupt,
            "actually, this",
            std::time::Duration::from_millis(300),
        );
        let mut messages = Conversation::new();
        typed_turns(&agent, &live, &mut messages, &["work"]).await;
        enqueued.await.expect("enqueued");
        assert_replays_as_drawn(&agent, &store, &live).await;
    }

    /// A steer typed on the screen while the model still writes the reply before a round of
    /// calls lands after the round's results: drawn where it was typed while it waits, then where
    /// it landed, as a replay of the log draws it.
    #[tokio::test]
    async fn a_steer_typed_during_a_reply_replays_where_it_landed() {
        let mut reply = vec![
            MockEvent::Text {
                text: "Let me look.".to_string(),
            },
            MockEvent::Sleep { ms: 400 },
        ];
        reply.extend(tool_round(vec![call(
            "c1",
            "echo",
            serde_json::json!({"text": "one"}),
        )]));
        let (mut agent, _provider, store, session_id, _frontend) =
            agent_with_session(vec![reply, text_round("With the tests.")]).await;
        agent
            .tool_registry
            .register(Arc::new(Echo))
            .expect("register");
        let live = watch(&mut agent);
        // Typed while the reply streams, before the call is drawn: the screen enqueues it and
        // draws it where the transcript then ends.
        let typed_later = {
            let store = store.clone();
            let live = Arc::clone(&live);
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                let enqueued = store
                    .inbox_store()
                    .enqueue(
                        NewInboxItem::from_parts(
                            session_id,
                            InboxClass::Steer,
                            None,
                            "and the tests",
                        )
                        .expect("item"),
                    )
                    .await
                    .expect("enqueue");
                live.lock().expect("the transcript").push(Item::Prompt {
                    text: "and the tests".to_string(),
                    class: Some(InboxClass::Steer),
                    inbox_id: Some(enqueued.id),
                    delivered: false,
                    ran_under: RanUnder::Pending,
                });
            })
        };
        let mut messages = Conversation::new();
        typed_turns(&agent, &live, &mut messages, &["write it"]).await;
        typed_later.await.expect("typed");
        assert_replays_as_drawn(&agent, &store, &live).await;
    }
}
