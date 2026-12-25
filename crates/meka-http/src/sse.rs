//! The SSE frame `meka serve` sends: its named event types (`turn.started`,
//! `assistant_text.delta`, `tool_call.executing`, etc.), the payload shapes several share, and its
//! serialization.

use axum::response::sse::Event;
use meka_base::ports::ProgressUpdate;
use serde::Serialize;

/// One SSE event emitted on the wire. Its `id` rises per session, which is what makes
/// `Last-Event-ID` resumption work: a re-attaching client names the last id it saw and is handed
/// what the session's ring holds after it.
#[derive(Debug, Clone)]
pub(crate) struct SseEvent {
    /// `None` on a frame nothing resumes from: a command's output, which is progress rather than
    /// history, and each frame but the last of an event that makes several. A client's
    /// `Last-Event-ID` never names one.
    pub(crate) id: Option<u64>,
    pub(crate) event_type: SseEventType,
    pub(crate) data: serde_json::Value,
}

/// The `context.compacted` payload: the compaction's view under the id it began with.
#[derive(serde::Serialize)]
pub(crate) struct ContextCompacted {
    pub(crate) compaction_id: String,
    #[serde(flatten)]
    pub(crate) compaction: meka_runtime::view::CompactionView,
}

/// Stable event-name strings shipped on the wire. Keep these in lockstep with the HTTP API docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SseEventType {
    AssistantTextDelta,
    ThinkingProgress,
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
}

impl SseEventType {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::AssistantTextDelta => "assistant_text.delta",
            Self::ThinkingProgress => "thinking.progress",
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
        // the id goes first; a transient event simply has none.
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
