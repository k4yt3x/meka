//! The `context_*` tools: the agent managing its own context window.
//!
//! A separate family from `conversation_*`, which reads the archive (the full on-disk log,
//! including turns compaction removed from the window entirely); these three act on the live
//! window. The two families sort adjacently (`cont` precedes `conv`), so the split costs nothing
//! in the catalog.
//!
//! `context_check` exists because the pushed `[Context budget]` block
//! ([`crate::prompt::ContextBudget`]) is rendered once per turn, into the user message at turn
//! start. The counter behind it moves on every provider response including mid-tool-loop, but the
//! rendered text does not, so the gauge is stalest exactly when a tool loop is ingesting large
//! results. Refreshing the block in place would rewrite a message the cached prefix already covers
//! and invalidate it on every iteration; a tool result appends at the tail and is cache-safe by
//! construction.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use async_trait::async_trait;
use meka_base::{error::Result, permission::Permission};
use meka_store::Store;

use super::{
    Tool, ToolOutput,
    util::{optional_str, resolve_session_id},
};
use crate::{
    provider::ToolDefinition,
    session::{
        CompactRequest, PendingCompaction, SUMMARY_SHAPE, compaction_retained_budget,
        compaction_verbatim_budget,
    },
};

/// The summary a checkpoint turn submitted, and what it decided about the tail.
pub(crate) struct Submission {
    pub(crate) summary: String,
    pub(crate) keep_recent: Option<bool>,
}

/// Where a checkpoint turn's `context_replace` lands. Armed by the turn for its duration and idle
/// otherwise, which is what lets the tool sit in every request's catalog: the catalog stays the
/// turn's, so a checkpoint reads the prompt cache rather than rewriting it, and a call made outside
/// a checkpoint is refused rather than acted on. One per registry, so a sub-agent's checkpoint
/// cannot submit into its parent's.
#[derive(Clone, Default)]
pub(crate) struct CheckpointSlot(Arc<std::sync::Mutex<CheckpointState>>);

#[derive(Default)]
enum CheckpointState {
    #[default]
    Idle,
    Armed(Option<Submission>),
}

impl CheckpointSlot {
    /// Arm for one checkpoint turn. The guard disarms when dropped, so an early return leaves the
    /// slot idle, and hands back what the turn submitted.
    pub(crate) fn arm(&self) -> ArmedCheckpoint {
        *meka_base::sync::lock(&self.0) = CheckpointState::Armed(None);
        ArmedCheckpoint(self.clone())
    }

    fn is_armed(&self) -> bool {
        matches!(&*meka_base::sync::lock(&self.0), CheckpointState::Armed(_))
    }

    /// Record a submission; `false` when no checkpoint is armed.
    fn submit(&self, submission: Submission) -> bool {
        match &mut *meka_base::sync::lock(&self.0) {
            CheckpointState::Idle => false,
            CheckpointState::Armed(slot) => {
                *slot = Some(submission);
                true
            }
        }
    }
}

/// A checkpoint turn's hold on its slot.
pub(crate) struct ArmedCheckpoint(CheckpointSlot);

impl ArmedCheckpoint {
    /// Whether `context_replace` has been called, which ends the turn.
    pub(crate) fn is_submitted(&self) -> bool {
        matches!(
            &*meka_base::sync::lock(&self.0.0),
            CheckpointState::Armed(Some(_))
        )
    }

    /// Disarm and take what the turn submitted.
    pub(crate) fn finish(self) -> Option<Submission> {
        match std::mem::replace(
            &mut *meka_base::sync::lock(&self.0.0),
            CheckpointState::Idle,
        ) {
            CheckpointState::Armed(submission) => submission,
            CheckpointState::Idle => None,
        }
    }
}

impl Drop for ArmedCheckpoint {
    fn drop(&mut self) {
        *meka_base::sync::lock(&self.0.0) = CheckpointState::Idle;
    }
}

