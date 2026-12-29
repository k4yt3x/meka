//! A session's conversation, read from the catalog in the rows a live observer is
//! sent: `GET /v1/sessions/{id}/history`, `GET /v1/sessions/{id}/context/messages` and
//! `GET /v1/sessions/{id}/blobs/{hash}`.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine;
use meka_base::{
    conversation::{ContentBlock, Message, ToolResultContent},
    error::{ErrorKind, MekaError},
};
use meka_runtime::{event::RowPosition, history::HistoryEdge, view::CompactionView};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{errors::ProblemDetail, scope, state::ServeState};

#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/history",
    operation_id = "list_history",
    tag = "sessions",
    params(
        ("id" = Uuid, Path, description = "Session UUID"),
        HistoryQuery,
    ),
    responses(
        (status = 200, description = "A page of the session's history. The `ETag` header is the conversation's position, for `If-Match` on `POST /rewind` and `POST /fork`", body = HistoryResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 422, description = "Both `before` and `after` were given", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
pub(crate) async fn history(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Path(id): Path<Uuid>,
    Query(query): Query<HistoryQuery>,
) -> Result<Response, ProblemDetail> {
    let edge = match (query.before, query.after) {
        (Some(_), Some(_)) => return Err(both_edges()),
        (before, None) => HistoryEdge::Before(before.map(RowPosition)),
        (None, Some(after)) => HistoryEdge::After(RowPosition(after)),
    };
    let limit = query
        .limit
        .unwrap_or(HISTORY_PAGE_ENTRIES)
        .clamp(1, HISTORY_PAGE_MOST_ENTRIES);
    let page = state
        .runtime
        .catalog()
        .history(id, edge, limit)
        .await
        .map_err(|error| match error {
            MekaError::SessionNotFound(_) | MekaError::Leaving => {
                ProblemDetail::for_error(&error, false)
            }
            error => ProblemDetail::internal_sanitized("failed to read the history", error),
        })?;
    let first = page.entries.first().map(|entry| entry.position.0);
    let last = page.entries.last().map(|entry| entry.position.0);
    let (next_before, next_after) = match edge {
        HistoryEdge::Before(_) => (first.filter(|_| page.more), None),
        HistoryEdge::After(_) => (None, last.filter(|_| page.more)),
    };
    let position = page.position.0;
    Ok((
        [(header::ETAG, conversation_etag(position))],
        Json(HistoryResponse {
            session_id: id,
            position,
            items: page.entries.iter().map(recorded_history_item).collect(),
            next_before,
            next_after,
        }),
    )
        .into_response())
}

#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/context/messages",
    operation_id = "list_context_messages",
    tag = "sessions",
    params(("id" = Uuid, Path, description = "Session UUID")),
    responses(
        (status = 200, description = "Every message of the context. The `ETag` header is the conversation's position, for `If-Match` on `POST /rewind` and `POST /fork`", body = ContextMessagesResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
pub(crate) async fn context_messages(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Path(id): Path<Uuid>,
) -> Result<Response, ProblemDetail> {
    let view = state
        .runtime
        .catalog()
        .context(id)
        .await
        .map_err(|error| refusal("failed to read the context", error))?;
    let messages = view
        .messages
        .iter()
        .map(|entry| {
            context_message(
                entry.position.0,
                entry.at.to_rfc3339(),
                entry.turn_id,
                &entry.message,
                entry
                    .summary
                    .as_ref()
                    .map(|summary| CompactionView::new(&summary.record, summary.generation)),
            )
        })
        .collect();
    Ok((
        [(header::ETAG, conversation_etag(view.position.0))],
        Json(ContextMessagesResponse {
            session_id: id,
            position: view.position.0,
            messages,
        }),
    )
        .into_response())
}

/// `GET /v1/sessions/{id}/blobs/{hash}`: the bytes behind an image block, with their media type.
///
/// Scoped to the session: the blob has to be referenced by one of this session's messages, so a
/// token that may read one session cannot walk every image in the store by hash.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/blobs/{hash}",
    operation_id = "get_blob",
    tag = "sessions",
    params(
        ("id" = Uuid, Path, description = "Session UUID"),
        ("hash" = String, Path, description = "Content hash of an image block, as `GET /v1/sessions/{id}/history` reports it"),
    ),
    responses(
        (status = 200, description = "The image bytes, under their media type", content_type = "image/*"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No message of this session references such a blob", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
pub(crate) async fn blob(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Path((id, hash)): Path<(Uuid, String)>,
) -> Result<Response, ProblemDetail> {
    match state.runtime.catalog().blob(id, &hash).await {
        Ok(blob) => Ok(blob_response(blob.media_type, blob.bytes)),
        Err(error @ MekaError::BlobNotFound { .. }) => {
            tracing::debug!("answered 404 for image {hash} of session {id}: {error}");
            Err(blob_not_found(id, &hash))
        }
        Err(error) => Err(refusal("failed to load the image", error)),
    }
}

/// What a call on the catalog is answered when it fails with `error`: a refusal as every route
/// words it, and a fault as a 500 whose cause goes to the log, under `context`.
pub(crate) fn refusal(context: &str, error: MekaError) -> ProblemDetail {
    if error.kind() == ErrorKind::Internal {
        ProblemDetail::internal_sanitized(context, error)
    } else {
        ProblemDetail::for_error(&error, false)
    }
}

/// A message's role and its blocks as the API types them: a message on the history, the opening a
/// feed announces, a round of a compaction's checkpoint.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct MessageBody {
    pub(crate) role: String,
    pub(crate) content: Vec<ContentBlockView>,
    /// The fields a provider put on the message itself that nothing else holds, as it returned
    /// them (a Chat Completions message's `reasoning_details`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub(crate) provider_fields: Option<meka_base::conversation::ProviderFields>,
}

/// `message` as the API types it.
pub(crate) fn message_body(message: &Message) -> MessageBody {
    MessageBody {
        role: message.role.name().to_string(),
        content: message.content.iter().map(view_for_block).collect(),
        provider_fields: message.provider_fields.clone(),
    }
}

/// A message on the history, and for a reply what its provider said about it.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct MessageItem {
    #[serde(flatten)]
    pub(crate) message: MessageBody,
    /// On a reply, what its provider said about it beside its content; absent on any other
    /// message and on a reply whose row records none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reply: Option<Box<ReplyView>>,
}

/// One part of a thinking block.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ReasoningPartView {
    /// `reasoning`, the reasoning itself, or `summary`, a summary the provider wrote of reasoning
    /// it keeps.
    pub(crate) kind: String,
    pub(crate) text: String,
}

/// What a provider said about a reply beside its content.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ReplyView {
    /// How the reply ended, as its provider said; absent on one cut before it said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stop: Option<StopView>,
    /// What cut the reply short: `stopped`, `interrupted` or `failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cut: Option<String>,
    /// The model the response names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    /// The profile that sent the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) profile: Option<String>,
    /// What the response reported spending, as Meka counts it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) usage: Option<crate::turn::UsageView>,
    /// The response's fields nothing else holds, as its provider returned them: its id, the raw
    /// `usage` the counts are read from, and whatever else it said about the completion.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub(crate) provider_fields: Option<meka_base::conversation::ProviderFields>,
}

/// How a reply ended.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct StopView {
    /// Meka's class of the stop: `end_turn`, `tool_use`, `max_tokens`, `context_window`,
    /// `refusal`, `content_filter` or `unknown`.
    pub(crate) reason: String,
    /// The provider's own word for it, as sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) word: Option<String>,
    /// What the provider said about the stop for a person to read, in its own words: why its
    /// safeguards declined, or why its filter stopped the reply. Omitted when it said nothing of
    /// the kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) explanation: Option<String>,
    /// What the provider said about the stop beside its word, under its own names.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<Object>)]
    pub(crate) details: Option<serde_json::Map<String, serde_json::Value>>,
}

impl From<&meka_base::conversation::ReplyRecord> for ReplyView {
    fn from(record: &meka_base::conversation::ReplyRecord) -> Self {
        Self {
            stop: record.stop.as_ref().map(|stop| StopView {
                reason: stop.reason.name().to_string(),
                word: stop.word.clone(),
                explanation: stop.explanation.clone(),
                details: stop.details.clone(),
            }),
            cut: record.cut.map(|cut| cut.name().to_string()),
            model: record.model.clone(),
            profile: record.profile.clone(),
            usage: record.usage.as_ref().map(|usage| crate::turn::UsageView {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_creation_input_tokens: usage.cache_creation_input_tokens,
                cache_read_input_tokens: usage.cache_read_input_tokens,
            }),
            provider_fields: record.provider_fields.clone(),
        }
    }
}

/// `recorded` as the API types it.
fn message_item(recorded: &meka_base::conversation::RecordedMessage) -> MessageItem {
    MessageItem {
        message: message_body(&recorded.message),
        reply: recorded
            .reply
            .as_ref()
            .map(|record| Box::new(ReplyView::from(record))),
    }
}

/// An entry of a session's history.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct HistoryItem {
    /// The entry's position in the session's log: never reused, and the order of the history.
    pub(crate) position: i64,
    /// RFC 3339, when the entry was said: when it was written, or for a copy a compaction kept
    /// standing alone, when the message it copies was.
    pub(crate) created_at: String,
    /// The turn that said the entry, as `GET /v1/sessions/{id}/turns` lists it: the one that wrote
    /// it, or for a copy a compaction kept standing alone, the one that said the message it
    /// copies; omitted on one said between turns or whose row names no turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) turn_id: Option<Uuid>,
    #[serde(flatten)]
    pub(crate) kind: HistoryItemKind,
}

