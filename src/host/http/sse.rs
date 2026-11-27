//! SSE event serialization and the live broadcast channel that streaming turn responses read
//! from.
//!
//! Flat event taxonomy: each `FrontendEvent` variant maps to one named SSE event
//! (`turn.started`, `assistant_text.delta`, `tool_call.executing`, etc.).

use std::sync::atomic::{AtomicU64, Ordering};

use axum::response::sse::Event;
use meka_base::frontend::{FrontendEvent, NoticeView, ProgressUpdate};
use serde::Serialize;

use crate::host::http::http_frontend::SessionCapabilities;

/// One SSE event emitted on the wire. Monotonic `id` per session, which is what makes
/// `Last-Event-ID` resumption work: a re-attaching client names the last id it saw and the replay
/// ring hands back everything after it. See [`crate::host::http::feed::SessionFeed`].
#[derive(Debug, Clone)]
pub(crate) struct SseEvent {
    /// `None` on a transient event ([`SseEventType::is_transient`]), which is progress rather
    /// than history: never recorded, so never resumable, and a client's `Last-Event-ID` never
    /// names one.
    pub(crate) id: Option<u64>,
    pub(crate) event_type: SseEventType,
    pub(crate) data: serde_json::Value,
}

/// The `context.compacted` payload: the compaction's view under the id it began with.
#[derive(serde::Serialize)]
pub(crate) struct ContextCompacted {
    pub(crate) compaction_id: String,
    #[serde(flatten)]
    pub(crate) compaction: crate::view::CompactionView,
}

/// Stable event-name strings shipped on the wire. Keep these in lockstep with the HTTP API docs.
///
/// Lifecycle events (`turn.started`, `turn.finished`, `turn.failed`, `turn.canceled`) do not pass
/// through [`translate`]: they carry one-off envelopes the turn handler assembles rather than
/// anything a `FrontendEvent` describes. They are named here, and ride on [`SseEvent`], because a
/// re-attaching client has to be able to receive a *terminal* event, and that means the terminal
/// has to be storable in the replay ring like everything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SseEventType {
    AssistantTextDelta,
    ThinkingDelta,
    ThinkingRedacted,
    ToolCallComposing,
    ToolCallExecuting,
    ToolCallCompleted,
    ToolCallOutputDelta,
    ToolCallProgress,
    Notice,
    FeedGap,
    ApprovalRequested,
    ElicitationRequested,
    ContextCompacting,
    ContextCompacted,
    ContextCompactionFailed,
    ContextMeasured,
    TurnStarted,
    TurnFinished,
    TurnFailed,
    TurnCanceled,
    Nudged,
    BackgroundReported,
    MessageAppended,
    InboxDelivered,
    InboxDeferred,
    InboxFailed,
    InboxWithdrawn,
    ScheduleFired,
    ConversationRewound,
    ChecklistUpdated,
    ApprovalResolved,
    ElicitationResolved,
    SessionCreated,
    SessionUpdated,
    SessionDeleted,
}

impl SseEventType {
    /// Whether this event ends the stream. A client receiving one should expect the connection to
    /// close and must not wait for more.
    pub(crate) const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::TurnFinished | Self::TurnFailed | Self::TurnCanceled
        )
    }

    /// Whether this event is progress rather than history: broadcast to whoever is reading now,
    /// given no id and kept out of the replay ring. A reconnecting client is then handed neither
    /// the deltas of a command that has since completed nor a hole where a chatty one pushed the
    /// events it needs out of the ring. `feed.gap` is one reader's and never the session's, so it
    /// is never numbered or kept either.
    pub(crate) const fn is_transient(self) -> bool {
        matches!(self, Self::ToolCallOutputDelta | Self::FeedGap)
    }
}