/// Live numbers `context_check` reports, kept current by the agent.
#[derive(Clone)]
pub(crate) struct ContextGauge {
    /// Total tokens behind the most recent provider round: the same handle
    /// `Agent::record_context_tokens` writes after every response, so this moves within a turn
    /// rather than only between turns.
    pub(crate) used: Arc<AtomicU64>,
    /// Estimated system prompt + tool schemas, re-stamped by the agent each turn. Separate from
    /// `used` because it is the part compaction *cannot* reclaim, which is what makes it worth
    /// reporting.
    pub(crate) overhead: Arc<AtomicU64>,
    /// The model's window, or zero when Meka has no metadata for it.
    ///
    /// A handle rather than a value because a session can move onto another profile mid-run, and a
    /// window frozen when the tools were registered would report the previous profile's size to
    /// the model for the rest of the session. Written by `Agent::set_provider` through
    /// [`crate::provider::PublishedProfile`].
    pub(crate) window: Arc<AtomicU64>,
    /// Tokens whole reads have charged for what they returned since `used` was measured; the same
    /// cell as `SessionCells::context_reserved`, cleared with every measurement.
    pub(crate) reserved: Arc<AtomicU64>,
    /// The share of the window the conversation may fill on its own
    /// (`[session].context_ceiling_percent`): where a whole read stops, and where auto-compaction
    /// fires when it is on.
    pub(crate) ceiling_percent: u64,
    /// Whether auto-compaction fires past the ceiling. Reported, never consulted for the line
    /// itself: the switch decides what reclaims the space, not how far a read may go.
    pub(crate) auto_compact: bool,
}

impl ContextGauge {
    /// The gauge over a session's own cells, so every reader of it and the agent agree.
    pub(crate) fn new(
        cells: &crate::session::SessionCells,
        ceiling_percent: u64,
        auto_compact: bool,
    ) -> Self {
        Self {
            used: Arc::clone(&cells.context_tokens),
            overhead: Arc::clone(&cells.context_overhead),
            window: cells.profile.window(),
            reserved: Arc::clone(&cells.context_reserved),
            ceiling_percent,
            auto_compact,
        }
    }

    /// The occupancy a read must stay under, in tokens.
    fn ceiling(&self, window: u64) -> u64 {
        crate::session::context_ceiling(window, self.ceiling_percent)
    }

    /// Tokens left under the ceiling now: what was measured plus what has been reserved since.
    /// `None` when the window is unknown, which is not a small window but no window at all.
    pub(crate) fn headroom(&self) -> Option<u64> {
        (self.window.load(Ordering::Relaxed) > 0)
            .then(|| self.headroom_with(self.reserved.load(Ordering::Relaxed)))
    }

    /// Reserve room for `text` and return how many of its bytes may go into context: all of it
    /// where its token bound fits under the ceiling, the longest prefix that does where it does
    /// not, and at least the inline bound, granted and charged like the rest so a read is never a
    /// worse tool than any other; the clamp governs only the excess. `None` when the window is
    /// unknown: nothing can be sized against it, so the caller leaves the result for the spill to
    /// bound as it bounds every other tool's.
    ///
    /// Sized by `tokens::bound_text` rather than by bytes, because this is the one place an
    /// estimate is acted on before a measurement can correct it, and a byte count under-reads
    /// digits, symbols and non-ASCII text by two to three times. The grant is charged to the
    /// reservation before it is returned, so two reads in one round share the headroom rather
    /// than each taking all of it.
    pub(crate) fn reserve(&self, text: &str) -> Option<usize> {
        if self.window.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let floor = text
            .floor_char_boundary(meka_base::conversation::MAX_INLINE_RESULT_BYTES.min(text.len()));
        let mut reserved = self.reserved.load(Ordering::Relaxed);
        loop {
            let headroom = self.headroom_with(reserved);
            let granted = meka_base::tokens::prefix_within(text, headroom).max(floor);
            let charged = reserved.saturating_add(meka_base::tokens::bound_text(&text[..granted]));
            match self.reserved.compare_exchange(
                reserved,
                charged,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(granted),
                Err(current) => reserved = current,
            }
        }
    }

    /// [`Self::headroom`] against a reservation the caller read, which is what the compare-and-swap
    /// in [`Self::reserve`] needs; a zero window reads as no room, and only callers that checked
    /// the window take that as a number.
    fn headroom_with(&self, reserved: u64) -> u64 {
        let window = self.window.load(Ordering::Relaxed);
        self.ceiling(window)
            .saturating_sub(self.used.load(Ordering::Relaxed).saturating_add(reserved))
    }

    /// A gauge over nothing: no window, so nothing is sized, nothing is reserved, and a read's
    /// reply is left for the spill.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            used: Arc::new(AtomicU64::new(0)),
            overhead: Arc::new(AtomicU64::new(0)),
            window: Arc::new(AtomicU64::new(0)),
            reserved: Arc::new(AtomicU64::new(0)),
            ceiling_percent: meka_base::config::DEFAULT_CONTEXT_CEILING_PERCENT,
            auto_compact: false,
        }
    }
}

pub(super) struct ContextCheckTool {
    pub(crate) gauge: ContextGauge,
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
}

