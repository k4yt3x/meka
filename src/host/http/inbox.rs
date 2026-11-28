//! The session inbox: `POST`, `GET` and `DELETE` under `/v1/sessions/{id}/inbox`,
//! each one call on the catalog, which reaches the session resident here or its rows.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use meka_base::{conversation::InboxClass, error::MekaError, inbox::InboxItem};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    host::http::{
        errors::{ErrorKind, ProblemDetail},
        scope,
        sessions::agent_build_problem,
        state::ServeState,
    },
    runtime::handle::{NewInboxItem, retry_deadline},
    view::{InboxItemView, InboxListResponse},
};

/// `item` as the API shows it, retried as this server retries it.
fn view(state: &ServeState, item: InboxItem) -> InboxItemView {
    let until = retry_deadline(&item, state.config.inbox_retry_ceiling);
    InboxItemView::until(item, until)
}

#[utoipa::path(
    post,
    path = "/v1/sessions/{id}/inbox",
    tag = "inbox",
    params(("id" = Uuid, Path, description = "Session UUID")),
    request_body = InboxRequest,
    responses(
        (status = 202, description = "Item recorded; the feed reports its delivery", body = InboxResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 409, description = "Another process holds the session", body = ProblemDetail),
        (status = 422, description = "Blank message, unknown class, or a sub-agent's session", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
pub(crate) async fn enqueue(
    State(state): State<ServeState>,
    scope::Scoped { principal, .. }: scope::Scoped<scope::SessionsWrite>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Result<(StatusCode, Json<InboxResponse>), ProblemDetail> {
    let body: InboxRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("inbox", error))?;
    let key = idempotency_key(&headers)?.map(|key| (principal.token_id.clone(), key));
    let enqueued = state
        .runtime
        .catalog()
        .enqueue(session_id, NewInboxItem {
            class: body.class,
            source: body.source.filter(|source| !source.trim().is_empty()),
            body: body.message.clone(),
            key,
        })
        .await
        .map_err(|error| match error {
            MekaError::EmptyPrompt => {
                ProblemDetail::for_error(&error, state.config.relay_provider_errors)
            }
            error => agent_build_problem(session_id, "failed to enqueue inbox item", error),
        })?;
    let item = enqueued.item;
    // A retry that carries other words under the same key is the contract `POST /turns` refuses
    // too.
    if enqueued.replayed && (item.body != body.message || item.class != body.class) {
        return Err(ProblemDetail::new(
            ErrorKind::Idempotency,
            StatusCode::CONFLICT,
            "Idempotency-Key was used with another message on this session".to_string(),
        )
        .with("session_id", session_id.to_string())
        .with("item_id", item.id.to_string()));
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(InboxResponse::new(view(&state, item), enqueued.replayed)),
    ))
}

#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/inbox",
    tag = "inbox",
    params(("id" = Uuid, Path, description = "Session UUID")),
    responses(
        (status = 200, description = "Items the model has not been shown, oldest first", body = InboxListResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
pub(crate) async fn list(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Path(session_id): Path<Uuid>,
) -> Result<Json<InboxListResponse>, ProblemDetail> {
    let items = state
        .runtime
        .catalog()
        .inbox(session_id)
        .await
        .map_err(|error| match error {
            MekaError::SessionNotFound(_) | MekaError::Leaving => {
                ProblemDetail::for_error(&error, false)
            }
            error => ProblemDetail::internal_sanitized("failed to list inbox items", error)
                .with("session_id", session_id.to_string()),
        })?;
    Ok(Json(InboxListResponse {
        session_id,
        items: items.into_iter().map(|item| view(&state, item)).collect(),
    }))
}

#[utoipa::path(
    delete,
    path = "/v1/sessions/{id}/inbox/{item_id}",
    tag = "inbox",
    params(
        ("id" = Uuid, Path, description = "Session UUID"),
        ("item_id" = Uuid, Path, description = "Inbox item id"),
    ),
    responses(
        (status = 204, description = "Item withdrawn; it will not reach the model"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No such item on this session, or already closed", body = ProblemDetail),
        (status = 409, description = "The item is already in the conversation", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
pub(crate) async fn withdraw(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    Path((session_id, item_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, ProblemDetail> {
    match state.runtime.catalog().withdraw(session_id, item_id).await {
        Ok(_) => Ok(StatusCode::NO_CONTENT),
        // An item on another session, or on none, is not found here, so an id cannot reach across
        // sessions with a token that may not hold the other one.
        Err(MekaError::SessionNotFound(_) | MekaError::InboxItemNotOpen { .. }) => {
            Err(item_not_open(session_id, item_id))
        }
        Err(MekaError::InboxItemAppended { .. }) => Err(item_appended(session_id, item_id)),
        Err(error @ MekaError::Leaving) => Err(ProblemDetail::for_error(&error, false)),
        Err(error) => Err(ProblemDetail::internal_sanitized(
            "failed to withdraw inbox item",
            error,
        )
        .with("session_id", session_id.to_string())),
    }
}

/// The body of `POST /v1/sessions/{id}/inbox`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InboxRequest {
    /// What the model reads, verbatim under a header naming when it arrived and, when given,
    /// `source`.
    pub(crate) message: String,
    /// `steer` reaches a running turn at its next round boundary; `interrupt` cuts the answer it
    /// is streaming and is read at the boundary while a tool runs; `followup` waits for the turn
    /// to end. Any of them rides the next turn's opening, or opens one, when nothing is running.
    #[schema(value_type = String)]
    pub(crate) class: InboxClass,
    /// Who the message is from, as the header names them. Left out or blank, the header names
    /// nobody: who sent a message is the client's to say, and Meka does not guess it from the
    /// token.
    #[serde(default)]
    pub(crate) source: Option<String>,
}

/// The answer to `POST /v1/sessions/{id}/inbox`: the item's identity and state, and what a
/// producer that holds the key needs to know about its fate without listing the inbox.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct InboxResponse {
    pub(crate) item_id: Uuid,
    pub(crate) session_id: Uuid,
    pub(crate) class: String,
    /// The item's state as answered: `pending` on a fresh item, unless a turn already running
    /// read it in the meantime. A replayed `Idempotency-Key` answers the earlier item's.
    pub(crate) state: String,
    /// Whether the `Idempotency-Key` had been used before, so the item is the earlier one.
    pub(crate) replayed: bool,
    /// When Meka stops retrying it: its enqueue plus `[serve] inbox_retry_ceiling`.
    pub(crate) retry_until: String,
    /// On a replayed item, as `GET /v1/sessions/{id}/inbox` shows them: when its next attempt
    /// may run and why the last one failed while it waits, or why it was given up on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) not_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_error: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) failure: Option<String>,
}

impl InboxResponse {
    pub(crate) fn new(item: InboxItemView, replayed: bool) -> Self {
        Self {
            item_id: item.id,
            session_id: item.session_id,
            class: item.class,
            state: item.state,
            replayed,
            retry_until: item.retry_until,
            not_before: item.not_before,
            last_error: item.last_error,
            failure: item.failure,
        }
    }
}

/// The `Idempotency-Key` header, validated the way `POST /turns` validates it.
pub(crate) fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, ProblemDetail> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let key = value.to_str().ok().map(str::trim).unwrap_or_default();
    if key.is_empty() || key.len() > 255 || !key.is_ascii() {
        return Err(ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Idempotency-Key must be non-empty ASCII of at most 255 characters",
        ));
    }
    Ok(Some(key.to_string()))
}

/// The 404 for item `item_id`, which is not open on session `session_id`.
pub(crate) fn item_not_open(session_id: Uuid, item_id: Uuid) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        format!("no inbox item {item_id} is open on session {session_id}"),
    )
    .with("session_id", session_id.to_string())
}

/// The 409 for item `item_id` of session `session_id`, which a turn has put in the conversation.
pub(crate) fn item_appended(session_id: Uuid, item_id: Uuid) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::InboxAppended,
        StatusCode::CONFLICT,
        format!(
            "inbox item {item_id} is already in the conversation; only a turn can answer it now"
        ),
    )
    .with("session_id", session_id.to_string())
}

#[cfg(test)]
mod tests;