/// What a [`HistoryItem`] is, by its `type`.
#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum HistoryItemKind {
    /// A message, where it was said.
    Message(MessageItem),
    /// A compaction, where it happened.
    Compaction(CompactionItem),
    /// A compaction that failed or was stopped, where it ended, with what it did on the way.
    CompactionFailed(CompactionFailedItem),
    /// A rewind, and the positions it took out of the history.
    Rewind(RewindItem),
    /// A prompt a turn took back to join a message to it; the message it joined follows.
    Join(JoinItem),
}

/// A compaction as the history says it.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CompactionItem {
    /// The summary as the agent or the summarizer wrote it. The message the model reads in its
    /// place is on `GET /v1/sessions/{id}/context/messages`.
    pub(crate) summary: String,
    /// The rounds the checkpoint turn ran on the way, as they happened: each reply as returned
    /// with its record, and the results sent back. Empty when no checkpoint round ran.
    pub(crate) checkpoint: Vec<MessageItem>,
    /// The summarizer's replies, as returned with their records, when the summarizer wrote the
    /// summary.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) summarizer: Vec<MessageItem>,
    #[serde(flatten)]
    pub(crate) compaction: meka_runtime::view::CompactionView,
}

/// A compaction that failed or was stopped, as the history says it.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CompactionFailedItem {
    /// What set it going: `reactive`, `proactive`, `manual`, `requested`, `emergency` or
    /// `retention`.
    pub(crate) trigger: String,
    /// The memories its checkpoint wrote, which stay written.
    pub(crate) memories_written: Vec<String>,
    /// See [`CompactionItem::checkpoint`].
    pub(crate) checkpoint: Vec<MessageItem>,
    /// See [`CompactionItem::summarizer`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) summarizer: Vec<MessageItem>,
    /// What it failed on; absent when it was stopped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

