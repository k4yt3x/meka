//! One turn of the loop: admission, the streaming rounds against the provider, and what the turn
//! settles to. Everything here runs under a held session lock.

use meka_base::{conversation::PromptRetention, turn::CancelReason};
use meka_tools::session::CompactRequest;

use super::*;

/// How an [`Agent::run_turn`] invocation finished cleanly: the class of its last reply's stop, and
/// on a refusal the model's own words. A stop is `Err(MekaError::Interrupted)` instead, so the
/// success path holds only turns that ran to an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub stop_reason: StopReason,
    /// On a refusal, the words the model refused in: the refusal it returned, else the text it
    /// wrote before the stop. `None` when it wrote nothing.
    pub refusal_text: Option<String>,
}

impl TurnOutcome {
    /// A turn whose last reply stopped as `stop_reason` and carried no refusal.
    pub const fn of(stop_reason: StopReason) -> Self {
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
pub struct InboxTaken(Arc<std::sync::Mutex<Vec<Uuid>>>);

impl InboxTaken {
    /// The ids the opening took, in the order its message carries them.
    pub fn ids(&self) -> Vec<Uuid> {
        meka_base::sync::lock(&self.0).clone()
    }

    fn record(&self, ids: &[Uuid]) {
        *meka_base::sync::lock(&self.0) = ids.to_vec();
    }
}

/// Whether `item`, waiting now, is one of the items `handed_in` to a turn: the same item, or a fire
/// among them under the id an occurrence that joined it has given it since. A join keeps the item's
/// age, so the same schedule and the same `created_at` are the same fire; one queued after the fire
/// handed in was withdrawn is another fire, which the turn was not opened on.
pub fn stands_for_any(
    item: &meka_base::inbox::InboxItem,
    handed_in: &[meka_base::inbox::InboxItem],
) -> bool {
    use meka_base::inbox::InboxOrigin;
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
pub struct TurnInput {
    prompt: Prompt,
    images: Vec<ImageSource>,
    retention: PromptRetention,
    /// Finished background work folded in ahead of the prompt, which the turn holds until the
    /// save of its opening delivers it.
    riding: Vec<meka_base::task::BackgroundTask>,
    /// Inbox items carried after the words. Empty from every host door, and the turn then reads
    /// what is waiting for itself once it knows its session, so no door can forget; a driver
    /// that opens a turn on items it already read hands them over here instead.
    inbox: Vec<meka_base::inbox::InboxItem>,
    /// Where the driver that handed items in is told which the opening took.
    opened_on: InboxTaken,
    /// Who opens the turn. Each door sets its own; a turn opened on fires alone is a schedule's,
    /// since its words are typed by nobody.
    origin: meka_base::turn::TurnSource,
    /// The id the turn's row and every event about it carry. Minted here, and replaced by a host
    /// that announces the turn under an id of its own, so the feed and the rows agree.
    turn_id: Uuid,
    /// Where the turn records what its ending accounts for, for whoever holds a clone of it: a
    /// fresh one unless the caller handed its own in with [`Self::ledger`].
    ledger: crate::ledger::TurnLedger,
    /// The turn's MCP grace, when a claimer waited it out already ([`Self::grace_waited`]).
    grace_waited: Option<GraceWaited>,
}

/// That the MCP grace of a turn was waited out, which [`Agent::ensure_ready_for_turn`] alone
/// makes. The turn's input carries it ([`TurnInput::grace_waited`]), and the turn's admission then
/// checks the servers as they stand without waiting a second grace.
#[derive(Debug)]
pub struct GraceWaited(());

/// What [`Agent::ensure_ready_for_turn`] found.
#[derive(Debug)]
pub enum Readiness {
    /// The grace was waited out, and the servers let a turn start.
    Ready(GraceWaited),
    /// The grace was waited out, and a required server is not connected.
    Refused(GraceWaited, MekaError),
    /// A stop ended the wait, with no grace waited out. The turn's own admission, asked under the
    /// same stop, refuses the turn while a server still connects; once every server has settled
    /// it admits the turn, which opens and stops at the top of its first round.
    Stopped,
}

/// Whether `parts` say anything: a block that is not words, or words that are not blank. The test
/// every constructor of a typed prompt applies.
fn says_something(parts: &[ContentBlock]) -> bool {
    parts.iter().any(|part| match part {
        ContentBlock::Text { text, .. } => !meka_base::text::is_blank(text),
        _ => true,
    })
}

enum Prompt {
    /// What somebody sent, as the blocks the turn's message carries them in: typed words, an
    /// invocation, the resources an editor attached among the words, in the order sent. Empty
    /// for a turn opened on images or inbox items alone.
    Sent(Vec<ContentBlock>),
    Outcomes(Vec<meka_base::task::BackgroundTask>),
}

impl TurnInput {
    /// A typed prompt. Blank text with no image is refused with [`MekaError::EmptyPrompt`]: it
    /// costs a provider round-trip to produce nothing, and the model cannot tell it from a prompt
    /// whose content went missing. This is the one check; no host repeats it ahead of the call.
    pub fn from_parts(prompt: String, images: Vec<ImageSource>) -> meka_base::error::Result<Self> {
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
            opened_on: InboxTaken::default(),
            origin: meka_base::turn::TurnSource::Client,
            turn_id: Uuid::new_v4(),
            ledger: crate::ledger::TurnLedger::default(),
            grace_waited: None,
        })
    }

    /// What was sent as blocks: an editor's words and the resources attached among them in its
    /// order, an invocation from [`meka_base::skills::invocation`] or an MCP prompt. Refused when
    /// it holds nothing but blank words and no image, for the reason [`Self::from_parts`] refuses
    /// blank text.
    pub fn sent(
        parts: Vec<ContentBlock>,
        images: Vec<ImageSource>,
    ) -> meka_base::error::Result<Self> {
        if !says_something(&parts) && images.is_empty() {
            return Err(MekaError::EmptyPrompt);
        }
        Ok(Self {
            prompt: Prompt::Sent(parts),
            images,
            retention: PromptRetention::Keep,
            riding: Vec::new(),
            inbox: Vec::new(),
            opened_on: InboxTaken::default(),
            origin: meka_base::turn::TurnSource::Client,
            turn_id: Uuid::new_v4(),
            ledger: crate::ledger::TurnLedger::default(),
            grace_waited: None,
        })
    }

    /// A turn opened on inbox items alone, by a driver that found the session idle with them
    /// waiting: a schedule's turn when every item is a fire, a peer's otherwise. Refused empty for
    /// the reason [`Self::from_parts`] refuses blank words.
    pub fn inbox(items: Vec<meka_base::inbox::InboxItem>) -> meka_base::error::Result<Self> {
        if items.is_empty() {
            return Err(MekaError::EmptyPrompt);
        }
        let origin = match meka_base::inbox::fired_schedules(&items) {
            Some(_) => meka_base::turn::TurnSource::Schedule,
            None => meka_base::turn::TurnSource::Inbox,
        };
        Ok(Self {
            prompt: Prompt::Sent(Vec::new()),
            images: Vec::new(),
            retention: PromptRetention::Keep,
            riding: Vec::new(),
            inbox: items,
            opened_on: InboxTaken::default(),
            origin,
            turn_id: Uuid::new_v4(),
            ledger: crate::ledger::TurnLedger::default(),
            grace_waited: None,
        })
    }

    /// A batch of outcomes that earned a turn of its own. Always kept: the save of the opening
    /// stamps the rows delivered, and they are handed out again only if the turn is refused
    /// before it opens or cannot store them.
    pub fn outcomes(outcomes: Vec<meka_base::task::BackgroundTask>) -> Self {
        Self {
            prompt: Prompt::Outcomes(outcomes),
            images: Vec::new(),
            retention: PromptRetention::Keep,
            riding: Vec::new(),
            inbox: Vec::new(),
            opened_on: InboxTaken::default(),
            origin: meka_base::turn::TurnSource::Background,
            turn_id: Uuid::new_v4(),
            ledger: crate::ledger::TurnLedger::default(),
            grace_waited: None,
        }
    }

    /// Run the turn under the id a host has already announced it by.
    pub fn identified(mut self, turn_id: Uuid) -> Self {
        self.turn_id = turn_id;
        self.begin_the_ledger();
        self
    }

    /// Tell `opened_on` which inbox items the opening takes; see [`InboxTaken`].
    pub fn telling(mut self, opened_on: InboxTaken) -> Self {
        self.opened_on = opened_on;
        self
    }

    /// What becomes of the prompt if the turn ends unanswered: the inbox driver's answer for its
    /// items, the HTTP client's per turn; see [`PromptRetention`].
    pub fn retaining(mut self, retention: PromptRetention) -> Self {
        self.retention = retention;
        self
    }

    /// Fold outcomes in ahead of the prompt. A prompt carrying outcomes is kept whatever its own
    /// retention says, because its save stamps the rows delivered and the report then exists
    /// nowhere else.
    pub fn riding(mut self, outcomes: Vec<meka_base::task::BackgroundTask>) -> Self {
        self.retention = meka_tools::background::retention_carrying(&outcomes, self.retention);
        self.riding = outcomes;
        self.begin_the_ledger();
        self
    }

    /// Carry `waited`, the turn's MCP grace a claimer waited out, so the turn's admission does not
    /// wait it again. `None` leaves the admission to wait.
    pub fn grace_waited(mut self, waited: Option<GraceWaited>) -> Self {
        self.grace_waited = waited;
        self
    }

    /// Record the turn in `ledger`, which the caller keeps: what it holds once the turn's task is
    /// gone is what [`Agent::settle_dead_turn`] settles. One ledger per turn.
    pub fn ledger(mut self, ledger: crate::ledger::TurnLedger) -> Self {
        self.ledger = ledger;
        self.begin_the_ledger();
        self
    }

    /// Tell the ledger the turn and the outcomes it starts out holding, as soon as the input
    /// knows them: a turn whose future is dropped before it is first polled never reaches its own
    /// start, and the outcomes riding it are the ledger's to let go of all the same.
    fn begin_the_ledger(&self) {
        self.ledger.begin(self.turn_id, self.outcome_rows());
    }

    /// Every image the turn's opening would carry: the ones attached, and any image block among
    /// the parts sent, which an editor's prompt can hold.
    fn image_count(&self) -> usize {
        let sent = match &self.prompt {
            Prompt::Sent(parts) => parts
                .iter()
                .filter(|part| matches!(part, ContentBlock::Image { .. }))
                .count(),
            Prompt::Outcomes(_) => 0,
        };
        self.images.len() + sent
    }

    /// The words the turn answers, for a compaction to quote: what was sent as the model reads
    /// it, or nothing for a turn that only delivers background outcomes.
    fn words(&self) -> String {
        match &self.prompt {
            Prompt::Sent(parts) => Message {
                role: meka_base::conversation::Role::User,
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
    fn outcome_rows(&self) -> Vec<meka_base::task::BackgroundTask> {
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
            Prompt::Outcomes(outcomes) => {
                (outcomes, meka_tools::background::render_outcomes(outcomes))
            }
            Prompt::Sent(_) if self.riding.is_empty() => return None,
            Prompt::Sent(_) => (
                &self.riding,
                meka_tools::background::render_outcomes_riding(&self.riding),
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
fn inbox_block(item: &meka_base::inbox::InboxItem, mid_turn: bool) -> ContentBlock {
    let text = prompt::render_inbox_item(item, mid_turn);
    match &item.origin {
        meka_base::inbox::InboxOrigin::Sent { source } => ContentBlock::Inbox {
            item_id: Some(item.id),
            class: Some(item.class),
            source: source.clone(),
            body: item.body.clone(),
            text,
        },
        meka_base::inbox::InboxOrigin::Fire(fire) => ContentBlock::Scheduled {
            schedule_id: fire.schedule_id.clone(),
            prompt: item.body.clone(),
            text,
        },
    }
}

/// `opening`, a turn's opening as it was appended, without the blocks of the items `taken_back`
/// names: the opening carries the items `inbox_ids` as its last blocks, one each, in that order.
/// None when nothing but its context block is left, which says nothing to answer.
pub(super) fn opening_without_items(
    opening: &Message,
    inbox_ids: &[Uuid],
    taken_back: &[Uuid],
) -> Option<Message> {
    let first = opening.content.len().saturating_sub(inbox_ids.len());
    let content: Vec<ContentBlock> = opening
        .content
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            index
                .checked_sub(first)
                .and_then(|item| inbox_ids.get(item))
                .is_none_or(|id| !taken_back.contains(id))
        })
        .map(|(_, block)| block.clone())
        .collect();
    content
        .iter()
        .any(|block| !matches!(block, ContentBlock::TurnContext { .. }))
        .then(|| Message {
            role: opening.role,
            content,
            provider_fields: opening.provider_fields.clone(),
        })
}

/// The fires among `items` whose lateness is worth saying, for the announcement of the blocks
/// they are read in, where the items' blocks start at `first`.
fn late_fires(
    items: &[meka_base::inbox::InboxItem],
    first: usize,
) -> Vec<meka_base::ports::LateFire> {
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match &item.origin {
            meka_base::inbox::InboxOrigin::Fire(fire) => meka_base::ports::FireLateness::of(fire)
                .map(|lateness| meka_base::ports::LateFire {
                    block: first + index,
                    lateness,
                }),
            meka_base::inbox::InboxOrigin::Sent { .. } => None,
        })
        .collect()
}

/// How many times a single turn may emergency-compact-and-retry after the provider reports a
/// context-window overflow before giving up. One pass shrinks the request dramatically; if it still
/// overflows, looping won't help.
pub(super) const MAX_OVERFLOW_RETRIES: u32 = 1;
/// How often a provider call in flight asks the inbox whether an interrupt is waiting. A second is
/// below what a person notices of a chat reply and costs one indexed count per streaming session.
pub const INTERRUPT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// A spawned task that is aborted when the handle is dropped, so it cannot outlive the scope
/// that needed it.
pub(super) struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Watch for an interrupt while a provider call is in flight, and cancel `round` the moment one is
/// waiting, so the call returns the way a stop makes it return and the loop can put the message
/// in. Ends with the round: dropped once the call has returned.
///
/// `carried` is what the turn already holds, an item whose stamp waits on a prompt save that
/// failed: still pending in the store, and not news.
pub(super) fn watch_for_interrupts(
    arrivals: Arc<dyn Arrivals>,
    session_id: uuid::Uuid,
    carried: Vec<uuid::Uuid>,
    round: CancellationToken,
) -> AbortOnDrop {
    AbortOnDrop(tokio::spawn(async move {
        tokio::select! {
            () = arrivals.interrupt(session_id, &carried) => round.cancel(),
            () = round.cancelled() => {}
        }
    }))
}
/// Split the unavailable MCP servers into the ones that stop the turn and the ones that don't.
///
/// Only `required` servers gate. Whether a missing server should halt work is a property of that
/// server, not of the installation (the same config runs on a workstation that has the binary and
/// in a container that does not), so a single installation-wide switch could only ever be right
/// for one of them. `[mcp].strict` is the default each server inherits.
///
/// A free function rather than a method because it reads nothing from the agent, which also makes
/// the gating decision directly testable.
pub(super) fn gate_on_required_servers(not_ready: Vec<meka_mcp::NotConnected>) -> Result<()> {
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
                    meka_mcp::ServerState::Failed { error, .. } => error.clone(),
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
    record: meka_base::conversation::ReplyRecord,
    kept: bool,
) -> Option<(Vec<meka_store::RecordedEvent>, Option<Vec<Message>>)> {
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
    let mut rows = vec![meka_store::RecordedEvent::reply(reply.clone(), record)];
    if let Some(messages) = &view {
        rows.push(
            meka_base::conversation::Event::Repair {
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

/// Preprocess message content blocks for the compaction summarizer: replace images with `[image]`
/// markers and truncate large text blocks, and the long strings of a tool call's arguments, which
/// on a session that wrote files are most of what it holds.
pub(super) fn strip_images_and_truncate(content: &mut [ContentBlock]) {
    use meka_base::conversation::ToolResultContent;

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
    inbox: Vec<meka_base::inbox::InboxItem>,
    /// Told which inbox items the opening takes; see [`InboxTaken`].
    opened_on: InboxTaken,
    /// The finished background work the turn delivers; see [`TurnInput::report`].
    report: Option<ContentBlock>,
    /// The rows behind `report`, for the announcement of the opening.
    outcomes: Vec<meka_base::task::BackgroundTask>,
    /// What becomes of the prompt if the turn ends unanswered; see [`PromptRetention`].
    retention: PromptRetention,
    /// The level the turn's row records, read once where the row was written, which the context
    /// block, the world state's gates and `TurnOpened` state too.
    permission: meka_base::permission::Permission,
}

/// Clears the agent's current turn on every exit of the run that set it, so a row written after
/// the turn, by the next host door, names no turn that has ended, and no write after it lands in
/// the turn's ledger.
pub(super) struct TurnScope<'a> {
    pub(super) agent: &'a Agent,
}

impl Drop for TurnScope<'_> {
    fn drop(&mut self) {
        *meka_base::sync::lock(&self.agent.current_turn) = None;
        // The ledger keeps the profile that served the turn, which settling a turn whose task
        // ended here reads: from here on the named one is back.
        let ledger = meka_base::sync::lock(&self.agent.ledger).take();
        if let Some(ledger) = ledger {
            ledger.serving(self.agent.serving_fallback());
        }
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
        let images = meka_base::conversation::count_images(messages.as_slice());
        let Some(profile) = self.profile_refusing_images(images) else {
            return Ok(());
        };
        Err(MekaError::Config(format!(
            "profile '{profile}' does not read images and this session holds {images} image{}; \
             switch to a profile with vision",
            if images == 1 { "" } else { "s" }
        )))
    }

    /// The serving profile, when it cannot read `images` images: the one rule both of the
    /// admission's image refusals ask, each worded for what carries the images.
    fn profile_refusing_images(&self, images: usize) -> Option<String> {
        let serving = self.cells.profile.current();
        (!serving.vision && images > 0).then_some(serving.profile)
    }

    /// Refuse a prompt that carries `images` the serving profile cannot read: the refusal every
    /// host's door raises ahead of the engine, which each host words with its own remedy, reached
    /// here where no door stands ahead or the record a door judged by was stale.
    fn refuse_the_prompt_s_images(&self, images: usize) -> Result<()> {
        match self.profile_refusing_images(images) {
            Some(profile) => Err(MekaError::ProfileReadsNoImages { profile }),
            None => Ok(()),
        }
    }

    /// The turn this agent is running, or none between turns.
    pub(super) fn current_turn(&self) -> Option<Uuid> {
        *meka_base::sync::lock(&self.current_turn)
    }

    /// [`crate::Journal::save_event`] naming the turn this agent is running.
    pub(super) async fn save_event(
        &self,
        session_id: Uuid,
        event: &meka_base::conversation::Event,
    ) -> Result<()> {
        self.note_save(
            self.journal
                .save_event(session_id, event, &[], &[], self.current_turn())
                .await
                .map(drop),
        )
    }

    /// [`crate::Journal::save_event`] stamping `inbox_items` and delivering `outcomes`, naming the
    /// turn this agent is running: the save of a message built on a read of those items, which
    /// carries the report of those outcomes. An item taken back since is no failure of the save:
    /// nothing was written, and the caller builds the message again without what
    /// [`Carried::TakenBack`] names.
    pub(super) async fn save_event_marking_inbox(
        &self,
        session_id: Uuid,
        event: &meka_base::conversation::Event,
        inbox_items: &[Uuid],
        outcomes: &[String],
    ) -> Result<Carried> {
        let saved = self
            .journal
            .save_event(
                session_id,
                event,
                inbox_items,
                outcomes,
                self.current_turn(),
            )
            .await;
        match saved {
            Err(MekaError::InboxItemsWithdrawn { items }) => Ok(Carried::TakenBack(items)),
            saved => self.note_save(saved).map(|_| Carried::Saved),
        }
    }

    /// Save `prompt`, a turn's opening, as it stands, under `turn`, stamping what of `inbox_items`
    /// still waits and delivering `outcomes`, whose report it carries: the save of an opening its
    /// turn could not save as it was built. The message has gone to a provider since, or was the
    /// last a dead turn held, so it is written as it reads; an item taken back meanwhile is left
    /// as its withdrawal left it, and no request is taken to have delivered it.
    pub(crate) async fn save_prompt_as_it_stands(
        &self,
        session_id: Uuid,
        prompt: &Message,
        inbox_items: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<()> {
        let event = meka_base::conversation::Event::Append(prompt.clone());
        let mut stamped = inbox_items.to_vec();
        loop {
            let saved = self
                .journal
                .save_event(session_id, &event, &stamped, outcomes, turn)
                .await;
            let Err(MekaError::InboxItemsWithdrawn { items }) = saved else {
                return saved.map(drop);
            };
            let before = stamped.len();
            stamped.retain(|id| !items.contains(id));
            if stamped.len() == before {
                return Err(taken_back_unnamed());
            }
        }
    }

    /// [`Self::save_prompt_as_it_stands`] for the turn this agent is running, whose eager save of
    /// its opening failed: the outcomes it delivers are those the turn's ledger says the opening
    /// carries.
    pub(super) async fn save_unsaved_prompt(
        &self,
        session_id: Uuid,
        prompt: &Message,
        inbox_items: &[Uuid],
    ) -> Result<()> {
        let outcomes = self.outcomes_of_the_unsaved_prompt();
        let saved = self
            .save_prompt_as_it_stands(
                session_id,
                prompt,
                inbox_items,
                &outcomes,
                self.current_turn(),
            )
            .await;
        self.note_save(saved)
    }

    /// The outcomes the running turn's opening carries that no save has delivered: none once the
    /// opening is on disk, or while no turn runs.
    pub(super) fn outcomes_of_the_unsaved_prompt(&self) -> Vec<String> {
        self.turn_ledger()
            .and_then(|ledger| ledger.prompt())
            .map(|prompt| prompt.outcomes)
            .unwrap_or_default()
    }

    /// [`crate::Journal::save_event_resetting_inbox`] naming the turn this agent is running.
    pub(super) async fn save_event_resetting_inbox(
        &self,
        session_id: Uuid,
        event: &meka_base::conversation::Event,
        inbox_items: &[Uuid],
        not_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        self.note_save(
            self.journal
                .save_event_resetting_inbox(
                    session_id,
                    event,
                    inbox_items,
                    not_before,
                    self.current_turn(),
                )
                .await
                .map(drop),
        )
    }

    /// What the provider said about a reply that ended on `stop`, or was cut by `cut` before it
    /// said, for the reply's row: the model the response named, the profile that sent the request,
    /// what the response reported spending, and the rest of the response, `provider_fields`.
    pub(super) fn reply_record(
        &self,
        stop: Option<Stop>,
        cut: Option<meka_base::conversation::ReplyCut>,
        model: Option<String>,
        usage: &meka_base::stats::TokenUsage,
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    ) -> meka_base::conversation::ReplyRecord {
        meka_base::conversation::ReplyRecord {
            stop,
            cut,
            model,
            profile: Some(self.cells.profile.current().profile),
            usage: (!usage.is_empty()).then(|| usage.clone()),
            provider_fields,
        }
    }

    /// [`crate::Journal::save_events`] naming the turn this agent is running.
    pub(super) async fn save_events_atomic(
        &self,
        session_id: Uuid,
        events: Vec<impl Into<meka_store::RecordedEvent>>,
    ) -> Result<()> {
        self.note_save(
            self.journal
                .save_events(
                    session_id,
                    events.into_iter().map(Into::into).collect(),
                    &[],
                    &[],
                    self.current_turn(),
                )
                .await
                .map(drop),
        )
    }

    /// Save a round that carries `arrivals`, its items stamped and its outcomes delivered with the
    /// round, in the one write: the one door for a round [`Self::take_arrivals`] read for. A save
    /// that fails stamped neither, so the turn lets the outcomes go and an item is offered again
    /// the same way. A session that stays loaded may then read either twice, once from the round
    /// its memory kept and once from the next turn, which is the side to fail on: a restart reads
    /// the store, which lacks the round.
    ///
    /// An item taken back since the boundary read it is no failure of the save: nothing was
    /// written, the outcomes stay the turn's, and the caller builds the round again on what
    /// [`BoundaryArrivals::without`] leaves of `arrivals`.
    pub(super) async fn save_carrying(
        &self,
        session_id: Uuid,
        events: Vec<impl Into<meka_store::RecordedEvent>>,
        arrivals: &BoundaryArrivals,
    ) -> Result<Carried> {
        let saved = self
            .journal
            .save_events(
                session_id,
                events.into_iter().map(Into::into).collect(),
                &arrivals.item_ids(),
                &arrivals.outcome_ids(),
                self.current_turn(),
            )
            .await;
        if let Err(MekaError::InboxItemsWithdrawn { items }) = saved {
            return Ok(Carried::TakenBack(items));
        }
        let saved = self.note_save(saved);
        // Saved, a message carries them; not saved, they are ready for a later read. Either way
        // the turn holds them no longer.
        self.put_back(arrivals.outcomes());
        saved.map(|_| Carried::Saved)
    }

    /// Let go of `outcomes`, which the running turn holds for a message to carry: the message was
    /// saved, which delivered them, or will not carry them after all, and they are ready still,
    /// for this turn's next boundary or a later turn to read. Nothing is written: an outcome is
    /// delivered by the save of the message that reports it, and until then the hold is the
    /// turn's own, in its ledger.
    pub(super) fn put_back(&self, outcomes: &[meka_base::task::BackgroundTask]) {
        if outcomes.is_empty() {
            return;
        }
        self.in_ledger(|ledger| ledger.unclaim(outcomes));
    }
}

/// What a save of a message built on a read of inbox items answered.
pub(super) enum Carried {
    /// Written, each item it carries stamped with it.
    Saved,
    /// Not written: these items were taken back since they were read, by this process or
    /// another, and the store carries none of them into the conversation. The message is built
    /// again without them.
    TakenBack(Vec<Uuid>),
}

/// What a save refused for items taken back is failed with when it names none of the items it was
/// asked to stamp: built again, the message would be refused again, with nothing to leave out.
fn taken_back_unnamed() -> MekaError {
    MekaError::Internal(
        "the store refused to carry inbox items it did not name among those read".to_string(),
    )
}

/// What a round boundary carries behind the round's own blocks, as [`Agent::take_arrivals`] read
/// it: the finished background outcomes first, then the inbox items, so the person's words come
/// last. The outcomes are the turn's, held in its ledger, and rendered once, so the text the
/// conversation holds is the text every host shows; they are delivered, and the items stamped,
/// with the round's save ([`Agent::save_carrying`]).
pub(super) struct BoundaryArrivals {
    items: Vec<meka_base::inbox::InboxItem>,
    outcomes: Vec<meka_base::task::BackgroundTask>,
    report: Option<String>,
}

impl BoundaryArrivals {
    fn new(
        items: Vec<meka_base::inbox::InboxItem>,
        outcomes: Vec<meka_base::task::BackgroundTask>,
    ) -> Self {
        let report = (!outcomes.is_empty())
            .then(|| meka_tools::background::render_outcomes_mid_turn(&outcomes));
        Self {
            items,
            outcomes,
            report,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.items.is_empty() && self.outcomes.is_empty()
    }

    pub(super) fn items(&self) -> &[meka_base::inbox::InboxItem] {
        &self.items
    }

    pub(super) fn item_ids(&self) -> Vec<Uuid> {
        self.items.iter().map(|item| item.id).collect()
    }

    pub(super) fn outcome_ids(&self) -> Vec<String> {
        self.outcomes.iter().map(|task| task.id.clone()).collect()
    }

    /// Leave out the items `taken_back` names, which a save refused to carry
    /// ([`Carried::TakenBack`]): refused as a fault of the store's when it names none of them,
    /// since a round built again on the same items would be refused the same way.
    pub(super) fn without(&mut self, taken_back: &[Uuid]) -> Result<()> {
        let before = self.items.len();
        self.items.retain(|item| !taken_back.contains(&item.id));
        if self.items.len() == before {
            return Err(taken_back_unnamed());
        }
        Ok(())
    }

    /// The outcomes among the blocks, which the save of the message that holds them delivers.
    pub(super) fn outcomes(&self) -> &[meka_base::task::BackgroundTask] {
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

    /// Tell `events` what arrived, once the blocks are in the conversation, in the order
    /// [`Self::blocks`] puts them there: what reported, then the items where they landed. That the
    /// items were read is announced when the provider reads them ([`EngineEvent::InboxDelivered`]).
    pub(super) async fn announce(self, events: &Arc<dyn meka_base::ports::Events>) {
        if let Some(text) = self.report {
            events
                .emit(EngineEvent::BackgroundReported {
                    tasks: self.outcomes,
                    text,
                })
                .await;
        }
        if !self.items.is_empty() {
            events
                .emit(EngineEvent::InboxAppended {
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
pub struct TurnCancellation {
    token: CancellationToken,
    reason: Arc<std::sync::OnceLock<CancelReason>>,
    /// What a stop that came down from the parent token means.
    inherited: Option<CancelReason>,
}

impl TurnCancellation {
    pub fn new() -> Self {
        Self::default()
    }

    /// A signal that fires with `parent` and then means `reason`: a sub-agent's turn stops with
    /// its parent's, a server's out-of-band turn with the server.
    pub fn child_of(parent: &CancellationToken, reason: CancelReason) -> Self {
        Self {
            token: parent.child_token(),
            reason: Arc::default(),
            inherited: Some(reason),
        }
    }

    /// Stop the turn, for `reason`. The first reason given is the one kept: a second stop on a
    /// turn already stopping changes nothing about why.
    pub fn cancel(&self, reason: CancelReason) {
        // A slot already taken is the earlier stop's; this one fires the same token.
        self.reason.get_or_init(|| reason);
        self.token.cancel();
    }

    /// The token itself, for the work the turn hands it to and the selects that race it.
    pub fn token(&self) -> &CancellationToken {
        &self.token
    }

    pub(crate) fn is_canceled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Why the turn was stopped, once it has been: the reason it was fired with, else the one its
    /// parent token stands for. `None` while it runs.
    pub fn reason(&self) -> Option<CancelReason> {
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
    attribution: meka_provider::Attribution,
    system_prompt: Arc<str>,
    user_message: Message,
    recovery: TurnRecovery,
    /// The turn's ledger, which keeps the token usage across every provider call within the turn
    /// and everything else the turn's ending accounts for.
    ledger: crate::ledger::TurnLedger,
    /// What the previous round ran, for every request until the next round replaces it: a repair
    /// or a mid-turn compaction re-sends the same continuation, which Claude Code reports the
    /// same way.
    last_round_durations: Vec<meka_provider::ToolDuration>,
}

/// The tools one request carries, with the deferred tools the model has loaded, both read off the
/// wire that serves the request, so the calls of its reply are held to those loads.
#[derive(Debug)]
pub(super) struct RequestTools {
    pub(super) loaded: Vec<String>,
    pub(super) active: meka_tools::ActiveTools,
}

impl RequestTools {
    /// The loaded names, and the tools and the deferred tools as a streaming attempt takes them:
    /// its task owns what it sends, so each attempt is handed a share.
    fn shared(self) -> (Vec<String>, Arc<[ToolDefinition]>, Arc<[ToolDefinition]>) {
        (
            self.loaded,
            Arc::from(self.active.definitions),
            Arc::from(self.active.deferred_definitions),
        )
    }
}

/// What a streaming attempt reported about itself while it ran, read back by the retry policy and
/// by the turn when the attempt fails.
#[derive(Debug, Default)]
pub(super) struct StreamProgress {
    /// Set the instant anything user-visible is told through `Events`, so a failure after it is
    /// never retried: the user has seen output the retry would re-send.
    pub(crate) content_started: bool,
    /// What had streamed when the attempt failed, if anything had: what the provider returned,
    /// which the record keeps whatever the stream did afterwards.
    pub(crate) partial: Option<meka_provider::PartialReply>,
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
        permission: meka_base::permission::Permission,
    ) -> prompt::WorldSnapshot {
        let catalog = self.tool_registry.tool_catalog();
        let skills = self.skills.current().await;
        let (memories, memories_readable) = match prompt::memory_index_is_live(&catalog) {
            false => (Vec::new(), true),
            true => match self
                .memories
                .index(&meka_store::memory::MemoryView::for_session(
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
            self.tool_registry.deferred_tool_delivery(),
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
        .with_project(self.project());
        // A failed read is not evidence of deletion. Preserve what was known, including across a
        // compaction that removes the messages carrying it.
        if !memories_readable && let Some(previous) = self.last_rendered_world.read().await.as_ref()
        {
            current.carry_memories_from(previous, self.memories.inline_max_bytes());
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
        permission: meka_base::permission::Permission,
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
    /// done for it: the turn's grace waited out, a stop on `stop` ending the wait, then the
    /// servers checked.
    ///
    /// [`Self::run_turn`] gates on this itself, deliberately before it touches the conversation, so
    /// a refused turn leaves no trace and lets go of the outcomes it was to carry. Whoever reads
    /// the outcomes for a turn asks it first, so as not to open a turn of them only for it to be
    /// refused, which is why the answer is public, and hands the turn the [`GraceWaited`] it
    /// answers, so the turn waits its grace once.
    pub async fn ensure_ready_for_turn(&self, stop: &CancellationToken) -> Readiness {
        if self.wait_out_the_grace(stop).await.is_err() {
            return Readiness::Stopped;
        }
        match self.check_mcp_servers().await {
            Ok(()) => Readiness::Ready(GraceWaited(())),
            Err(refused) => Readiness::Refused(GraceWaited(()), refused),
        }
    }

    /// Per-turn MCP readiness gate. Applies to every turn (not just the first) so mid-session
    /// reconnects also gate cleanly. Awaits `grace` for Pending servers to finish connecting, then
    /// hands whatever is still not `Connected` to [`gate_on_required_servers`], which rejects the
    /// turn only if one of them is `required`. A stop during the wait refuses the turn as
    /// [`MekaError::Interrupted`], before anything is written for it.
    ///
    /// No-op when no MCP manager is attached (e.g. sub-agents).
    pub(super) async fn await_mcp_ready(&self, cancellation: &CancellationToken) -> Result<()> {
        self.wait_out_the_grace(cancellation).await?;
        self.check_mcp_servers().await
    }

    /// Wait up to the grace for Pending servers to finish connecting, at once when none is;
    /// [`MekaError::Interrupted`] when a stop on `cancellation` ends the wait.
    async fn wait_out_the_grace(&self, cancellation: &CancellationToken) -> Result<()> {
        let Some(manager) = self.mcp_manager() else {
            return Ok(());
        };
        if manager.all_ready() {
            return Ok(());
        }
        // Best-effort: readiness is checked after it whether or not `await_settled` returned in
        // time.
        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(MekaError::Interrupted),
            waited = tokio::time::timeout(self.options.mcp_grace, manager.await_settled()) => {
                if waited.is_err() {
                    tracing::debug!(
                        "MCP servers were still connecting when the grace period ended"
                    );
                }
            }
        }
        Ok(())
    }

    /// Refuse a turn a required server that is not connected gates, as the servers stand now.
    async fn check_mcp_servers(&self) -> Result<()> {
        let Some(manager) = self.mcp_manager() else {
            return Ok(());
        };
        self.handle_mcp_not_ready(manager.enabled_not_connected().await)
    }

    pub(super) fn handle_mcp_not_ready(
        &self,
        not_ready: Vec<meka_mcp::NotConnected>,
    ) -> Result<()> {
        gate_on_required_servers(not_ready)
    }

    /// One turn on behalf of whoever asked for it; what becomes of its prompt if it fails is the
    /// input's retention.
    pub async fn run_turn(
        &self,
        messages: &mut Conversation,
        input: TurnInput,
        cancellation: TurnCancellation,
    ) -> Result<TurnOutcome> {
        let ledger = input.ledger.clone();
        let result = self
            .run_attributed_turn(messages, input, cancellation)
            .await;
        // Only once the turn has returned, which a task aborted or dropped mid-turn never does:
        // its ledger then still says there is a turn to settle.
        ledger.mark_settled();
        result
    }

    /// Whether the engine would open a turn on `input` over `messages` now. Two questions, asked
    /// before anything is written for the turn, so a refusal leaves no trace: whether the required
    /// MCP servers are up, waited for up to the grace, which `cancellation` ends, unless the input
    /// carries the grace a claimer waited out already; and whether the serving profile reads every
    /// image the request would carry, the history's and the prompt's own. Changes nothing and says
    /// nothing.
    pub(crate) async fn admit_turn(
        &self,
        messages: &Conversation,
        input: &TurnInput,
        cancellation: &CancellationToken,
    ) -> Result<()> {
        match input.grace_waited {
            Some(_) => self.check_mcp_servers().await?,
            None => self.await_mcp_ready(cancellation).await?,
        }
        self.refuse_images_the_profile_cannot_read(messages)?;
        self.refuse_the_prompt_s_images(input.image_count())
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
        origin: meka_base::turn::TurnSource,
        turn_position: Option<meka_base::stats::TurnPosition>,
        worker_run: Option<u64>,
    ) -> meka_provider::Attribution {
        let worker = self.role.is_worker();
        meka_provider::Attribution {
            worker: self.worker_identity(),
            prompt_id: Some(self.role.inherited_prompt_id().unwrap_or_else(Uuid::new_v4)),
            previous_request: Some(Arc::clone(&self.previous_request)),
            previous_message: Some(Arc::clone(&self.previous_message)),
            session_id: self.cells.session_id.get(),
            root_session_id: self.root_session_id(),
            turn_origin: (!worker).then_some(origin),
            turn_position,
            worker_run,
            main_thread: self.main_thread(),
            ..Default::default()
        }
    }

    /// Which run of its conversation a worker's turn about to open is, counted from one: one more
    /// than the turns its session has on record, the count a listing of sub-agents shows, which
    /// `[session].turn_retention` thins. Read ahead of the turn's own row, once, so every request
    /// of the turn carries the one number. The conversation cannot say it: a compaction leaves it
    /// fewer turns, and an item that arrives as a reply ends reads as one more. `None` for the
    /// root, whose turns its counters number, and where the record cannot be read: a request then
    /// names no execution before it, as a first turn's does.
    async fn open_worker_run(&self, session_id: Uuid) -> Option<u64> {
        if !self.role.is_worker() {
            return None;
        }
        match self.store.session_info(session_id).await {
            Ok(session) => session.map(|session| session.turn_count.saturating_add(1)),
            Err(error) => {
                tracing::warn!("failed to count the turns of sub-agent {session_id}: {error}");
                None
            }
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
        origin: meka_base::turn::TurnSource,
    ) -> Option<meka_base::stats::TurnPosition> {
        if self.role.is_worker() {
            return None;
        }
        self.session_stats
            .stamp_turn(origin == meka_base::turn::TurnSource::Client)
    }

    /// Park the lock on a session this agent has just created where the host can reach it.
    ///
    /// Claiming the lock in the screen's post-turn block instead would leave no lock file for the
    /// whole of a first turn, so a second `meka -c --oneshot` in that window would write into the
    /// same conversation and leave a log with non-alternating roles that the provider rejects.
    ///
    /// `None` means the claim could not be made at all, which
    /// [`meka_store::Store::create_session_locked`] has already warned about. The turn runs
    /// regardless: the only way to get here is a filesystem problem with the lock directory, and
    /// refusing to run over that would break installations that work today.
    fn hold_the_lock_on_a_created_session(&self, lock: Option<meka_base::fs::FileLock>) {
        *meka_base::sync::lock(&self.cells.session_lock) = lock;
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
        let ledger = input.ledger.clone();
        let turn_id = input.turn_id;
        ledger.begin(turn_id, outcomes.clone());
        meka_base::sync::lock(&self.redactions_told).clear();
        *meka_base::sync::lock(&self.current_turn) = Some(turn_id);
        // A compaction that ran in a turn no row closed belongs to no turn: this one's is counted
        // in this turn's ledger, which takes the place of whatever ledger the slot held.
        *meka_base::sync::lock(&self.ledger) = Some(ledger.clone());
        let _turn_scope = TurnScope { agent: self };
        // Every repair and redaction this turn records is counted on memory and replayed on the
        // store, so a turn after a failed save starts from what the store holds, and the
        // admission below judges that.
        if let Some(session_id) = self.cells.session_id.get()
            && let Err(error) = self
                .match_the_store_after_a_failed_save(session_id, messages)
                .await
        {
            self.put_back(&outcomes);
            return Err(error);
        }
        // Admitted BEFORE touching session state / message history so a refused turn leaves no
        // trace, no row and no event, and the outcomes it was to carry go back for a turn that
        // can.
        if let Err(refused) = self
            .admit_turn(messages, &input, cancellation.token())
            .await
        {
            self.put_back(&outcomes);
            return Err(refused);
        }
        // What the servers listed up to here, those that connected in the grace among them, is
        // the registry's before the turn reads it: the opening's context block first.
        self.tool_registry.take_staged();
        let TurnInput {
            images,
            inbox,
            opened_on,
            origin,
            ..
        } = input;

        let session_id = match self.cells.session_id.get() {
            Some(session_id) => session_id,
            None => match self.create_session_for_turn().await {
                Ok(session_id) => session_id,
                Err(error) => {
                    self.put_back(&outcomes);
                    return Err(error);
                }
            },
        };
        // After the session exists, so the first turn's requests name it as the others do.
        let turn_position = self.open_turn_position(origin);
        let worker_run = self.open_worker_run(session_id).await;
        let attribution = self.turn_attribution(origin, turn_position, worker_run);

        // A worker's turns are opened by its parent, through a spawn or a follow-up.
        let source = if self.role.is_worker() {
            meka_base::turn::TurnSource::Parent
        } else {
            origin
        };
        // Read once, so the level the turn's row records, the one the context block tells the
        // model, the one the world state's gates are judged at and the one a compaction ahead of
        // the opening restates are one, whatever moves the level while the turn opens.
        let permission = self.cells.permission.get();
        // The row every message of this turn names, written before the turn is announced, so
        // nothing is announced that has no row and every row the compactions below write names a
        // turn on record. Best-effort like the counters: a row that could not be written costs
        // the turn its bookkeeping, not its run.
        ledger.opening_the_row(session_id, source, permission);
        let recorded = match self
            .journal
            .open_turn(
                session_id,
                turn_id,
                source,
                permission,
                self.store.clock().now(),
            )
            .await
        {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!("failed to record the turn's opening: {error}");
                false
            }
        };
        ledger.row_written(recorded);

        self.cells
            .events
            .emit(EngineEvent::TurnStarted { turn_id })
            .await;
        // After the turn is announced, so the notice a fallback raises lands inside it.
        self.bind_serving_profile().await;

        // Retention first: a ceiling compaction keeps a tail and quotes what was received, which
        // re-dates an expired turn's rounds under this turn, while the retention compaction keeps
        // nothing and so answers the ceiling too. One that failed would fail the ceiling's the
        // same way.
        let mut compacted_before_the_loop = self
            .compact_for_retention(messages, session_id, cancellation.token(), permission)
            .await;
        if !compacted_before_the_loop {
            compacted_before_the_loop = self
                .compact_before_the_loop(messages, cancellation.token(), permission)
                .await;
        }
        self.sweep_expired_turns(session_id).await;

        let mut opening = match self
            .open_turn(messages, session_id, &ledger, TurnMaterials {
                spoken,
                images,
                inbox,
                opened_on,
                report,
                outcomes,
                retention,
                permission,
            })
            .await
        {
            Ok(opening) => opening,
            // Announced and on record, so it ends as every turn does, from its ledger, and says
            // nothing more: its driver closes a turn that found nothing to open on as one
            // somebody stopped.
            Err(error) => {
                self.close_from_ledger(&ledger, Err(&error), None, self.serving_fallback())
                    .await;
                self.put_back(&ledger.claimed());
                return Err(error);
            }
        };
        // What a reload brought back is not known accepted, wherever the reload ran.
        if let Some(from) = *meka_base::sync::lock(&self.unaccepted_from) {
            opening.suspect_floor = opening.suspect_floor.min(from);
        }
        let system_prompt: Arc<str> = match &self.options.system_prompt_override {
            Some(prompt) => Arc::from(prompt.as_str()),
            None => Arc::from(prompt::build_system_prompt(self.system_prompt_inputs())),
        };
        // Not after a compaction the turn already attempted: one that failed would fail the same
        // way again, at the same cost, and one that worked has done what this one would.
        let mut unopened = None;
        if !compacted_before_the_loop {
            match self
                .compact_for_projection(
                    messages,
                    &system_prompt,
                    cancellation.token(),
                    &mut opening,
                )
                .await
            {
                Ok(attempted) => compacted_before_the_loop = attempted,
                Err(nothing_left) => unopened = Some(nothing_left),
            }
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
            // Accumulates the usage across every provider call within this turn so the per-turn
            // display reflects the whole turn (including tool-execution loops), not just the final
            // round-trip.
            ledger,
            last_round_durations: Vec::new(),
        };

        // The cell is a copy of what the log records, and the log is the authority: a session
        // made resident, a rewind on another host, a follow-up on a worker all reach here with a
        // log the cell has not read. The tools it called likewise.
        self.hydrate_checklist(messages).await;
        self.note_tools_called(messages.as_slice());
        let result = match unopened {
            // No request is made for an opening with nothing left to answer: the turn ends as
            // every turn does, which takes the unsaved opening back out of memory.
            Some(nothing_left) => Err(nothing_left),
            None => self.run_rounds(messages, &mut run).await,
        };
        self.settle_turn(messages, run, &opening, &result).await;
        result
    }

    /// Create and lock the session this agent's first turn runs in, and seed the cell every tool
    /// and the host read the id from.
    async fn create_session_for_turn(&self) -> Result<Uuid> {
        // Created and locked in one step, the lock taken first. See
        // [`meka_store::Store::create_session_locked`] for why the order is the whole of it.
        let (id, lock) = self
            .journal
            .ensure_session(crate::NewSessionRow {
                cwd: Some(self.cells.cwd.get()),
                // The level this session starts at. The row is the one answer every process
                // reads for a scheduled gate, and a row with no level runs nothing; the screen
                // keeps it current through its session's change of level in the runtime, ACP
                // through `session/set_mode`. The approvals switch travels beside it for a resume.
                permission: self.cells.permission.get(),
                approvals: self.cells.permission.approvals(),
                profile: self.profile(),
                project: self.project().unwrap_or_default(),
            })
            .await?;
        self.hold_the_lock_on_a_created_session(lock.ok());
        // The cell is the one holder: every tool and the host read the id from here.
        self.cells.session_id.set(id);
        self.cells
            .events
            .emit(EngineEvent::SessionStarted { id })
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
    /// would fail the same way. The summary's context states `permission`, the level of the turn
    /// it opens ahead of.
    async fn compact_before_the_loop(
        &self,
        messages: &mut Conversation,
        cancellation: &CancellationToken,
        permission: meka_base::permission::Permission,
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
            .compact_ahead_of_the_opening(
                messages,
                CompactRequest::new(meka_base::conversation::CompactionTrigger::Reactive),
                cancellation.clone(),
                permission,
            )
            .await
        {
            warn_unless_interrupted("auto-compact", &error);
        }
        true
    }

    /// Compact first when a turn in the model's view ended longer ago than
    /// `[session].turn_retention`, so the sweep that follows has a summary to leave in the turn's
    /// place; whether a compaction was attempted. Runs ahead of the ceiling check, which runs only
    /// when this attempted none, so the two never both run on one start. The summary's context
    /// states `permission`, as the ceiling's does.
    async fn compact_for_retention(
        &self,
        messages: &mut Conversation,
        session_id: Uuid,
        cancellation: &CancellationToken,
        permission: meka_base::permission::Permission,
    ) -> bool {
        let Some(window) = self.options.turn_retention else {
            return false;
        };
        if messages.len() <= 1 {
            return false;
        }
        let cutoff = meka_base::text::horizon_before(self.store.clock().now(), window);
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
        let window = meka_base::text::format_duration_words(window);
        tracing::info!("compacting for turn retention: a turn in context ended over {window} ago");
        let request = CompactRequest {
            trigger: meka_base::conversation::CompactionTrigger::Retention,
            instructions: Some(format!(
                "Turns older than {window} are deleted once this summary stands in for them; \
                 cover what still matters from them."
            )),
            keep_recent: Some(false),
            request_in_flight: None,
        };
        if let Err(error) = self
            .compact_ahead_of_the_opening(messages, request, cancellation.clone(), permission)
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
        let cutoff = meka_base::text::horizon_before(self.store.clock().now(), window);
        match self.journal.sweep_expired_turns(session_id, cutoff).await {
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
    /// opened on was withdrawn while it was starting, and the save's own failure when the opening
    /// carries a report of background outcomes and nothing else and could not be saved; either
    /// way with the world snapshot rolled back to what the model has seen. The prompt goes in
    /// `ledger` once it is appended, and as saved once it is on disk.
    async fn open_turn(
        &self,
        messages: &mut Conversation,
        session_id: Uuid,
        ledger: &crate::ledger::TurnLedger,
        materials: TurnMaterials,
    ) -> Result<TurnOpening> {
        let TurnMaterials {
            spoken,
            images,
            inbox,
            opened_on,
            report,
            outcomes,
            retention,
            permission,
        } = materials;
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
        // registry and a fresh read tracker. See `meka_tools::subagent::AgentFollowupTool`.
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
        let mut inbox = match self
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
        let says_nothing_else = spoken.is_empty() && images.is_empty() && report.is_none();
        let reports_alone = spoken.is_empty() && images.is_empty() && report.is_some();
        // What the message says beside the items, built once (context block, a report, the words,
        // any input images) and reused for the in-memory append and every persist path below, so
        // attached images survive resume. The report ahead of the words: finished background work
        // is what the words that follow may be about, and a report the model has just read is the
        // one it answers.
        let said = Message::turn_opening(
            context_block,
            report.into_iter().chain(spoken).collect(),
            images,
        );
        // The message is built on the read above and saved in a write of its own, and an item
        // can be taken back between the two, by this process or another: the save then refuses to
        // carry it, and the message is built again without it.
        let opened = loop {
            if says_nothing_else && inbox.is_empty() {
                break Err(MekaError::EmptyPrompt);
            }
            let mut user_message = said.clone();
            // The items' blocks follow everything the message holds so far.
            let late = late_fires(&inbox, user_message.content.len());
            // After the words, one block each: an item is somebody else's message, and joined to
            // the words it would read as part of them.
            user_message
                .content
                .extend(inbox.iter().map(|item| inbox_block(item, false)));
            let inbox_ids: Vec<Uuid> = inbox.iter().map(|item| item.id).collect();
            // Captured around the append rather than in the `TurnRecovery` literal, which is
            // built after a proactive compaction may have moved the conversation under both. See
            // their field documentation for what each one is measured against. The compaction, if
            // it runs, then replaces this with `SUSPECT_FLOOR_AFTER_REWRITE`.
            let suspect_floor = messages.len();
            messages.append(user_message.clone());
            let prompt_only_events = messages.events_len();
            ledger.open_prompt(
                user_message.clone(),
                &outcomes,
                inbox_ids.clone(),
                retention,
                messages.len(),
            );
            // Persist the user message eagerly, before the first provider call, or a crash during
            // the provider round trip would lose it from disk. On a transient database failure
            // the lazy save path retries; `user_eagerly_saved` suppresses double-writes on the
            // happy path.
            let user_event = meka_base::conversation::Event::Append(user_message.clone());
            let reported: Vec<String> = outcomes.iter().map(|task| task.id.clone()).collect();
            let user_eagerly_saved = match self
                .save_event_marking_inbox(session_id, &user_event, &inbox_ids, &reported)
                .await
            {
                Ok(Carried::Saved) => {
                    ledger.prompt_saved();
                    true
                }
                // Nothing was written: the message leaves memory and the ledger as it leaves no
                // row, and what is left of the items opens the turn.
                Ok(Carried::TakenBack(taken_back)) => {
                    messages.pop_unsaved();
                    ledger.forget_prompt();
                    let read = inbox.len();
                    inbox.retain(|item| !taken_back.contains(&item.id));
                    if inbox.len() == read {
                        break Err(taken_back_unnamed());
                    }
                    continue;
                }
                // An opening on outcomes alone that no save takes ends here, ahead of the request.
                // Unsaved, its outcomes are ready as they were, for a turn the store can record;
                // sent, the request is answered into a store that takes no write, and made again
                // at every wake that finds the outcomes ready. Words or an item beside the report
                // are owed an answer, so such an opening goes on to the lazy save.
                Err(error) if reports_alone && inbox.is_empty() => {
                    messages.pop_unsaved();
                    ledger.forget_prompt();
                    break Err(error);
                }
                Err(error) => {
                    tracing::warn!(
                        "failed to persist the user message; retrying on the first provider \
                         response: {error}"
                    );
                    false
                }
            };
            break Ok((
                user_message,
                inbox_ids,
                late,
                suspect_floor,
                prompt_only_events,
                user_eagerly_saved,
            ));
        };
        let (user_message, inbox_ids, late, suspect_floor, prompt_only_events, user_eagerly_saved) =
            match opened {
                Ok(opened) => opened,
                Err(unopened) => {
                    // Everything this turn was opened on was withdrawn while it was starting, or
                    // its opening on outcomes alone could not be saved. No message is sent, so the
                    // world-state snapshot rendered for it goes back to what the model has
                    // actually seen, as a withdrawn prompt's does.
                    *self.last_rendered_world.write().await = world_state_rollback;
                    if resumed {
                        messages.restore_resumed_notice();
                    }
                    return Err(unopened);
                }
            };
        opened_on.record(&inbox_ids);
        self.cells
            .events
            .emit(EngineEvent::TurnOpened { permission })
            .await;
        // Announced here, where every door's opening passes, and after the save, so an attached
        // image's bytes are usually already where a reader of the announcement fetches them; a
        // save that failed files them with the first provider response instead.
        self.cells
            .events
            .emit(EngineEvent::MessageAppended {
                message: user_message.clone(),
                outcomes: outcomes.clone(),
                late,
            })
            .await;
        Ok(TurnOpening {
            user_message,
            inbox_ids,
            world_state_rollback,
            resumed,
            suspect_floor,
            prompt_only_events,
            user_eagerly_saved,
        })
    }

    /// Proactive pre-send compaction; whether one was attempted. [`MekaError::EmptyPrompt`] when
    /// the compaction found nothing left of an opening no save had taken, every item it read
    /// taken back since: the turn has nothing to open on.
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
    ) -> Result<bool> {
        let Some(ceiling) = self.auto_compact_ceiling() else {
            return Ok(false);
        };
        if messages.len() <= 1 {
            return Ok(false);
        }
        let projected = meka_base::tokens::estimate_messages(messages.as_slice())
            .saturating_add(meka_base::tokens::estimate_text(system_prompt));
        if projected <= ceiling {
            return Ok(false);
        }
        let window = self.context_window();
        tracing::info!(
            "proactive compaction: projected {projected} input tokens exceeds the ceiling of \
             {ceiling} on the {window} window"
        );
        match self
            .compact_session(
                messages,
                CompactRequest::new(meka_base::conversation::CompactionTrigger::Proactive),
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
                        .journal
                        .stamp_appended_after_rewrite(&opening.inbox_ids)
                        .await
                {
                    tracing::warn!("failed to stamp the inbox items a rewrite persisted: {error}");
                }
                opening.user_eagerly_saved = true;
            }
            Err(nothing_left @ MekaError::EmptyPrompt) => return Err(nothing_left),
            Err(error) => warn_unless_interrupted("proactive compaction", &error),
        }
        Ok(true)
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
            // A stop undoes an unvindicated repair first. A degrade that has been applied but not
            // yet retried is parked in memory with no `Event::Repair` on disk, and this is the way
            // out of the round that skips the error arm entirely: a repair fires, `continue`
            // returns here, and the turn ends before the provider ever judged it. Leaving it
            // applied would have the model reasoning from a conversation the store has never heard
            // of, while the store still holds the original.
            if run.cancellation.is_canceled() {
                run.recovery
                    .undo_rejected_repair_leaving(self, messages)
                    .await;
                return Err(MekaError::Interrupted);
            }
            self.drop_unrun(std::mem::take(&mut unrun)).await;
            // A server's listing that arrived since the last take joins the registry here, between
            // rounds, so this round's request, its fallback and its calls read one list.
            self.tool_registry.take_staged();

            // Conversation length behind this request, stamped onto `last_accepted_len` when the
            // provider takes it.
            let sent_len = messages.len();
            // The round's own token, a child of the turn's: an inbox interrupt fires it, so the
            // call returns the way a stop makes it return, and `cancellation` still says which of
            // the two happened.
            let round = run.cancellation.token().child_token();
            let mut progress = StreamProgress::default();
            let call_result = self
                .request_round(messages, run, &round, &mut progress)
                .await;
            unrun = std::mem::take(&mut progress.announced);

            let (
                meka_provider::Completion {
                    message: assistant_message,
                    stop,
                    model,
                    usage,
                    response_fields,
                    ..
                },
                loaded,
            ) = match call_result {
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
                    let undone = run.recovery.undo_rejected_repair(messages);
                    if !rejection_may_blame_content(&error, progress.content_started) {
                        // The turn ends here, with no tier after the one it announced.
                        if undone {
                            say_the_content_is_back(self).await;
                        }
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
                                Some(meka_base::conversation::ReplyCut::Failed),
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
                            .events
                            .emit(EngineEvent::Notice(meka_base::ports::Notice::warn(
                                THINKING_RETRY_NOTICE.to_string(),
                            )))
                            .await;
                        continue;
                    }
                    // A verdict on a conversation another profile or model produced, the
                    // provider's rejection or Meka's own refusal over the profile's size limit,
                    // is the switcher's to handle, so nothing of the turn is degraded for it: a
                    // fallback's is the operator's, who tests the chain, and the first request
                    // since the session's own switch is the person's, who is told how to go on. A
                    // sub-agent says nothing: its failure reaches its parent, whose screen a
                    // notice would reach, where compacting compacts the parent. An outage is no
                    // verdict on the conversation, so it takes the reprieve and the degrade below.
                    if let Some(refuser) = Refuser::of(&error) {
                        if self.serving_fallback().is_some() {
                            return Err(error);
                        }
                        if let Some(previous) = self.switched_from().await {
                            if self.role.is_root() {
                                self.cells
                                    .events
                                    .emit(EngineEvent::Notice(meka_base::ports::Notice::warn(
                                        switch_rejected_notice(&previous, refuser),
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
                run.recovery
                    .undo_rejected_repair_leaving(self, messages)
                    .await;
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
            // Ahead of the stamp, which a task that dies inside it leaves done: from here on the
            // turn may append after its prompt, and the settle of a dead turn, which cannot count
            // the log's rows, keeps a prompt it cannot tell from what followed.
            run.ledger.request_accepted();
            match self.journal.mark_delivered(session_id).await {
                Ok(item_ids) if !item_ids.is_empty() => {
                    self.cells
                        .events
                        .emit(EngineEvent::InboxDelivered { item_ids })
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
            let redacted = std::mem::take(&mut *meka_base::sync::lock(&self.pending_redactions));
            meka_base::sync::lock(&self.redactions_told).clear();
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
                    meka_base::conversation::ReplyRecord {
                        stop: None,
                        cut: Some(meka_base::conversation::ReplyCut::Stopped),
                        ..record
                    }
                } else {
                    // The reply ended before the stop, so it is said as every reply that ends
                    // is, the way a replay of the log says it.
                    if !self.options.streaming {
                        self.show_whole_reply(&assistant_message).await;
                    }
                    if assistant_message.holds_no_answer() {
                        self.cells.events.emit(EngineEvent::NoAnswer).await;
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
                let record = meka_base::conversation::ReplyRecord {
                    stop: None,
                    cut: Some(meka_base::conversation::ReplyCut::Interrupted),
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
                self.cells.events.emit(EngineEvent::NoAnswer).await;
            }

            if should_nudge_thinking_only(
                has_tool_calls,
                has_visible_text,
                &stop_reason,
                run.recovery.thinking_only_nudged,
            ) {
                let reply = meka_base::conversation::RecordedMessage {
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
                    meka_tools::checklist::reported_tasks(&self.store, session_id, &state).await;
                let open = state.open_items(&reported).len();
                if should_nudge_checklist(
                    has_tool_calls,
                    &stop_reason,
                    open,
                    run.recovery.checklist_nudges,
                    run.recovery.checklist_nudges_this_turn,
                ) {
                    let nudge = prompt::render_checklist_nudge(&state, &reported);
                    let reply = meka_base::conversation::RecordedMessage {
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
                            meka_base::ports::Notice::checklist_left_open(
                                open,
                                CHECKLIST_NUDGES_PER_TURN,
                                true,
                            )
                        } else {
                            meka_base::ports::Notice::checklist_left_open(
                                open,
                                CHECKLIST_NUDGE_LIMIT,
                                false,
                            )
                        };
                    self.cells.events.emit(EngineEvent::Notice(notice)).await;
                }
            }

            // Append in memory now so the next iteration sees the full state; defer the DB save
            // to the branches below (atomic with results on the tool path, standalone otherwise).
            messages.append(assistant_message.clone());
            let round_events = vec![meka_store::RecordedEvent::reply(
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
                    if self
                        .append_reply_arrivals(session_id, messages, &round_events, arrivals)
                        .await?
                    {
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
            // What the round runs is what its message holds, and a call the stream announced that
            // the message does not hold is not among them.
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
            // A call the stream opened and never showed as started is shown as it runs: one the
            // reply closed without its end, refused for the arguments that never finished, and one
            // that closed as an inbox interrupt landed on a reply that had ended whole.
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
                            .events
                            .emit(EngineEvent::ToolCallStarted {
                                id: id.clone(),
                                name: name.clone(),
                                input: input.clone(),
                                display_summary: meka_tools::resolve_primary_param(name, input),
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
                    .events
                    .emit(EngineEvent::ReplyStopped { stop_reason })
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
    pub(super) async fn take_arrivals(
        &self,
        session_id: Uuid,
        carried: &[Uuid],
    ) -> BoundaryArrivals {
        // Only where the switch is on: a worker, and a session on a host that turned it off, has
        // no task to report and pays no query per round. The turn is running, so the readiness
        // question the hosts' claim asks first is answered.
        let Arrived {
            items,
            mut outcomes,
        } = self
            .arrivals
            .take(session_id, carried, self.background_enabled())
            .await;
        // An outcome is ready until a save delivers it, so one the turn holds already, for a
        // message not saved yet, is read here again: left out, since that message carries it.
        let held = self
            .turn_ledger()
            .map(|ledger| ledger.claimed())
            .unwrap_or_default();
        outcomes.retain(|outcome| !held.iter().any(|held| held.id == outcome.id));
        // Held by the turn until the message that carries them is saved, or they are let go.
        self.in_ledger(|ledger| ledger.claim(&outcomes));
        BoundaryArrivals::new(items, outcomes)
    }

    /// The tools a request carries for `conversation`, with the deferred tools the model has
    /// loaded in it, both read off the wire serving now.
    pub(super) fn request_tools(&self, conversation: &Conversation) -> RequestTools {
        let loaded = meka_tools::load_tool::loaded_tool_names(
            conversation,
            self.tool_registry.deferred_tool_delivery(),
        );
        let active = self.tool_registry.active_tools(&loaded);
        RequestTools { loaded, active }
    }

    /// One request: the active tool set, the overhead it costs the gauge, and the provider's
    /// answer, streamed or whole, with the deferred tools the model has loaded as the wire that
    /// served it counts them, which the tool round holds the reply's calls to.
    async fn request_round(
        &self,
        messages: &Conversation,
        run: &mut TurnRun,
        round: &CancellationToken,
        progress: &mut StreamProgress,
    ) -> Result<(meka_provider::Completion, Vec<String>)> {
        // Whatever a request that never reached this point reported is not about the view this
        // request is built from.
        meka_base::sync::lock(&self.pending_redactions).clear();
        // The conversation as it stands, whole. The context ceiling and compaction are its only
        // bound: a cap on the message count drops history nothing has summarized, and the model
        // forgets it with no trace on any surface. Copied for the streaming path alone, whose
        // spawned task needs an owned slice.
        let api_messages: &[Message] = messages.as_slice();

        // Recompute the active tool set every iteration so a `tool_load` call earlier in this
        // turn becomes visible to the model on the very next request, without mutating any
        // registry state.
        //
        // Handed the conversation whole, since where a load is read turns on the wire: its log on
        // one that appends, whose array keeps a tool a compaction summarized the load of, and
        // its view on every other, where the schema is in the window.
        let tools = self.request_tools(messages);
        // What a fallback onto another profile sends instead: which tools a wire carries, and how
        // it carries the deferred ones, are the serving profile's, and so is which of them count
        // as loaded.
        let rebuild = || self.request_tools(messages);

        // The part of the window that is not conversation, for `context_check` to report.
        // Re-stamped per round because the active tool set grows as `tool_load` pulls in deferred
        // schemas. Written, never read by the agent: an estimate is fine for informing the
        // model's decision, while the agent's own thresholds run off the provider's exact
        // numbers.
        self.cells.context_overhead.store(
            meka_base::tokens::estimate_text(&run.system_prompt)
                .saturating_add(tools.active.schema_tokens),
            std::sync::atomic::Ordering::Relaxed,
        );

        let watcher = watch_for_interrupts(
            Arc::clone(&self.arrivals),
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
        // surfaces notices in it (no event channel); they are told through `Events` here so the
        // user sees the same advisories the streaming path emits inline via `StreamEvent::Notice`.
        let call_result = if self.options.streaming {
            self.run_streaming(
                Arc::clone(&run.system_prompt),
                Arc::from(api_messages),
                tools,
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
                    CompletionRequest::new(
                        &run.system_prompt,
                        api_messages,
                        &tools.active.definitions,
                    )
                    .with_deferred_tools(&tools.active.deferred_definitions)
                    .attributed(request_attribution),
                    Some(&rebuild),
                    round,
                    round,
                )
                .await
            {
                Ok((mut completion, rebuilt)) => {
                    for notice in std::mem::take(&mut completion.notices) {
                        self.forward_notice(notice).await;
                    }
                    let served = rebuilt.unwrap_or(tools);
                    Ok((completion, served.loaded))
                }
                Err(error) => Err(error),
            }
        };
        // Before the tools run, or the poll would go on for the length of the round.
        drop(watcher);
        call_result
    }

    /// The provider accepted the request: everything in it is known-good, its usage is the
    /// occupancy the gauge and the ceiling read, and it counts toward the turn.
    async fn accept_round(
        &self,
        run: &mut TurnRun,
        sent_len: usize,
        usage: &meka_base::stats::TokenUsage,
        cut: bool,
    ) {
        // Only what comes after the accepted body can be blamed for a later rejection, what a
        // reload brought back included.
        self.last_accepted_len
            .store(sent_len, std::sync::atomic::Ordering::Relaxed);
        self.note_served();
        *meka_base::sync::lock(&self.unaccepted_from) = None;
        run.recovery.note_request_accepted();
        // Counted toward the turn before anything here is awaited, so a task that dies in the
        // gauge's write below has its row closed with what the round spent.
        run.ledger.add_rounds(usage);

        // Total of all tiers including output = everything in context as of this exchange, which
        // is what the next request re-sends (minus the new user prompt). Summing the input tiers
        // + output (Claude reports cached tokens in separate fields) is the true occupancy and
        // what the `/status` gauge and the auto-compact ceiling read.
        //
        // Unless the stream was cut before it measured anything: a stream a stop ends before its
        // last event, on a backend that reports usage there alone (both OpenAI wires), has
        // measured nothing, and recording its zero would read as an empty context: the ceiling
        // check would stay silent until the next uncut round. The last measurement stands
        // instead. A reply that arrived whole and reports nothing is recorded all the same: a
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
    /// The blocking path returns the message whole, with no event channel to have put anything on
    /// while it was being written. Every host renders assistant text from `AssistantTextDelta` and
    /// nothing else carries it, so without this a turn that succeeded shows the user nothing at
    /// all. Emitted per round, matching the streaming path, so text the model writes before a tool
    /// call still precedes the indicator `execute_tool_calls` emits for it, and ahead of the
    /// thinking-only nudge, so a round that reasoned without answering still shows its reasoning as
    /// it does when streaming.
    ///
    /// Reasoning goes through the same shape, delta then block, which is what makes
    /// `ThinkingDelta`'s promise hold on this path too: a host reading the deltas gets one covering
    /// the whole block rather than nothing at all.
    async fn show_whole_reply(&self, assistant_message: &Message) {
        for block in &assistant_message.content {
            match block {
                // A refusal's words are the model's, shown as a streamed one's are.
                ContentBlock::Text { text, .. } | ContentBlock::Refusal { text, .. } => {
                    self.cells
                        .events
                        .emit(EngineEvent::AssistantTextDelta(text.clone()))
                        .await;
                }
                // `trim` rather than `is_empty`, matching the question replay asks of the same
                // block in the screen's `meka_tui::model::rows::draw_row`: a block of whitespace
                // has nothing to show, and the two must not disagree about that or a resumed
                // transcript gains a block the live turn skipped.
                ContentBlock::Thinking { parts, .. }
                    if !meka_base::conversation::reasoning_text(parts)
                        .trim()
                        .is_empty() =>
                {
                    let thinking = meka_base::conversation::reasoning_text(parts);
                    self.cells
                        .events
                        .emit(EngineEvent::ThinkingDelta(thinking.clone()))
                        .await;
                    self.cells
                        .events
                        .emit(EngineEvent::ThinkingBlock { content: thinking })
                        .await;
                }
                ContentBlock::RedactedThinking { .. } => {
                    self.cells.events.emit(EngineEvent::RedactedThinking).await;
                }
                _ => {}
            }
        }
    }

    /// Tell `Events` each call in `unrun` will not run.
    async fn drop_unrun(&self, unrun: Vec<(String, bool)>) {
        for (id, started) in unrun {
            self.cells
                .events
                .emit(EngineEvent::ToolCallDropped { id, started })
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
        round_events: Vec<meka_store::RecordedEvent>,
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

        if let Err(error) = meka_tools::scratchpad::save_explicit_scratchpad_results(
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
        if let Err(error) = meka_tools::scratchpad::persist_oversized_results(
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
        let mut arrivals = self
            .take_arrivals(session_id, &run.recovery.inbox_ids)
            .await;

        // Save assistant + tool-results together in one transaction. Both rows commit or neither
        // does: no dangling assistant-with-tool_use that the provider would reject on the next
        // iteration. An item taken back between the boundary's read and the save is not carried:
        // the results message is built again without it, and keeps its results.
        let (result_message, saved) = loop {
            let mut content = tool_results.clone();
            content.extend(arrivals.blocks());
            let result_message = Message {
                role: Role::User,
                content,
                provider_fields: None,
            };
            let mut events = round_events.clone();
            events.push(meka_base::conversation::Event::Append(result_message.clone()).into());
            match self.save_carrying(session_id, events, &arrivals).await {
                Ok(Carried::TakenBack(taken_back)) => {
                    if let Err(error) = arrivals.without(&taken_back) {
                        break (result_message, Err(error));
                    }
                }
                saved => break (result_message, saved.map(drop)),
            }
        };
        // The results reach memory whatever the save answered, for the same reason. The tools have
        // run, so the only conversation that describes what happened is one that ends on their
        // results; breaking out with the assistant's calls still unanswered leaves the session
        // rejected by the provider on every later turn until a `/rewind`. A store that cannot take
        // the round leaves disk one round behind memory until the next turn, which starts from what
        // the store holds, as a resume does: a prompt with no reply, never a half round, since the
        // pair is written as one unit or not at all.
        let tool_calls = result_message.content.len();
        messages.append(result_message);
        saved.map_err(|error| {
            tracing::warn!(
                "failed to persist a tool round ({tool_calls} tool call(s)); a resume will not \
                 carry it: {error}"
            );
            error
        })?;
        arrivals.announce(&self.cells.events).await;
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
        let Some(request) = meka_base::sync::lock(&self.cells.pending_compaction).take() else {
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
                        CompactRequest::new(meka_base::conversation::CompactionTrigger::Reactive)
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

    /// Settle the turn whatever its result, from its ledger: the counters and the row, the usage
    /// event, what becomes of a prompt the turn could not answer, the outcomes no saved message
    /// carries, and a compaction request the loop's own drain never reached.
    async fn settle_turn(
        &self,
        messages: &mut Conversation,
        run: TurnRun,
        opening: &TurnOpening,
        result: &Result<TurnOutcome>,
    ) {
        let TurnRun {
            session_id,
            turn_id,
            cancellation,
            recovery,
            ledger,
            ..
        } = run;
        // Rolled into the session-level counters surfaced by `/status` here rather than inside
        // the round, so a single reading reflects whole turns; the row closes beside them, so a
        // reader that was not watching learns how the turn ended and what it spent. The serving
        // fallback is read before the turn's scope drops and the named profile comes back.
        let (ending, spent) = self
            .close_from_ledger(
                &ledger,
                result.as_ref().map(|outcome| outcome.stop_reason),
                cancellation.reason(),
                self.serving_fallback(),
            )
            .await;
        if result.is_ok() {
            // The usage event doubles as the completed turn's summary (the HTTP blocking response
            // carries it); a failed turn answers with its error, and `/status` reads the stats.
            self.cells.events.emit(EngineEvent::TokenUsage(spent)).await;
            self.cells.events.emit(EngineEvent::TurnFinished).await;
        }

        // What settling decides on is the ledger's, which `TurnRecovery` mirrors where the
        // recovery paths read and write it as the turn goes. A site that moves one and not the
        // other fails here, under every test that ends a turn, rather than in a dead turn's
        // settle, which reads the ledger alone.
        let prompt = ledger.prompt();
        debug_assert!(
            prompt.is_some(),
            "a turn that opened has its prompt in its ledger"
        );
        if let Some(prompt) = prompt {
            debug_assert_eq!(
                (prompt.saved, &prompt.inbox_ids, prompt.retention),
                (recovery.user_saved, &recovery.inbox_ids, recovery.retention),
                "the ledger's prompt agrees with the turn's working copy"
            );
            self.settle_prompt(
                messages, session_id, &recovery, &ledger, &prompt, opening, result,
            )
            .await;
        }
        // What no saved message carries is the turn's to let go of: the outcomes of a prompt no
        // save took, as a round's failed save does ([`Agent::save_carrying`]), on the same terms:
        // a session that stays loaded may read them twice. Every outcome a round held was saved
        // or let go as the round was, so a prompt on disk leaves the turn holding nothing, and a
        // site that saves without telling the ledger fails here.
        let claimed = ledger.claimed();
        debug_assert!(
            claimed.is_empty() || ledger.prompt().is_some_and(|prompt| !prompt.saved),
            "a turn whose prompt is on disk holds no outcome claimed: {claimed:?}"
        );
        self.put_back(&claimed);

        // The sweeper for a request the tool loop's own drain never reached: a turn that parked
        // one and then failed before that drain. Dropped rather than acted on, since that turn has
        // just popped or repaired its own messages, and emptied so it cannot fire against a later,
        // unrelated turn; the agent can ask again on a turn that works. A turn that ended well
        // drained its request already, since a tool call is never a turn's last round.
        drop(meka_base::sync::lock(&self.cells.pending_compaction).take());
        // Last, since a feed built from it closes on it: nothing the turn says follows, its
        // prompt's withdrawal included.
        self.cells
            .events
            .emit(EngineEvent::TurnEnded { turn_id, ending })
            .await;
    }

    /// What becomes of a prompt its turn did not answer, by the turn's `result` and the ledger's
    /// `prompt`: withdrawn when its caller produces it again and nothing followed it, saved when it
    /// is kept and never reached the disk, popped when it carries nothing that exists nowhere
    /// else and never reached the disk.
    #[allow(
        clippy::too_many_arguments,
        reason = "the turn's state, its ledger, the prompt it opened with and how it ended"
    )]
    async fn settle_prompt(
        &self,
        messages: &mut Conversation,
        session_id: Uuid,
        recovery: &TurnRecovery,
        ledger: &crate::ledger::TurnLedger,
        prompt: &crate::ledger::LedgerPrompt,
        opening: &TurnOpening,
        result: &Result<TurnOutcome>,
    ) {
        match result {
            // A prompt its caller will produce again is withdrawn when the turn produced nothing
            // at all, however it ended: a recurring schedule regenerates it on its next occurrence,
            // and a drained `meka serve` hands the occurrence back, so keeping it guarantees a
            // duplicate; an HTTP client that asked for this resends. The log-length condition is
            // the one that decides: an unchanged count since the prompt means nothing appended,
            // where the materialized tail alone cannot tell a prompt from a compaction summary.
            // `a_fire_interrupted_before_it_began_withdraws_its_prompt` pins the shape.
            Err(_)
                if prompt.retention == PromptRetention::Withdraw
                    && messages.events_len() == recovery.prompt_only_events
                    && messages.ends_on_a_turn_opening() =>
            {
                // A prompt that stays carries its world state and its resumed notice into the next
                // request, so neither is owed again.
                if recovery
                    .withdraw_unanswered_prompt(self, session_id, messages)
                    .await
                {
                    ledger.prompt_withdrawn();
                    *self.last_rendered_world.write().await = opening.world_state_rollback.clone();
                    if opening.resumed {
                        messages.restore_resumed_notice();
                    }
                }
            }
            Err(MekaError::Interrupted) if !prompt.saved => {
                match self
                    .save_unsaved_prompt(session_id, &prompt.message, &prompt.inbox_ids)
                    .await
                {
                    Ok(()) => ledger.prompt_saved(),
                    Err(error) => {
                        tracing::warn!("failed to save user message on interruption: {error}");
                    }
                }
            }
            // Saved rather than popped, because `Keep` means the prompt carries something that
            // exists nowhere else: a person's words, or the report of an outcome the model has
            // read by now. This arm is reached only when the eager persist failed, and the save
            // made here delivers the outcomes the prompt carries, as the eager one would have.
            //
            // Reached by dropping `messages` under a live connection; see
            // `a_kept_prompt_survives_a_turn_whose_store_could_not_persist_it`.
            //
            // Never an opening its turn found nothing left of, every item it carried taken back:
            // saved as it reads, it would carry them into the conversation, so it is popped below
            // whatever its retention says.
            Err(error)
                if !matches!(error, MekaError::Interrupted | MekaError::EmptyPrompt)
                    && !prompt.saved
                    && prompt.retention == PromptRetention::Keep =>
            {
                match self
                    .save_unsaved_prompt(session_id, &prompt.message, &prompt.inbox_ids)
                    .await
                {
                    Ok(()) => ledger.prompt_saved(),
                    Err(error) => {
                        tracing::warn!("failed to save user message after a failed turn: {error}");
                    }
                }
            }
            Err(error) if !matches!(error, MekaError::Interrupted) && !prompt.saved => {
                if messages.pop_unsaved().is_some() {
                    ledger.prompt_withdrawn();
                    self.cells.events.emit(EngineEvent::PromptWithdrawn).await;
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
        // Every arm that takes the prompt back shortens the view, past a request a provider
        // accepted when the reply it began was recorded and left out.
        self.keep_accepted_within(messages.len());
    }

    /// Hand a provider advisory to `Events`, counting what it reports against this session.
    ///
    /// Counted here rather than by the provider, which is cached per profile and cannot tell whose
    /// session the request was. The one door for the turn's two attempt paths and both compaction
    /// requests, so a redaction during a summary reaches `/status` like one during a turn.
    pub(super) async fn forward_notice(&self, notice: meka_base::ports::Notice) {
        if let Some(redaction) = &notice.redaction {
            // A retried attempt rebuilds the same body and reports the same positions again, and
            // so does the request after a round that failed once it reported them. Each is
            // recorded once, and a report that tells of none the turn has not told is neither
            // counted nor shown: the counters would otherwise grow with every failure, and the
            // user would read one redaction as two.
            {
                let mut pending = meka_base::sync::lock(&self.pending_redactions);
                for position in &redaction.positions {
                    if !pending.contains(position) {
                        pending.push(position.clone());
                    }
                }
            }
            let adds_nothing = {
                let mut told = meka_base::sync::lock(&self.redactions_told);
                let fresh: Vec<_> = redaction
                    .positions
                    .iter()
                    .filter(|position| !told.contains(position))
                    .cloned()
                    .collect();
                let adds_nothing = fresh.is_empty() && !redaction.positions.is_empty();
                told.extend(fresh);
                adds_nothing
            };
            if adds_nothing {
                return;
            }
            self.session_stats.record_redaction(redaction);
        }
        self.cells.events.emit(EngineEvent::Notice(notice)).await;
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
        record: meka_base::conversation::ReplyRecord,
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

    /// Answer a reply that ended the turn with what arrived while it was written: the reply, in
    /// `round_events`, and the arrivals behind it saved as one unit, the items stamped with it, so
    /// the next request carries them and the turn goes on. Whether it does: with nothing arrived,
    /// or every item of it taken back before the save and no outcome beside them, nothing is
    /// written, and the reply is its caller's to save and end the turn on.
    async fn append_reply_arrivals(
        &self,
        session_id: Uuid,
        messages: &mut Conversation,
        round_events: &[meka_store::RecordedEvent],
        mut arrivals: BoundaryArrivals,
    ) -> Result<bool> {
        let arrived = loop {
            if arrivals.is_empty() {
                return Ok(false);
            }
            let arrived = Message {
                role: Role::User,
                content: arrivals.blocks(),
                provider_fields: None,
            };
            let mut events = round_events.to_vec();
            events.push(meka_base::conversation::Event::Append(arrived.clone()).into());
            match self.save_carrying(session_id, events, &arrivals).await? {
                Carried::Saved => break arrived,
                Carried::TakenBack(taken_back) => arrivals.without(&taken_back)?,
            }
        };
        messages.append(arrived.clone());
        tracing::info!(
            "{count} item(s) arrived while the reply was written; the turn continues",
            count = arrivals.items().len() + arrivals.outcomes().len()
        );
        self.announce_arrived(arrived, &arrivals).await;
        Ok(true)
    }

    /// Announce the message an interrupt appended whole, as the opening is announced. Items that
    /// joined the cut opening instead are blocks added to a message announced already, which
    /// [`BoundaryArrivals::announce`] announces as such.
    async fn announce_arrived(&self, arrived: Message, arrivals: &BoundaryArrivals) {
        self.cells
            .events
            .emit(EngineEvent::MessageAppended {
                message: arrived,
                outcomes: arrivals.outcomes().to_vec(),
                // Behind the report, as `BoundaryArrivals::blocks` puts them.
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
        partial: Option<(Message, meka_base::conversation::ReplyRecord)>,
    ) -> Result<()> {
        use meka_base::conversation::Event;

        // The cut is spent either way: with nothing to carry, the request is repeated as it stood,
        // and what arrived of the reply is recorded and left out of the context.
        let mut arrivals = self.take_arrivals(session_id, &recovery.inbox_ids).await;
        if arrivals.is_empty() {
            if let Some((reply, record)) = partial {
                self.record_cut_reply(session_id, messages, recovery, prompt, reply, record, false)
                    .await;
            }
            return Ok(());
        }
        if let Err(error) = recovery.ensure_prompt_saved(self, session_id, prompt).await {
            self.put_back(arrivals.outcomes());
            return Err(error);
        }
        // What streamed, as it arrived, for a cut left with nothing to carry after all: every
        // item it read taken back ahead of its save.
        let streamed = partial.clone();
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
        // The message that carries what arrived, saved with the rows of what streamed ahead of
        // it: appended whole, or the trailing user message with the items joined onto it. Built
        // again without an item taken back between the read and the save, which the save refuses
        // to carry; memory moves only once a save has taken it.
        let (carrying, ids) = loop {
            let ids = arrivals.item_ids();
            let blocks = arrivals.blocks();
            let (rows, carrying) = match (&partial, tail_is_user) {
                (Some((_, rows, _)), _) => {
                    let arrived = Message {
                        role: Role::User,
                        content: blocks,
                        provider_fields: None,
                    };
                    let mut rows = rows.clone();
                    rows.push(Event::Append(arrived.clone()).into());
                    (rows, arrived)
                }
                (None, true) => {
                    let mut joined =
                        messages
                            .as_slice()
                            .last()
                            .cloned()
                            .unwrap_or_else(|| Message {
                                role: Role::User,
                                content: Vec::new(),
                                provider_fields: None,
                            });
                    joined.content.extend(blocks);
                    let mut rows = leading_rows.clone();
                    rows.push(
                        Event::Repair {
                            replaced_count: 1,
                            messages: Vec::new(),
                        }
                        .into(),
                    );
                    rows.push(Event::Append(joined.clone()).into());
                    if prompt_stood_alone {
                        // Told ahead of the write what the join makes of the prompt: a task that
                        // dies inside the write leaves the settle of its turn nothing else to
                        // judge the stored prompt by, and one the write joined a report onto is
                        // that report's only copy.
                        let retention = meka_tools::background::retention_carrying(
                            arrivals.outcomes(),
                            recovery.retention,
                        );
                        self.in_ledger(|ledger| ledger.prompt_joining(ids.clone(), retention));
                    }
                    (rows, joined)
                }
                (None, false) => {
                    let arrived = Message {
                        role: Role::User,
                        content: blocks,
                        provider_fields: None,
                    };
                    let mut rows = leading_rows.clone();
                    rows.push(Event::Append(arrived.clone()).into());
                    (rows, arrived)
                }
            };
            match self.save_carrying(session_id, rows, &arrivals).await? {
                Carried::Saved => break (carrying, ids),
                Carried::TakenBack(taken_back) => {
                    // The refused write joined nothing onto the prompt.
                    self.in_ledger(crate::ledger::TurnLedger::prompt_not_joined);
                    arrivals.without(&taken_back)?;
                    if arrivals.is_empty() {
                        if let Some((reply, record)) = streamed {
                            self.record_cut_reply(
                                session_id, messages, recovery, prompt, reply, record, false,
                            )
                            .await;
                        }
                        return Ok(());
                    }
                }
            }
        };
        // The message appended whole, announced after the notice of the cut, as the message it
        // carries is read after the reason for it; items joined onto the opening are announced
        // by the events that name blocks added to a message, below.
        let mut appended_whole: Option<Message> = None;
        match (partial, tail_is_user) {
            (Some((reply, _, view)), _) => {
                apply_cut_reply(messages, reply, view);
                messages.append(carrying.clone());
                appended_whole = Some(carrying);
            }
            (None, true) => {
                let joined = carrying;
                let joined_the_prompt = prompt_stood_alone.then(|| (joined.clone(), ids.clone()));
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
                recovery.retention = meka_tools::background::retention_carrying(
                    arrivals.outcomes(),
                    recovery.retention,
                );
                let retention = recovery.retention;
                self.in_ledger(|ledger| ledger.prompt_joined(joined_the_prompt, retention));
            }
            (None, false) => {
                apply_leading(messages);
                messages.append(carrying.clone());
                appended_whole = Some(carrying);
            }
        }
        let count = arrivals.items().len();
        if count > 0 {
            tracing::info!("an inbox interrupt cut the provider call; {count} item(s) appended");
            let text = match arrivals.items() {
                [
                    meka_base::inbox::InboxItem {
                        origin:
                            meka_base::inbox::InboxOrigin::Sent {
                                source: Some(source),
                            },
                        ..
                    },
                ] => format!("Interrupted the answer to read a message from '{source}'."),
                [_] => "Interrupted the answer to read a message.".to_string(),
                _ => format!("Interrupted the answer to read {count} messages."),
            };
            self.cells
                .events
                .emit(EngineEvent::Notice(meka_base::ports::Notice::info(text)))
                .await;
        }
        // A report inside a message appended whole is announced with that message; one joined
        // onto the opening is a block added to a message, and `task.reported` names it.
        match appended_whole {
            Some(arrived) => self.announce_arrived(arrived, &arrivals).await,
            None => arrivals.announce(&self.cells.events).await,
        }
        Ok(())
    }

    /// Streaming provider call with bounded retry-with-backoff on transient failures
    /// ([`MekaError::RetryableProvider`]): 429/5xx (including Anthropic's 529 "overloaded") and,
    /// for Claude, a mid-stream `event: error` of a retryable type. Each attempt runs
    /// [`Self::run_streaming_attempt`] fresh (new channel, new spawned task, all accumulator state
    /// reinitialized); retries only fire when that attempt reports `content_started == false`, i.e.
    /// nothing has been told through `Events` yet this attempt; retrying after the user has already
    /// seen partial output would duplicate or corrupt what's on screen. An attempt writes nothing
    /// to the store: what a round records is written by its caller once this returns, so a
    /// discarded attempt never leaves a partial write behind.
    #[allow(
        clippy::too_many_arguments,
        reason = "one argument per request field, as the request has"
    )]
    pub(super) async fn run_streaming(
        &self,
        system_prompt: Arc<str>,
        messages: Arc<[Message]>,
        request_tools: RequestTools,
        rebuild: &(dyn Fn() -> RequestTools + Sync),
        attribution: meka_provider::Attribution,
        cancellation: CancellationToken,
        progress: &mut StreamProgress,
    ) -> Result<(meka_provider::Completion, Vec<String>)> {
        let (mut loaded, mut tools, mut deferred_tools) = request_tools.shared();
        let mut retries = 0u32;
        let mut started = tokio::time::Instant::now();
        loop {
            // A call the attempt given up for this one announced will not run, which a host still
            // showing it is told before this attempt can announce a call under the same id, as a
            // provider that numbers its calls does.
            self.drop_unrun(std::mem::take(&mut progress.announced))
                .await;
            // Reported back out as well as read here, because `run_turn` needs the same fact for
            // the same reason: whatever it does with a failure, it must not re-send a request whose
            // output the user has already seen.
            *progress = StreamProgress::default();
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
                    return Ok((value, loaded));
                }
                Err(error) => match should_retry_provider_error(
                    &error,
                    progress.content_started,
                    retries,
                    started.elapsed(),
                ) {
                    Some(delay) => {
                        retries += 1;
                        let ceiling = meka_provider::retry::MAX_PROVIDER_RETRIES;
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
                            (loaded, tools, deferred_tools) = rebuild().shared();
                            continue;
                        }
                        return Err(self.attribute_overflow(error, &messages));
                    }
                },
            }
        }
    }

    /// A single streaming attempt: spawns `provider.stream(...)`, drains its `StreamEvent`s into a
    /// `Message`. `content_started` is set the instant anything user-visible is told through
    /// `Events`; see [`Self::run_streaming`], which reads it back to decide whether a failure is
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
        attribution: meka_provider::Attribution,
        cancellation: CancellationToken,
        progress: &mut StreamProgress,
    ) -> Result<meka_provider::Completion> {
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
                        .with_deferred_tools(&deferred_tools)
                        .attributed(attribution),
                    event_sender,
                    cancellation_clone,
                )
                .await
        });

        let mut accumulator = meka_provider::MessageAccumulator::new();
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
                    Some(EngineEvent::ThinkingDelta(text))
                }
                StreamEvent::ThinkingProgress { estimated_tokens } => {
                    Some(EngineEvent::ThinkingProgress {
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
                StreamEvent::RedactedThinking { .. } => Some(EngineEvent::RedactedThinking),
                // A refusal's words are the model's, shown as it streams them.
                StreamEvent::TextDelta(text) | StreamEvent::RefusalDelta(text) => {
                    Some(EngineEvent::AssistantTextDelta(text.clone()))
                }
                StreamEvent::ToolUseStart { id, name } => Some(EngineEvent::ToolCallComposing {
                    id: id.clone(),
                    name: name.clone(),
                }),
                // A call that closes once the attempt was stopped is kept with the reply and not
                // drawn, whether its driver closed what the stop left open or the model finished
                // it as the stop landed: a stopped reply's calls never run, and
                // [`EngineEvent::ToolCallComposing`] promises that none is shown as started. One
                // that runs all the same, its reply having ended whole as an inbox interrupt
                // landed, is shown as its round runs it.
                StreamEvent::ToolUseEnd { .. } | StreamEvent::ToolCallRefused { .. }
                    if cancellation.is_cancelled() =>
                {
                    None
                }
                StreamEvent::ToolUseEnd {
                    id, name, input, ..
                } => Some(EngineEvent::ToolCallStarted {
                    id: id.clone(),
                    name: name.clone(),
                    input: input.clone(),
                    display_summary: meka_tools::resolve_primary_param(name, input),
                    unparsed: None,
                }),
                // A malformed call arrived. The accumulator keeps a `ToolUse` block with `{}` for
                // its arguments and what the model sent beside it, so the assistant message stays
                // valid for the round trip and dispatch refuses the call rather than run it on
                // arguments the model did not give. Shown the same way.
                StreamEvent::ToolCallRefused {
                    id, name, unparsed, ..
                } => Some(EngineEvent::ToolCallStarted {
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
                    // never reached, so a host drawing a live indicator would hold its line open,
                    // and the log below would print onto that row. Sent unconditionally because
                    // every host ignores it when nothing is drawn.
                    self.cells.events.emit(EngineEvent::ThinkingEnded).await;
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
    async fn draw(&self, event: EngineEvent, progress: &mut StreamProgress) {
        match &event {
            // Marked like a text delta marks the answer, and for the same reason: this is model
            // output a consumer now holds, and a retry would send it again. Asked of the session's
            // events rather than assumed, because reasoning is the *first* thing a turn produces:
            // marking every turn that reasoned would refuse the retry for almost any mid-turn
            // failure, which is exactly when an overloaded provider needs one. Events that keep no
            // reasoning lose nothing to a retry.
            EngineEvent::ThinkingDelta(_) => {
                if !self.cells.events.may_retry_silently() {
                    progress.content_started = true;
                }
            }
            EngineEvent::ThinkingBlock { .. }
            | EngineEvent::RedactedThinking
            | EngineEvent::AssistantTextDelta(_) => progress.content_started = true,
            // Deliberately does not set `content_started`, for the same reason a thinking
            // indicator doesn't: a call whose arguments never finish produced no output, and the
            // flag is what decides whether a mid-stream failure is still safe to retry.
            EngineEvent::ToolCallComposing { id, .. } => {
                progress.announced.push((id.clone(), false));
            }
            EngineEvent::ToolCallStarted { id, .. } => {
                progress.content_started = true;
                progress.started(id);
            }
            // A thinking indicator is transient, erased by the host, not output the turn produced:
            // counting it would make an interrupted think look like a partial answer.
            _ => {}
        }
        self.cells.events.emit(event).await;
    }
}

/// How a thought ends on the surfaces: as a block when it has `words` to show, else as the end of
/// one that showed none.
///
/// Whether there is anything to *show* is the question the screen's
/// `meka_tui::model::rows::draw_row` asks of the same block on replay, so a resumed transcript
/// cannot gain or lose a block against the live turn. Nothing to render still ends the thought, so
/// a host showing a live indicator can close it instead of holding the line open for an event that
/// may never come.
fn thought_end(words: String) -> EngineEvent {
    if words.trim().is_empty() {
        EngineEvent::ThinkingEnded
    } else {
        EngineEvent::ThinkingBlock { content: words }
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
    fn arrive(&mut self, place: u64, drawn: EngineEvent) -> Vec<EngineEvent> {
        let open_here = self
            .thought
            .as_ref()
            .is_some_and(|(open, _)| *open == place);
        if matches!(
            drawn,
            EngineEvent::ThinkingBlock { .. } | EngineEvent::ThinkingEnded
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
            if overtaken || (self.thought.is_some() && matches!(drawn, EngineEvent::ThinkingEnded))
            {
                return Vec::new();
            }
        }
        // Whatever else arrives overtakes the thought open on the surfaces, that thought's own
        // words and progress aside.
        let continues = open_here
            && matches!(
                drawn,
                EngineEvent::ThinkingDelta(_)
                    | EngineEvent::ThinkingProgress { .. }
                    | EngineEvent::RedactedThinking
            );
        let mut now = Vec::new();
        if !continues && let Some((open, words)) = self.thought.take() {
            now.push(thought_end(words));
            self.overtaken.insert(open);
        }
        match &drawn {
            EngineEvent::ThinkingDelta(text) => self
                .thought
                .get_or_insert_with(|| (place, String::new()))
                .1
                .push_str(text),
            EngineEvent::ThinkingProgress { .. } => {
                self.thought.get_or_insert_with(|| (place, String::new()));
            }
            // A withheld block is said by its end alone, so that end is drawn whether or not the
            // block was overtaken while it counted.
            EngineEvent::RedactedThinking => {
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
mod tests;