impl SseEventType {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::AssistantTextDelta => "assistant_text.delta",
            Self::ThinkingDelta => "thinking.delta",
            Self::ThinkingRedacted => "thinking.redacted",
            Self::ToolCallComposing => "tool_call.composing",
            Self::ToolCallExecuting => "tool_call.executing",
            Self::ToolCallCompleted => "tool_call.completed",
            Self::ToolCallOutputDelta => "tool_call.output_delta",
            Self::ToolCallProgress => "tool_call.progress",
            Self::Notice => "notice",
            Self::FeedGap => "feed.gap",
            Self::ApprovalRequested => "approval.requested",
            Self::ElicitationRequested => "elicitation.requested",
            Self::ContextCompacting => "context.compacting",
            Self::ContextCompacted => "context.compacted",
            Self::ContextCompactionFailed => "context.compaction_failed",
            Self::ContextMeasured => "context.measured",
            Self::TurnStarted => "turn.started",
            Self::TurnFinished => "turn.finished",
            Self::TurnFailed => "turn.failed",
            Self::TurnCanceled => "turn.canceled",
            Self::Nudged => "turn.nudged",
            Self::BackgroundReported => "task.reported",
            Self::MessageAppended => "message.appended",
            Self::InboxDelivered => "inbox.delivered",
            Self::InboxDeferred => "inbox.deferred",
            Self::InboxFailed => "inbox.failed",
            Self::InboxWithdrawn => "inbox.withdrawn",
            Self::ScheduleFired => "schedule.fired",
            Self::ConversationRewound => "conversation.rewound",
            Self::ChecklistUpdated => "checklist.updated",
            Self::ApprovalResolved => "approval.resolved",
            Self::ElicitationResolved => "elicitation.resolved",
            Self::SessionCreated => "session.created",
            Self::SessionUpdated => "session.updated",
            Self::SessionDeleted => "session.deleted",
        }
    }
}

impl SseEvent {
    /// Convert to an `axum::response::sse::Event` ready for the SSE response stream.
    pub(crate) fn into_axum(self) -> Event {
        // Fields are written in call order, and clients read `event:` then `data:` as a pair, so
        // the id goes first, where it always was; a transient event simply has none.
        let mut event = Event::default();
        if let Some(id) = self.id {
            event = event.id(id.to_string());
        }
        event
            .event(self.event_type.as_str())
            .json_data(self.data)
            .unwrap_or_else(|error| {
                // `json_data` only fails on serializer errors, which the variants below
                // never produce (all `Serialize` impls are for owned-data structs). Fall back
                // to a comment-line event so the stream stays alive if the impossible
                // happens.
                tracing::warn!("failed to serialize an SSE event: {error}");
                Event::default().comment("serialize-failed")
            })
    }
}

/// Per-*session* event ID counter, owned by [`crate::host::http::http_frontend::HttpFrontend`].
///
/// Session-scoped rather than per-turn precisely so `Last-Event-ID` works: an id from a finished
/// turn sorts strictly below everything the current one emits, which is what makes the plain
/// `event.id > last` replay filter correct without knowing which turn an id belongs to.
///
/// And above every id an earlier incarnation of the feed issued, a session evicted and loaded
/// again or a server restarted: the sequence starts at the microseconds since the epoch, or past
/// the highest id this process has issued when that is later. Started at zero, a client resuming
/// from an id of the last incarnation would be handed only what the new one issued after it, with
/// nothing to say it missed the rest. The microseconds stay inside a JSON number's exact range.
#[derive(Debug)]
pub(crate) struct EventIdGenerator {
    origin: u64,
    next: AtomicU64,
}

/// The highest event id this process has issued, on any feed, so a feed started within the same
/// microsecond as another's last event still starts above it.
static HIGHEST_ISSUED: AtomicU64 = AtomicU64::new(0);

impl Default for EventIdGenerator {
    fn default() -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
            });
        let origin = now.max(HIGHEST_ISSUED.load(Ordering::Relaxed).saturating_add(1));
        Self {
            origin,
            next: AtomicU64::new(origin),
        }
    }
}