/// A rewind as the history says it.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct RewindItem {
    /// The positions it took out of the history, as ranges in order: one for the turns after the
    /// last compaction, and one more for each run of turns the compaction kept, which the history
    /// shows where they were said, before it.
    pub(crate) ranges: Vec<PositionRange>,
    /// How many turns it took.
    pub(crate) turns: usize,
}

/// A joined prompt as the history says it.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct JoinItem {
    /// The positions the turn took back, as ranges in order.
    pub(crate) ranges: Vec<PositionRange>,
}

/// The positions of a session's history from `from` through `through`, both included; another
/// session's positions between them are no part of it.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct PositionRange {
    pub(crate) from: i64,
    pub(crate) through: i64,
}

/// `rows` as the ranges an item carries, each run its first and its last position.
fn position_ranges(rows: impl Iterator<Item = (i64, i64)>) -> Vec<PositionRange> {
    rows.map(|(from, through)| PositionRange { from, through })
        .collect()
}

/// A message as a history entry says it, and for a reply what its provider said about it.
fn message_kind(
    message: &Message,
    reply: Option<&meka_base::conversation::ReplyRecord>,
) -> HistoryItemKind {
    HistoryItemKind::Message(MessageItem {
        message: message_body(message),
        reply: reply.map(|record| Box::new(ReplyView::from(record))),
    })
}