#[async_trait]
impl Tool for ContextCheckTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "context_check".to_string(),
            description: "Measure your context window now. Unlike the `[Context budget]` line, \
                          which is fixed at the start of the turn, this is live. Call it before \
                          reading a large file, starting a long stretch of tool calls, or \
                          deciding whether a task fits."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {},
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        let used = self.gauge.used.load(Ordering::Relaxed);
        let overhead = self.gauge.overhead.load(Ordering::Relaxed);
        let window = self.gauge.window.load(Ordering::Relaxed);

        let mut report = String::new();

        // `checked_div` is the zero-window test: without a denominator there is no occupancy to
        // report, and a percentage of an unknown total is worse than silence. Same call
        // `ContextBudget::render` makes.
        match used.saturating_mul(100).checked_div(window) {
            None => report.push_str(
                "Context window: unknown for this model, so occupancy cannot be reported.\n",
            ),
            Some(percent) => {
                report.push_str(&format!("Using {used} of {window} tokens ({percent}%)"));
                // Named beside the measurement, or the headroom below would not add up to it.
                let reserved = self.gauge.reserved.load(Ordering::Relaxed);
                if reserved > 0 {
                    report.push_str(&format!(", plus {reserved} reserved by this round's reads"));
                }
                report.push_str(".\n");
                // The same figure a whole `scratchpad_read` is sized against, so what this
                // reports as room is what a read may take.
                let headroom = self.gauge.headroom().unwrap_or(0);
                report.push_str(&format!(
                    "Headroom: {headroom} tokens before the context ceiling at {}%. ",
                    self.gauge.ceiling_percent
                ));
                report.push_str(if self.gauge.auto_compact {
                    "Auto-compaction fires there, between turns or between two of your tool \
                     rounds.\n"
                } else {
                    "Auto-compaction is off, so nothing reclaims the space past it and a request \
                     past the window fails the turn.\n"
                });
                report.push_str(&format!(
                    "Compaction may keep about {} tokens verbatim: recent rounds, with up to {} \
                     of that spent on the messages received as they were written; the rest \
                     becomes a summary.\n",
                    compaction_verbatim_budget(window),
                    compaction_retained_budget(window)
                ));
            }
        }

        if overhead > 0 {
            report.push_str(&format!(
                "Fixed overhead: about {overhead} tokens of system prompt and tool schemas (estimated). \
                 Compaction does not reclaim this.\n"
            ));
            if used > overhead {
                report.push_str(&format!(
                    "Conversation: about {} tokens, which is the part compaction acts on.\n",
                    used.saturating_sub(overhead)
                ));
            }
        }

        // Best-effort: a session that has not been created yet, or a read that fails, should not
        // fail the whole call over a line that is context rather than the answer.
        if let Ok(session_id) = resolve_session_id(&self.site.session_id, "context_check")
            && let Ok(generation) = self.store.count_compactions(session_id).await
        {
            report.push_str(&match generation {
                0 => "Compactions so far: none, so nothing has been summarized away yet.\n".into(),
                1 => "Compactions so far: 1. Detail from before it survives only as a summary; \
                      the original turns remain stored.\n"
                    .to_string(),
                count => format!(
                    "Compactions so far: {count}. Each one summarizes the previous summary, so \
                     earlier answers and tool output are now several removes from the original; \
                     save essential state with the available tools before another pass.\n"
                ),
            });
        }

        Ok(ToolOutput::text(report, false))
    }
}

pub(super) struct ContextCompactTool {
    pub(crate) pending: PendingCompaction,
    /// Whether a checkpoint turn will actually run (`[session].compact_checkpoint`).
    ///
    /// Carried so this tool can tell the truth about what happens next. The difference is not
    /// cosmetic: with a checkpoint the agent gets a chance to save durable notes *after* asking to
    /// compact, so it can reasonably defer that work; without one the summary is written by a
    /// separate call with no tools, and anything not already saved is simply gone. An agent told
    /// it would get a checkpoint that never comes would skip the one action that mattered.
    pub(crate) checkpoint_enabled: bool,
}