impl EventIdGenerator {
    /// Returns the next id of the sequence, which continues across turns rather than restarting.
    pub(crate) fn next(&self) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        HIGHEST_ISSUED.fetch_max(id, Ordering::Relaxed);
        id
    }

    /// The first id this feed issues. A `Last-Event-ID` below it is a position in an earlier
    /// incarnation of the feed, which no replay here can continue.
    pub(crate) fn origin(&self) -> u64 {
        self.origin
    }

    /// The last id issued, or `None` before the first.
    pub(crate) fn last_issued(&self) -> Option<u64> {
        let next = self.peek();
        (next > self.origin).then(|| next - 1)
    }

    /// The id the next event would get, i.e. one past the highest issued.
    ///
    /// A `Last-Event-ID` at or above this was never issued by this session at all: a fabricated
    /// value, or one carried over from a different session. Resumption discards it rather than
    /// filtering against it, which would hand back nothing.
    pub(crate) fn peek(&self) -> u64 {
        self.next.load(Ordering::Relaxed)
    }
}

/// Translate a `FrontendEvent` into the SSE wire shape. Unsupported variants return `None`.
/// `capabilities` is a defense-in-depth gate: even if a `ThinkingBlock` bypasses the
/// upstream filter, it won't leak onto the wire.
///
/// Returns the pair without an id so callers can defer `ids.next()` until after the filter
/// resolves, keeping the on-wire id sequence dense.
pub(crate) fn translate(
    event: FrontendEvent,
    capabilities: SessionCapabilities,
) -> Option<(SseEventType, serde_json::Value)> {
    let pair = match event {
        FrontendEvent::TurnStarted { .. } => {
            // The streaming handler emits a richer `turn.started` with extra fields;
            // suppress this bare form to avoid duplicate events.
            return None;
        }
        // The level is a fact of the turn, which its record carries.
        FrontendEvent::TurnOpened { .. } => return None,
        // A client mirrors the conversation, where an empty reply holds nothing to send; the
        // turn's terminal carries its stop, and the history every reply's record.
        FrontendEvent::NoAnswer | FrontendEvent::ReplyStopped { .. } => return None,
        // A dropped call is settled by the turn's terminal, as one the turn's last round left is,
        // and a compaction's checkpoint is the record `GET /history` carries.
        FrontendEvent::ToolCallDropped { .. } | FrontendEvent::CheckpointCallCompleted { .. } => {
            return None;
        }
        // The HTTP host writes its own terminal from the turn's result; a sub-agent's feed is the
        // one reader of this, and it is not built from `translate`.
        FrontendEvent::TurnEnded { .. } => return None,
        FrontendEvent::TurnFinished => {
            // stop_reason is unknown here; the turn handler emits the real `turn.finished`
            // after run_turn returns. This event is used as an internal end-of-stream marker.
            return None;
        }
        FrontendEvent::PromptWithdrawn => {
            // Rides the terminal event as `message_withdrawn` rather than being an event of its
            // own: it is a fact about how the turn ended, and the terminal is where a
            // client reads those.
            return None;
        }
        // A client learns of an item that reached the conversation by `inbox.delivered`, and
        // reads its words with the messages.
        FrontendEvent::InboxAppended { .. } => return None,
        FrontendEvent::InboxDelivered { item_ids } => (
            SseEventType::InboxDelivered,
            serde_json::json!({ "item_ids": item_ids }),
        ),
        FrontendEvent::InboxWithdrawn { item_id } => (
            SseEventType::InboxWithdrawn,
            serde_json::json!({ "item_id": item_id }),
        ),
        FrontendEvent::Nudged { kind, text } => (
            SseEventType::Nudged,
            serde_json::json!({ "kind": kind.name(), "text": text }),
        ),
        FrontendEvent::BackgroundReported { tasks, text } => (
            SseEventType::BackgroundReported,
            serde_json::json!({
                "task_ids": tasks.iter().map(|task| task.id.as_str()).collect::<Vec<_>>(),
                "text": text,
            }),
        ),
        // The one shape a message has on this API: what `GET /history` reads back, so a client
        // renders a message it watched arrive and one it read later the same way.
        FrontendEvent::MessageAppended { message, .. } => (
            SseEventType::MessageAppended,
            serde_json::json!(crate::host::http::handlers::messages::message_body(
                &message
            )),
        ),
        FrontendEvent::AssistantTextDelta(text) => (
            SseEventType::AssistantTextDelta,
            serde_json::json!({ "text": text }),
        ),
        FrontendEvent::ThinkingProgress { .. } => {
            // Not forwarded. Every event on this stream is content a client appends and keeps,
            // whereas this one is meant to be drawn over and erased; delivering it as a
            // `thinking.delta` would leave a trail of stale counters in the transcript. Giving
            // remote clients a live indicator means a distinct event type they can treat as
            // transient, which is an addition to the HTTP contract rather than a rendering change.
            return None;
        }
        FrontendEvent::ThinkingEnded => {
            // Closes a transient indicator this stream never carried; see `ThinkingProgress`.
            return None;
        }
        FrontendEvent::ThinkingDelta(text) => {
            if !capabilities.supports_reasoning_stream {
                return None;
            }
            (
                SseEventType::ThinkingDelta,
                serde_json::json!({ "text": text }),
            )
        }
        // Typed as the history types the block, so a client tells it from reasoning it can read.
        FrontendEvent::RedactedThinking => {
            if !capabilities.supports_reasoning_stream {
                return None;
            }
            (SseEventType::ThinkingRedacted, serde_json::json!({}))
        }
        FrontendEvent::ThinkingBlock { .. } => {
            // Not forwarded. The deltas above already carried this text, and the agent emits them
            // for every block that has any -- including the ones a non-streaming provider hands
            // back whole -- so forwarding the block as well would deliver the reasoning twice.
            return None;
        }
        // The only event that separates "the model is writing a message" from any other work in a
        // turn: assistant text is usually narration around a call, and `tool_call.executing`
        // arrives once the arguments are already written. A client rendering a typing indicator
        // holds it between this and the matching `tool_call.executing`.
        FrontendEvent::ToolCallComposing { id, name } => (
            SseEventType::ToolCallComposing,
            serde_json::json!({ "id": id, "name": name }),
        ),
        FrontendEvent::ToolCallStarted {
            id,
            name,
            input,
            display_summary,
            unparsed,
        } => {
            let mut data = serde_json::Map::from_iter([
                ("id".into(), serde_json::json!(id)),
                ("name".into(), serde_json::json!(name)),
                ("input".into(), serde_json::json!(input)),
            ]);
            if let Some(unparsed) = unparsed {
                data.insert("unparsed".into(), serde_json::json!(unparsed));
            }
            // Omitted, not `null`, when the tool has no label: the rule every optional field on
            // this API follows, and `json!` would write the `None` out.
            if let Some(display_summary) = display_summary {
                data.insert(
                    "display_summary".into(),
                    serde_json::Value::String(display_summary),
                );
            }
            (
                SseEventType::ToolCallExecuting,
                serde_json::Value::Object(data),
            )
        }
        FrontendEvent::ToolCallCompleted {
            id,
            is_error,
            content,
            metadata,
            ..
        } => {
            let mut data = serde_json::Map::from_iter([
                ("id".into(), serde_json::json!(id)),
                ("is_error".into(), serde_json::json!(is_error)),
                (
                    "content".into(),
                    serde_json::json!(super::handlers::messages::tool_result_views(&content)),
                ),
            ]);
            // Omitted, not `null`, for a call that changed nothing, like every optional field.
            if let Some(meka_base::frontend::ToolOutputMetadata::Diff {
                path,
                old_text,
                new_text,
            }) = metadata
            {
                data.insert(
                    "change".into(),
                    serde_json::json!(ChangeView {
                        path: path.map(|path| path.display().to_string()),
                        old: old_text,
                        new: new_text,
                    }),
                );
            }
            (
                SseEventType::ToolCallCompleted,
                serde_json::Value::Object(data),
            )
        }
        // The whole open list, as the session record carries it, so a client that shows the
        // list replaces rather than patches; empty once everything is disposed of.
        FrontendEvent::ChecklistUpdated { items } => (
            SseEventType::ChecklistUpdated,
            serde_json::json!({ "items": items }),
        ),
        // Metadata-only: the turn's facts keep the last one for the terminal's `usage`, but it
        // gets no wire event of its own.
        FrontendEvent::TokenUsage(_) => return None,
        // The occupancy `GET /context` answers with, pushed as it is measured: `used` after every
        // provider round and every rewrite, `window` beside it once known.
        FrontendEvent::ContextMeasured { used, window } => {
            let mut data = serde_json::Map::new();
            data.insert("used".into(), serde_json::json!(used));
            if window > 0 {
                data.insert("window".into(), serde_json::json!(window));
            }
            (
                SseEventType::ContextMeasured,
                serde_json::Value::Object(data),
            )
        }
        // Progress on one tool call, transient on the wire (`SseEventType::is_transient`): a
        // client appends the chunk to what it shows for the call, and the whole output still
        // arrives with `tool_call.completed`. Coalesced per call before it gets here, by
        // `HttpFrontend::wire_events`.
        FrontendEvent::ToolCallOutputDelta { id, chunk } => (
            SseEventType::ToolCallOutputDelta,
            serde_json::json!({ "id": id, "chunk": chunk }),
        ),
        // A sub-agent's own feed carries its calls as they happen; the rolled-up block is the
        // ACP host's, whose protocol replaces a call's content rather than streaming events.
        FrontendEvent::SubAgentActivity { .. } => return None,
        // Not a rewrite of anything: each update is a fact about the call's progress the client
        // did not have, and an MCP call can be minutes long with `tool_call.completed` the only
        // other sign of life. A blocking turn keeps nothing of it, having no live reader.
        FrontendEvent::McpProgress(update) => (
            SseEventType::ToolCallProgress,
            serde_json::json!(ProgressView::from(update)),
        ),
        FrontendEvent::Notice(notice) => (
            SseEventType::Notice,
            serde_json::json!(NoticeView::from(notice)),
        ),
        FrontendEvent::CompactionStarted { id, trigger } => (
            SseEventType::ContextCompacting,
            serde_json::json!({
                "compaction_id": id,
                "trigger": trigger.name(),
            }),
        ),
        // The one event that rewrites the context rather than adding to it, said so a client
        // showing what the model sees knows to read it again.
        FrontendEvent::Compacted {
            id,
            record,
            generation,
        } => (
            SseEventType::ContextCompacted,
            serde_json::json!(ContextCompacted {
                compaction_id: id,
                compaction: crate::view::CompactionView::new(&record, generation),
            }),
        ),
        FrontendEvent::CompactionFailed {
            id,
            trigger,
            error,
            interrupted,
        } => (
            SseEventType::ContextCompactionFailed,
            serde_json::json!({
                "compaction_id": id,
                "trigger": trigger.name(),
                "error": error.sentence(crate::host::http::errors::api_wording),
                "interrupted": interrupted,
            }),
        ),
        FrontendEvent::SessionStarted { .. } => return None,
    };
    Some(pair)
}

/// The `tool_call.progress` event's payload. The two optional fields are omitted rather than
/// `null`, like every optional field on this API.
#[derive(Debug, Serialize)]
pub(crate) struct ProgressView {
    /// The call this belongs to, as its `tool_call.executing` named it.
    pub(crate) id: String,
    pub(crate) progress: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) total: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) message: Option<String>,
}

impl From<ProgressUpdate> for ProgressView {
    fn from(update: ProgressUpdate) -> Self {
        Self {
            id: update.tool_use_id,
            progress: update.progress,
            total: update.total,
            message: update.message,
        }
    }
}

/// A call's change on `tool_call.completed`: the whole text before and after. `path` is absent
/// for a memory, which has no file; `old` for an entry the call created; `new` for one it deleted;
/// each omitted rather than `null`.
#[derive(Debug, Serialize)]
pub(crate) struct ChangeView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) old: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) new: Option<String>,
}

#[cfg(test)]
mod tests;