/// A compaction, the `generation`th, as a history entry says it.
fn compaction_kind(
    record: &meka_base::conversation::CompactionRecord,
    generation: u64,
) -> HistoryItemKind {
    HistoryItemKind::Compaction(CompactionItem {
        summary: record.written_summary.clone(),
        checkpoint: record.checkpoint.iter().map(message_item).collect(),
        summarizer: record.summarizer.iter().map(message_item).collect(),
        compaction: meka_runtime::view::CompactionView::new(record, generation),
    })
}

/// A compaction that failed or was stopped, as a history entry says it.
fn compaction_failed_kind(failure: &meka_base::conversation::FailedCompaction) -> HistoryItemKind {
    HistoryItemKind::CompactionFailed(CompactionFailedItem {
        trigger: failure.trigger.name().to_string(),
        memories_written: failure.memories_written.clone(),
        checkpoint: failure.checkpoint.iter().map(message_item).collect(),
        summarizer: failure.summarizer.iter().map(message_item).collect(),
        error: failure
            .error
            .as_ref()
            .map(|error| error.sentence(crate::errors::api_wording)),
    })
}

/// `recorded`, a row as the runtime tells it, as the API says it.
pub(crate) fn recorded_history_item(recorded: &meka_runtime::event::Recorded) -> HistoryItem {
    use meka_runtime::event::{Row, RowPosition};
    let runs = |rows: &[std::ops::RangeInclusive<RowPosition>]| {
        position_ranges(rows.iter().map(|rows| (rows.start().0, rows.end().0)))
    };
    let kind = match &recorded.row {
        Row::Message { body, reply } => message_kind(body, reply.as_ref()),
        Row::Compaction { record, generation } => compaction_kind(record, *generation),
        Row::CompactionFailed { failure, .. } => compaction_failed_kind(failure),
        Row::Rewind { rows, turns } => HistoryItemKind::Rewind(RewindItem {
            ranges: runs(rows),
            turns: *turns,
        }),
        Row::Join { rows } => HistoryItemKind::Join(JoinItem { ranges: runs(rows) }),
    };
    HistoryItem {
        position: recorded.position.0,
        created_at: recorded.at.to_rfc3339(),
        turn_id: recorded.turn_id,
        kind,
    }
}

/// Where to read a page of history from: below `before`, above `after`, or the last page.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct HistoryQuery {
    /// The page below this position: the `next_before` of the page above it.
    #[serde(default)]
    pub(crate) before: Option<i64>,
    /// The page above this position: the `next_after` of the page below it, or the last position
    /// a client holds, to read what it has not.
    #[serde(default)]
    pub(crate) after: Option<i64>,
    /// How many entries at most: 200 by default, clamped to 1..1000.
    #[serde(default)]
    pub(crate) limit: Option<usize>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct HistoryResponse {
    pub(crate) session_id: Uuid,
    /// The conversation's position as the page was read, which its `ETag` also carries.
    pub(crate) position: i64,
    /// The entries, oldest first.
    pub(crate) items: Vec<HistoryItem>,
    /// Present when older entries remain: the `before` of the page below.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_before: Option<i64>,
    /// Present when newer entries remain: the `after` of the page above.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_after: Option<i64>,
}

