//! A session's history on the runtime: `GET /v1/sessions/{id}/history`, read from the catalog in
//! the rows a live observer is sent.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::header,
    response::{IntoResponse, Response},
};
use meka_base::error::MekaError;
use uuid::Uuid;

use super::state::ServeState;
use crate::{
    host::http::{
        errors::ProblemDetail,
        handlers::messages::{
            HISTORY_PAGE_ENTRIES, HISTORY_PAGE_MOST_ENTRIES, HistoryQuery, HistoryResponse,
            both_edges, conversation_etag, recorded_history_item,
        },
        scope,
    },
    runtime::{event::RowPosition, history::HistoryEdge},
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
