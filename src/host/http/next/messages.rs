//! A session's conversation on the runtime, read from the catalog in the rows a live observer is
//! sent: `GET /v1/sessions/{id}/history`, `GET /v1/sessions/{id}/context/messages` and
//! `GET /v1/sessions/{id}/blobs/{hash}`.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::header,
    response::{IntoResponse, Response},
};
use meka_base::error::{ErrorKind, MekaError};
use uuid::Uuid;

use super::state::ServeState;
use crate::{
    host::http::{
        errors::ProblemDetail,
        handlers::messages::{
            ContextMessagesResponse, HISTORY_PAGE_ENTRIES, HISTORY_PAGE_MOST_ENTRIES, HistoryQuery,
            HistoryResponse, blob_not_found, blob_response, both_edges, context_message,
            conversation_etag, recorded_history_item,
        },
        scope,
    },
    runtime::{event::RowPosition, history::HistoryEdge},
    view::CompactionView,
};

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