/// The most entries a page of history holds.
pub(crate) const HISTORY_PAGE_MOST_ENTRIES: usize = 1000;

/// How many entries a page of history holds when `limit` is not given.
pub(crate) const HISTORY_PAGE_ENTRIES: usize = 200;

/// The 422 for a page of history asked for both below and above a position.
pub(crate) fn both_edges() -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::InvalidBody,
        StatusCode::UNPROCESSABLE_ENTITY,
        "`before` and `after` each name a page; send one of them",
    )
}

/// A message of the context.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ContextMessage {
    /// The position of the history item this message shows: its own row, the row a copy a
    /// compaction kept stands for, the row a message Meka rewrote in place was said in, or a
    /// summary's compaction.
    pub(crate) position: i64,
    /// RFC 3339, when the entry it shows was said.
    pub(crate) created_at: String,
    /// The turn that said the entry it shows; omitted on a summary, on one said between turns,
    /// and on one whose row names no turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) turn_id: Option<Uuid>,
    pub(crate) role: String,
    pub(crate) content: Vec<ContentBlockView>,
    /// Present only on a compaction summary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compaction: Option<meka_runtime::view::CompactionView>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ContextMessagesResponse {
    pub(crate) session_id: Uuid,
    /// The conversation's position as the context was read, which its `ETag` also carries.
    pub(crate) position: i64,
    /// Every message of the context, in the order the model reads them.
    pub(crate) messages: Vec<ContextMessage>,
}

/// A message of the context as the API says it, stamped with the history item it shows, and on a
/// summary the compaction that wrote it.
pub(crate) fn context_message(
    position: i64,
    created_at: String,
    turn_id: Option<Uuid>,
    message: &Message,
    compaction: Option<meka_runtime::view::CompactionView>,
) -> ContextMessage {
    ContextMessage {
        position,
        created_at,
        turn_id,
        role: message.role.name().to_string(),
        content: message.content.iter().map(view_for_block).collect(),
        compaction,
    }
}

/// The entity tag of a conversation: its position, which every change to it moves.
pub(crate) fn conversation_etag(position: i64) -> HeaderValue {
    HeaderValue::from_str(&format!("\"{position}\""))
        .unwrap_or_else(|_| HeaderValue::from_static("\"\""))
}

/// The `If-Match` precondition on an edit of the conversation: refused with 412 when none of the
/// tags the client sent is the conversation's current one, so an edit decided on a conversation the
/// client read never lands on one it has not seen. No header is no precondition. `*` matches any
/// conversation, and a weak tag matches none, as RFC 9110 has it for a state-changing request.
pub(crate) fn check_if_match(
    headers: &HeaderMap,
    position: i64,
    session_id: Uuid,
) -> Result<(), ProblemDetail> {
    let tags = if_match_tags(headers);
    if tags.is_empty() {
        return Ok(());
    }
    let current = conversation_etag(position);
    let current = current.to_str().unwrap_or_default();
    if tags.iter().any(|tag| *tag == "*" || *tag == current) {
        return Ok(());
    }
    Err(precondition_failed(session_id, position))
}

/// The tags `If-Match` lists, in the order sent: none when there is no such header.
pub(crate) fn if_match_tags(headers: &HeaderMap) -> Vec<&str> {
    headers
        .get_all(header::IF_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .collect()
}

/// The 412 for an edit decided on a conversation that has moved on since, to `position`.
pub(crate) fn precondition_failed(session_id: Uuid, position: i64) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::PreconditionFailed,
        StatusCode::PRECONDITION_FAILED,
        format!(
            "the conversation has changed since it was read; read `GET /v1/sessions/{session_id}/history` again and retry with its `ETag`"
        ),
    )
    .with("session_id", session_id.to_string())
    .with("position", position)
}

