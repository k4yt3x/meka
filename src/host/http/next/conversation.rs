//! A session's conversation reshaped and read out on the runtime: `POST …/compact`,
//! `GET …/context`, `POST …/rewind`, `GET …/turns` and one turn, `GET …/export` and
//! `POST /v1/sessions/import`.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use meka_base::error::{ErrorKind, MekaError};
use uuid::Uuid;

use super::{messages::refusal, sessions::busy_or_held, state::ServeState, turn::at_the_cap};
use crate::{
    host::http::{
        errors::{ProblemDetail, api_wording},
        handlers::{
            conversation::{
                ContextResponse, ImportResponse, RewindRequestBody, TurnsQuery, TurnsResponse,
                compact_body, import_archive, rewind_held_elsewhere, turn_not_found,
                turn_not_in_context, turns_limit,
            },
            messages::{
                check_if_match, conversation_etag, if_match_tags, precondition_failed,
                recorded_history_item,
            },
        },
        reattach::agent_build_problem,
        scope,
    },
    runtime::{
        catalog::ImportBinding,
        edits::{Compact, RewindTo},
        event::RowPosition,
        history::HistoryEdge,
    },
    view::TurnView,
};

pub(crate) async fn compact(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    Path(id): Path<Uuid>,
    raw_body: Bytes,
) -> Result<Response, ProblemDetail> {
    let body = compact_body(&raw_body)?;
    let compact = Compact {
        instructions: body.instructions,
        keep_recent: body.keep_recent,
        unless_changed: None,
    };
    let compacted =
        state
            .runtime
            .catalog()
            .compact(id, compact)
            .await
            .map_err(|error| match error {
                MekaError::TooManyTurns { retry_after } => at_the_cap(&state, retry_after),
                error if error.kind() == ErrorKind::Internal => {
                    ProblemDetail::internal_sanitized("failed to compact the conversation", error)
                        .with("session_id", id.to_string())
                }
                // The compaction's own failure among them, which nothing else answered or logged.
                error => ProblemDetail::for_error(&error, state.config.relay_provider_errors)
                    .with("session_id", id.to_string()),
            })?;
    tracing::info!("compacted session {id} via HTTP");
    Ok((
        [(header::ETAG, conversation_etag(compacted.position.0))],
        Json(recorded_history_item(&compacted.compaction)),
    )
        .into_response())
}

pub(crate) async fn context(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Path(id): Path<Uuid>,
) -> Result<Json<ContextResponse>, ProblemDetail> {
    let view = state
        .runtime
        .catalog()
        .context(id)
        .await
        .map_err(|error| agent_build_problem(id, "failed to read the context", error))?;
    Ok(Json(ContextResponse {
        session_id: id,
        position: view.position.0,
        used: view.gauge.used,
        window: view.gauge.window,
        overhead: view.gauge.overhead,
        compact_at_percent: view.compact_at_percent,
        generation: view.generation,
    }))
}

pub(crate) async fn rewind(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Result<Response, ProblemDetail> {
    let body: RewindRequestBody = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("rewind", error))?;
    let unless_changed = unless_changed(&state, id, &headers).await?;
    let rewound = match state
        .runtime
        .catalog()
        .rewind(id, RewindTo::Turn(body.turn_id), unless_changed)
        .await
    {
        Ok(rewound) => rewound,
        Err(MekaError::SessionLocked(_)) => return Err(rewind_held_elsewhere(id)),
        Err(error @ MekaError::TurnInFlight { .. }) => {
            return Err(busy_or_held(&state, id, error, || rewind_held_elsewhere(id)).await);
        }
        Err(error) => return Err(edit_refused(id, "failed to rewind the conversation", error)),
    };
    tracing::info!(
        "rewound session {id} via HTTP to before turn {turn}",
        turn = body.turn_id
    );
    Ok((
        [(header::ETAG, conversation_etag(rewound.position.0))],
        Json(recorded_history_item(&rewound.rewind)),
    )
        .into_response())
}

/// The position an edit of session `id` is decided on, as `If-Match` names it: none when it names
/// none, or `*`, which matches any conversation; refused as today's 412 when no tag it lists is the
/// conversation's now. The runtime checks the position again as it edits.
pub(crate) async fn unless_changed(
    state: &ServeState,
    id: Uuid,
    headers: &HeaderMap,
) -> Result<Option<RowPosition>, ProblemDetail> {
    let tags = if_match_tags(headers);
    if tags.is_empty() || tags.contains(&"*") {
        return Ok(None);
    }
    let position = state
        .runtime
        .catalog()
        .history(id, HistoryEdge::Before(None), 1)
        .await
        .map_err(|error| {
            agent_build_problem(id, "failed to read the conversation's position", error)
        })?
        .position;
    check_if_match(headers, position.0, id)?;
    Ok(Some(position))
}

/// What an edit of session `id`'s conversation is refused with, for `error`: a precondition and a
/// turn the context does not hold in today's words, the rest as every session's refusal.
pub(crate) fn edit_refused(id: Uuid, context: &str, error: MekaError) -> ProblemDetail {
    match error {
        MekaError::Precondition { position } => precondition_failed(id, position),
        MekaError::TurnNotInContext { turn } => turn_not_in_context(id, turn),
        error => agent_build_problem(id, context, error),
    }
}

pub(crate) async fn turns(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Path(id): Path<Uuid>,
    Query(query): Query<TurnsQuery>,
) -> Result<Json<TurnsResponse>, ProblemDetail> {
    let limit = turns_limit(query.limit);
    let page = state
        .runtime
        .catalog()
        .turns(id, query.before, limit as usize)
        .await
        .map_err(|error| agent_build_problem(id, "failed to list turns", error))?;
    Ok(Json(TurnsResponse {
        session_id: id,
        turns: page
            .turns
            .iter()
            .map(|turn| TurnView::new(turn, api_wording))
            .collect(),
        next_before: page.next_before,
    }))
}

pub(crate) async fn turn(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Path((id, turn_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<TurnView>, ProblemDetail> {
    match state.runtime.catalog().turn(id, turn_id).await {
        Ok(found) => Ok(Json(TurnView::new(&found.turn, api_wording))),
        Err(error @ MekaError::TurnNotFound { .. }) => {
            tracing::debug!("answered 404 for turn {turn_id} of session {id}: {error}");
            Err(turn_not_found(id, turn_id))
        }
        Err(error) => Err(agent_build_problem(id, "failed to load the turn", error)),
    }
}

pub(crate) async fn export(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Path(id): Path<Uuid>,
) -> Result<Response, ProblemDetail> {
    match state.runtime.catalog().export(id).await {
        Ok(archive) => Ok(Json(archive).into_response()),
        Err(error @ MekaError::TurnInFlight { .. }) => Err(busy_or_held(&state, id, error, || {
            ProblemDetail::for_error(&MekaError::SessionLocked(id), false)
        })
        .await),
        Err(error) => Err(agent_build_problem(
            id,
            "failed to build session export",
            error,
        )),
    }
}

pub(crate) async fn import(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    raw_body: Bytes,
) -> Result<(StatusCode, Json<ImportResponse>), ProblemDetail> {
    let archive = import_archive(&raw_body)?;
    let imported = state
        .runtime
        .catalog()
        .import(archive, ImportBinding::default())
        .await
        .map_err(|error| refusal("failed to import sessions", error))?;
    tracing::info!(
        "imported {count} session(s) via HTTP as root {root}",
        count = imported.written,
        root = imported.root
    );
    Ok((
        StatusCode::CREATED,
        Json(ImportResponse {
            session_id: imported.root,
            sessions_imported: imported.written,
        }),
    ))
}
