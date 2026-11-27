//! The session inbox on the runtime: `POST`, `GET` and `DELETE` under `/v1/sessions/{id}/inbox`,
//! each one call on the catalog, which reaches the session resident here or its rows.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use meka_base::{error::MekaError, inbox::InboxItem};
use uuid::Uuid;

use super::state::ServeState;
use crate::{
    host::http::{
        errors::{ErrorKind, ProblemDetail},
        handlers::inbox::{
            InboxItemView, InboxListResponse, InboxRequest, InboxResponse, idempotency_key,
            item_appended, item_not_open,
        },
        reattach::agent_build_problem,
        scope,
    },
    runtime::handle::{NewInboxItem, retry_deadline},
};

/// `item` as the API shows it, retried as this server retries it.
fn view(state: &ServeState, item: InboxItem) -> InboxItemView {
    let until = retry_deadline(&item, state.config.inbox_retry_ceiling);
    InboxItemView::until(item, until)
}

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