/// The hash an image view names. A message read back holds a reference into the store; one
/// announced as it is appended still holds the bytes, which the store is filing under the same
/// name, so the view names it rather than sending nothing. A payload that is not base64 stays
/// inline in the row and is named by nothing.
fn blob_hash(source: &meka_base::image::ImageSource) -> Option<String> {
    match source {
        meka_base::image::ImageSource::Blob { hash, .. } => Some(hash.clone()),
        meka_base::image::ImageSource::Base64 { data, .. } => {
            base64::engine::general_purpose::STANDARD
                .decode(data.as_bytes())
                .ok()
                .map(|bytes| meka_runtime::catalog::content_hash(&bytes))
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ContentBlockView {
    Text {
        text: String,
        /// The part's fields nothing else holds, as its provider returned them (a Responses
        /// message's `phase`).
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schema(value_type = Option<Object>)]
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    },
    /// Words a model returned in the field its provider keeps for declining (OpenAI's `refusal`).
    Refusal {
        text: String,
        /// The part's fields nothing else holds, as its provider returned them.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schema(value_type = Option<Object>)]
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    },
    /// What a provider returned that Meka reads no block from, verbatim and in the order it
    /// arrived; never sent back to a model.
    Unrecognized {
        #[schema(value_type = Vec<Object>)]
        parts: Vec<serde_json::Value>,
    },
    /// What Meka injected ahead of the user's words for that turn (permission and environment
    /// context, catalog changes, background outcomes, the resume notice), which the model
    /// saw as text ahead of them. Typed so a client can show or hide it; `text` alone is the words.
    TurnContext { text: String },
    /// Words Meka wrote into the model's own turn in the user's role, to send it back to work:
    /// `kind` is `visible_reply` after a reply with no visible text, `checklist` after one that
    /// left checklist items open. Typed so a client can show it as Meka's rather than the person's.
    Nudge { kind: String, text: String },
    /// Words Meka wrote into a user message in place of what it removed (an image the provider
    /// rejected or the request budget could not carry): `note` the sentence, `text` as the model
    /// read it, behind Meka's label. Typed so a client shows it as Meka's rather than the person's.
    HarnessNote { note: String, text: String },
    /// The message a compaction put in place of the turns it summarized, as the model reads it.
    /// The message's `compaction` says what the compaction was, its summary as written included.
    Summary { text: String },
    /// An inbox item the model read: `text` as it read it, header included, `body` the person's
    /// words, with the item's id, its class (`steer`, `followup`, `interrupt`) and its source
    /// where they were recorded. Typed so a client shows the words as the person's and labels
    /// them without parsing the header.
    Inbox {
        #[serde(skip_serializing_if = "Option::is_none")]
        item_id: Option<Uuid>,
        #[serde(skip_serializing_if = "Option::is_none")]
        class: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        body: String,
        text: String,
    },
    /// A schedule's fire the model read: `text` as it read it, `prompt` the schedule's words,
    /// `schedule_id` the schedule. Typed so a client shows it as a fire rather than as words a
    /// person typed.
    Scheduled {
        schedule_id: String,
        prompt: String,
        text: String,
    },
    /// Finished background work the model read, the tasks `task_ids` name: the `text` a
    /// `task.reported` feed event carried, or a turn of its own delivered.
    BackgroundReport { task_ids: Vec<String>, text: String },
    /// A skill or an MCP prompt somebody invoked by name: `kind` is `skill` or `mcp_prompt`,
    /// `name` what was invoked (an MCP prompt as `server:prompt`), `directive` the words typed
    /// with it, a file an editor attached among them named by its mention (`@name`), blank when
    /// none were, and `text` what the model read, the expanded body and file contents included.
    Invocation {
        kind: String,
        name: String,
        directive: String,
        text: String,
    },
    /// A resource an editor attached among the person's words, where it was attached: its `uri`
    /// and `name`, with `text` the tag the model read, contents included.
    Resource {
        uri: String,
        name: String,
        text: String,
    },
    Image {
        // Signal an input image was present without the base64 payload, mirroring
        // `ToolResultContentView::Image`, so history responses stay tractable.
        media_type: String,
        /// Content hash of the stored bytes; `GET /v1/sessions/{id}/blobs/{hash}` returns them.
        /// Absent only for an image the store never externalized.
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
    },
    /// Reasoning the model showed, in the parts its provider returned it in.
    Thinking {
        parts: Vec<ReasoningPartView>,
        /// The part's fields nothing else holds, as its provider returned them.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schema(value_type = Option<Object>)]
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    },
    /// Encrypted reasoning whose contents the API withholds; surfaced as a presence marker so
    /// history responses note it occurred without exposing the opaque payload.
    RedactedThinking {
        /// The part's fields nothing else holds, as its provider returned them.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schema(value_type = Option<Object>)]
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    },
    ToolUse {
        id: String,
        name: String,
        /// The arguments; `{}` when `unparsed` is present.
        #[schema(value_type = Object)]
        input: serde_json::Value,
        /// What the model sent as the arguments when it was not a JSON object, and why the call
        /// was refused.
        #[serde(skip_serializing_if = "Option::is_none")]
        unparsed: Option<UnparsedArgumentsView>,
        /// Every field the provider put on the call beyond its id, name and arguments, as it came.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[schema(value_type = Option<Object>)]
        provider_fields: Option<meka_base::conversation::ProviderFields>,
    },
    ToolResult {
        tool_use_id: String,
        is_error: bool,
        content: Vec<ToolResultContentView>,
    },
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ToolResultContentView {
    Text {
        text: String,
    },
    Image {
        // Just signal that an image was present; clients fetching the JSON history don't get
        // the full base64 payload to keep responses tractable.
        media_type: String,
        /// Content hash of the stored bytes; `GET /v1/sessions/{id}/blobs/{hash}` returns them.
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
    },
    /// A deferred tool the result made callable, by name.
    ToolReference {
        tool_name: String,
    },
    /// Words Meka wrote into the result for the model: `note` the sentence, `text` as the model
    /// read it, behind Meka's label.
    HarnessNote {
        note: String,
        text: String,
    },
    /// The line naming where the image after it came from (a file read, a page fetched).
    ImageCaption {
        caption: String,
    },
    /// An output too large to keep inline, saved whole to the scratchpad entry it names, with its
    /// size and its opening.
    LargeOutput {
        scratchpad_entry: String,
        size_bytes: usize,
        preview: String,
    },
}

/// What a model sent as a call's arguments when it was not a JSON object.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct UnparsedArgumentsView {
    /// The text as the model sent it; absent on a call whose row does not keep it, or that
    /// carried no arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    /// Why the text is not arguments, in the words the call was refused with.
    error: String,
}

fn view_for_block(block: &ContentBlock) -> ContentBlockView {
    match block {
        ContentBlock::Text {
            text,
            provider_fields,
        } => ContentBlockView::Text {
            text: text.clone(),
            provider_fields: provider_fields.clone(),
        },
        ContentBlock::Refusal {
            text,
            provider_fields,
        } => ContentBlockView::Refusal {
            text: text.clone(),
            provider_fields: provider_fields.clone(),
        },
        ContentBlock::Unrecognized { parts } => ContentBlockView::Unrecognized {
            parts: parts.clone(),
        },
        ContentBlock::TurnContext { text } => ContentBlockView::TurnContext { text: text.clone() },
        ContentBlock::Nudge { kind, text } => ContentBlockView::Nudge {
            kind: kind.name().to_string(),
            text: text.clone(),
        },
        ContentBlock::HarnessNote { note } => ContentBlockView::HarnessNote {
            note: note.clone(),
            text: meka_base::conversation::harness_note_text(note),
        },
        ContentBlock::Summary { text } => ContentBlockView::Summary { text: text.clone() },
        ContentBlock::Inbox {
            item_id,
            class,
            source,
            body,
            text,
        } => ContentBlockView::Inbox {
            item_id: *item_id,
            class: class.map(|class| class.name().to_string()),
            source: source.clone(),
            body: body.clone(),
            text: text.clone(),
        },
        ContentBlock::Scheduled {
            schedule_id,
            prompt,
            text,
        } => ContentBlockView::Scheduled {
            schedule_id: schedule_id.clone(),
            prompt: prompt.clone(),
            text: text.clone(),
        },
        ContentBlock::BackgroundReport { task_ids, text } => ContentBlockView::BackgroundReport {
            task_ids: task_ids.clone(),
            text: text.clone(),
        },
        ContentBlock::Invocation {
            kind,
            name,
            directive,
            text,
        } => ContentBlockView::Invocation {
            kind: kind.name().to_string(),
            name: name.clone(),
            directive: directive.clone(),
            text: text.clone(),
        },
        ContentBlock::Resource { uri, name, text } => ContentBlockView::Resource {
            uri: uri.clone(),
            name: name.clone(),
            text: text.clone(),
        },
        ContentBlock::Image { source } => ContentBlockView::Image {
            media_type: source.media_type().to_string(),
            hash: blob_hash(source),
        },
        ContentBlock::Thinking {
            parts,
            provider_fields,
            ..
        } => ContentBlockView::Thinking {
            parts: parts
                .iter()
                .map(|part| ReasoningPartView {
                    kind: part.kind.name().to_string(),
                    text: part.text.clone(),
                })
                .collect(),
            provider_fields: provider_fields.clone(),
        },
        ContentBlock::RedactedThinking {
            provider_fields, ..
        } => ContentBlockView::RedactedThinking {
            provider_fields: provider_fields.clone(),
        },
        ContentBlock::ToolUse {
            id,
            name,
            input,
            unparsed,
            provider_fields,
        } => ContentBlockView::ToolUse {
            id: id.clone(),
            name: name.clone(),
            input: input.clone(),
            unparsed: unparsed.as_ref().map(|unparsed| UnparsedArgumentsView {
                text: unparsed.text.clone(),
                error: unparsed.error.clone(),
            }),
            provider_fields: provider_fields.clone(),
        },
        ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            ..
        } => ContentBlockView::ToolResult {
            tool_use_id: tool_use_id.clone(),
            is_error: *is_error,
            content: tool_result_views(content),
        },
    }
}

/// A tool result's content as the wire shows it, with an image reduced to its type and hash.
pub(crate) fn tool_result_views(content: &[ToolResultContent]) -> Vec<ToolResultContentView> {
    content
        .iter()
        .map(|item| match item {
            ToolResultContent::Text { text } => ToolResultContentView::Text { text: text.clone() },
            ToolResultContent::Image { source } => ToolResultContentView::Image {
                media_type: source.media_type().to_string(),
                hash: blob_hash(source),
            },
            ToolResultContent::ToolReference { tool_name } => {
                ToolResultContentView::ToolReference {
                    tool_name: tool_name.clone(),
                }
            }
            ToolResultContent::HarnessNote { note } => ToolResultContentView::HarnessNote {
                note: note.clone(),
                text: meka_base::conversation::harness_note_text(note),
            },
            ToolResultContent::ImageCaption { caption } => ToolResultContentView::ImageCaption {
                caption: caption.clone(),
            },
            ToolResultContent::LargeOutput {
                scratchpad_entry,
                size_bytes,
                preview,
            } => ToolResultContentView::LargeOutput {
                scratchpad_entry: scratchpad_entry.clone(),
                size_bytes: *size_bytes,
                preview: preview.clone(),
            },
        })
        .collect()
}

/// An image's bytes as the blob route answers with them, under their media type.
pub(crate) fn blob_response(media_type: String, bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, media_type),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        bytes,
    )
        .into_response()
}

/// The 404 for an image no message of session `id` holds.
pub(crate) fn blob_not_found(id: Uuid, hash: &str) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        format!("session '{id}' has no image blob '{hash}'"),
    )
    .with("session_id", id.to_string())
}

#[cfg(test)]
mod tests;