#[async_trait]
impl Tool for ContextCompactTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "context_compact".to_string(),
            description: if self.checkpoint_enabled {
                "Summarize earlier context after this tool batch, then continue the turn. A checkpoint \
                 first lets you save state with the tools available there. Recent rounds may be kept \
                 when `keep_recent` is true. Full history and scratchpad entries remain stored."
            } else {
                "Summarize earlier context after this tool batch, then continue the turn. There is \
                 no checkpoint; save essential state with available tools before this batch ends. \
                 Recent rounds may be kept when `keep_recent` is true. Full history and scratchpad \
                 entries remain stored."
            }.to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "instructions": {
                        "type": "string",
                        "description": "What to emphasize or omit. Active restrictions, authorizations, and commitments must be preserved."
                    },
                    "keep_recent": {
                        "type": "boolean",
                        "default": true,
                        "description": "Allow recent rounds to be kept verbatim. Set false only when the summary and saved state cover everything still needed."
                    }
                },
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        let request = CompactRequest {
            trigger: meka_base::conversation::CompactionTrigger::Requested,
            instructions: optional_str(&input, "instructions", "context_compact")?
                .map(|instructions| instructions.trim().to_string()),
            keep_recent: super::util::optional_bool(&input, "keep_recent", "context_compact")?,
            request_in_flight: None,
        };
        let mut pending = meka_base::sync::lock(&self.pending);
        // Last call wins rather than first, within the batch the loop drains as a unit: a model
        // that asks twice before the drain most likely refined what it wanted, and keeping the
        // first would silently apply the stale instructions. Across batches the decision is not
        // here but at the drain, which acts on one request per turn and drops the rest.
        *pending = Some(request);
        drop(pending);
        Ok(ToolOutput::text(
            if self.checkpoint_enabled {
                "Compaction runs once this batch of tool calls finishes, and then this turn \
                 continues against the summary. You will get a checkpoint first, to save anything \
                 durable. One compaction per turn; to compact again, ask on a later turn."
                    .to_string()
            } else {
                "Compaction runs once this batch of tool calls finishes, and then this turn \
                 continues against the summary. There is no checkpoint on this installation, so \
                 the summary is written without you. Omitted details remain in the stored history; scratchpad entries survive. One compaction per turn; to compact again, ask on a \
                 later turn."
                    .to_string()
            },
            false,
        ))
    }
}

/// The checkpoint turn's terminal call. In every catalog, so the checkpoint's request carries the
/// turn's own tool list and shares its cached prefix; the slot refuses a call made outside a
/// checkpoint. Deliberately absent from `BUILTIN_TOOL_NAMES` and registered past the `[tools]`
/// filter: it is compaction's plumbing rather than a capability, and a `disabled_tools` entry would
/// silently downgrade every compaction to the fallback summarizer.
pub(super) struct ContextReplaceTool {
    pub(crate) slot: CheckpointSlot,
}

#[async_trait]
impl Tool for ContextReplaceTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "context_replace".to_string(),
            description: "Replace your context with the summary you have written. Call this once, \
                          last, to end the checkpoint. Everything before the kept tail is \
                          discarded from your window, so the summary has to carry whatever the \
                          work still depends on. Refused outside a checkpoint."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": format!("The text that will replace the earlier turns, the record you will pick the work back up from. {SUMMARY_SHAPE}")
                    },
                    "keep_recent": {
                        "type": "boolean",
                        "default": true,
                        "description": "Allow recent rounds to be kept verbatim after the summary. Default: true. Set false only when your summary and what you have saved fully cover them."
                    }
                },
                "required": ["summary"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    fn keeps_result_inline(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::tools::ToolContext,
    ) -> Result<ToolOutput> {
        // Ahead of reading the arguments: outside a checkpoint the call is refused whatever it
        // carries, and the remedy is the request that brings one.
        if !self.slot.is_armed() {
            return Ok(ToolOutput::text(
                "No checkpoint is running, so there is nothing to replace. `context_compact` asks \
                 for one."
                    .to_string(),
                true,
            ));
        }
        // As the model submitted it: `optional_str` reads a blank one as not given.
        let summary = match optional_str(&input, "summary", "context_replace") {
            Ok(Some(summary)) => summary,
            // Not given, or not a string: a tool error rather than a hard failure either way, so
            // the loop gets another iteration to try again; if it never does, the fallback ladder
            // catches it.
            Ok(None) | Err(_) => "",
        };
        if summary.is_empty() {
            return Ok(ToolOutput::text(
                "The 'summary' parameter is required and cannot be empty. It becomes your entire \
                 context, so an empty one would erase the conversation."
                    .to_string(),
                true,
            ));
        }
        let recorded = self.slot.submit(Submission {
            summary: summary.to_string(),
            keep_recent: super::util::optional_bool(&input, "keep_recent", "context_replace")?,
        });
        // Disarmed between the check above and here: the checkpoint ended, and a summary it will
        // never read is refused rather than reported accepted.
        if !recorded {
            return Ok(ToolOutput::text(
                "The checkpoint has ended; this summary was not recorded.".to_string(),
                true,
            ));
        }
        Ok(ToolOutput::text("Checkpoint accepted.".to_string(), false))
    }
}

#[cfg(test)]
mod tests;
