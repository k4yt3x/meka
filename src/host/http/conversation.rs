//! A session's conversation reshaped and read out: `POST …/compact`,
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
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    host::http::{
        errors::{ProblemDetail, api_wording},
        messages::{
            HistoryItem, check_if_match, conversation_etag, if_match_tags, precondition_failed,
            recorded_history_item, refusal,
        },
        scope,
        sessions::{agent_build_problem, busy_or_held},
        state::ServeState,
        turn::at_the_cap,
    },
    runtime::{
        catalog::ImportBinding,
        edits::{Compact, RewindTo},
        event::RowPosition,
        history::HistoryEdge,
    },
    view::TurnView,
};

/// `POST /v1/sessions/{id}/compact`: summarize the conversation now.
#[utoipa::path(
    post,
    path = "/v1/sessions/{id}/compact",
    tag = "conversation",
    params(("id" = Uuid, Path, description = "Session UUID")),
    request_body = CompactRequestBody,
    responses(
        (status = 200, description = "Compaction completed: the compaction as `GET /v1/sessions/{id}/history` lists it. The `ETag` header is the conversation's new position", body = HistoryItem),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 409, description = "A turn is in flight; cancel first (`/errors/turn-in-flight`). Or another Meka process holds the session (`/errors/session-locked`)", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body, nothing to compact, or the id names a sub-agent's conversation (`/errors/session-not-drivable`), which no payload makes acceptable", body = ProblemDetail),
        (status = 429, description = "The server already runs `[serve] max_concurrent_turns` turns (`/errors/concurrency-limit`); the `Retry-After` header says when to try again", body = ProblemDetail),
        (status = 502, description = "The provider rejected or failed the summarizing turn. Read `type`: `/errors/provider-unavailable` is worth resending after a pause, `/errors/provider` covers everything Meka does not classify, and `/errors/context-overflow` here means the conversation will not fit even to summarize it", body = ProblemDetail),
        (status = 503, description = "An MCP server the checkpoint turn needed was unavailable (`/errors/mcp-unavailable`)", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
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

/// `GET /v1/sessions/{id}/context`: what the context holds, measured.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/context",
    tag = "conversation",
    params(("id" = Uuid, Path, description = "Session UUID")),
    responses(
        (status = 200, description = "Context occupancy", body = ContextResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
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

/// `POST /v1/sessions/{id}/rewind`: take the conversation back to before a turn.
#[utoipa::path(
    post,
    path = "/v1/sessions/{id}/rewind",
    tag = "conversation",
    request_body = RewindRequestBody,
    params(
        ("id" = Uuid, Path, description = "Session UUID"),
        ("If-Match" = Option<String>, Header, description = "The conversation's `ETag`, from `GET /v1/sessions/{id}/history` or `/context/messages`, the edit was decided on. The rewind is refused with 412 when the conversation has changed since."),
    ),
    responses(
        (status = 200, description = "The rewind as `GET /v1/sessions/{id}/history` lists it. The `ETag` header is the conversation's new position", body = HistoryItem),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 409, description = "A turn is in flight; cancel first (`/errors/turn-in-flight`). Or another Meka process holds the session, as a running sub-agent's parent does (`/errors/session-locked`)", body = ProblemDetail),
        (status = 412, description = "`If-Match` names a conversation that has since changed (`/errors/precondition-failed`); `position` carries the current one", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body, or `turn_id` names no turn the context holds", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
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
/// none, or `*`, which matches any conversation; refused as a 412 when no tag it lists is the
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
/// turn the context does not hold in this route's words, the rest as every session's refusal.
pub(crate) fn edit_refused(id: Uuid, context: &str, error: MekaError) -> ProblemDetail {
    match error {
        MekaError::Precondition { position } => precondition_failed(id, position),
        MekaError::TurnNotInContext { turn } => turn_not_in_context(id, turn),
        error => agent_build_problem(id, context, error),
    }
}

/// `GET /v1/sessions/{id}/turns`: every turn that began on the session, newest first.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/turns",
    tag = "conversation",
    params(
        ("id" = Uuid, Path, description = "Session UUID"),
        TurnsQuery,
    ),
    responses(
        (status = 200, description = "A page of turns, newest first", body = TurnsResponse),
        (status = 400, description = "`before` is not a UUID (`/errors/invalid-body`)", body = ProblemDetail),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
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

/// `GET /v1/sessions/{id}/turns/{turn_id}`: one turn, the resource a detached request's
/// `Location` names.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/turns/{turn_id}",
    tag = "conversation",
    params(
        ("id" = Uuid, Path, description = "Session UUID"),
        ("turn_id" = Uuid, Path, description = "Turn UUID, as `turn.started` and the 202 of a detached request name it"),
    ),
    responses(
        (status = 200, description = "The turn, with its ending once it has one", body = crate::view::TurnView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found (`/errors/session-not-found`), or no turn of it has this id (`/errors/not-found`)", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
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

/// `GET /v1/sessions/{id}/export`: the session's archive.
///
/// The whole event log, every sub-agent's beside it, as the archive `POST /v1/sessions/import`
/// takes. Its shape is the store's, versioned by `format_version`, which an import refuses unless
/// it can bring the archive forward.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/export",
    tag = "conversation",
    params(("id" = Uuid, Path, description = "Session UUID")),
    responses(
        (status = 200, description = "The session's archive, the object `POST /v1/sessions/import` takes, versioned by its `format_version`", body = Object, content_type = "application/json"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 409, description = "The session is busy (`/errors/turn-in-flight`) or another Meka process holds it (`/errors/session-locked`): an archive is made of a session at rest", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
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

/// `POST /v1/sessions/import`: recreate a session tree from an export envelope.
#[utoipa::path(
    post,
    path = "/v1/sessions/import",
    tag = "conversation",
    request_body(content = String, description = "A `format=json` export envelope", content_type = "application/json"),
    responses(
        (status = 201, description = "Session tree imported", body = ImportResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Malformed or unsupported envelope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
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

#[derive(Debug, Deserialize, ToSchema, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompactRequestBody {
    /// Free-text guidance on what to preserve or drop, the wire equivalent of `/compact
    /// <instructions>`. Reaches the checkpoint turn and the fallback summarizer alike.
    #[serde(default)]
    pub(crate) instructions: Option<String>,
    /// Whether to keep the most recent turns verbatim after the summary. Defaults to `false`, no
    /// tail; `true` keeps one, whatever the checkpoint turn answers.
    #[serde(default)]
    pub(crate) keep_recent: Option<bool>,
}

/// The body of `POST /v1/sessions/{id}/compact`, refused as a 422 when it is not one.
pub(crate) fn compact_body(raw_body: &[u8]) -> Result<CompactRequestBody, ProblemDetail> {
    // An empty body means "compact with no guidance", which is the common case; `serde_json` would
    // reject the zero-length slice, so treat it as `{}` rather than making every client send one.
    if raw_body.is_empty() {
        Ok(CompactRequestBody::default())
    } else {
        serde_json::from_slice(raw_body)
            .map_err(|error| ProblemDetail::invalid_body("compact", error))
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ContextResponse {
    pub(crate) session_id: Uuid,
    /// The conversation's position, which `GET /v1/sessions/{id}/context/messages` and its `ETag`
    /// carry too.
    pub(crate) position: i64,
    /// Tokens behind the most recent provider round, omitted when no turn has run since this
    /// process loaded the session.
    ///
    /// Absent rather than zero, deliberately. A re-attached session has a full conversation and an
    /// unmeasured window, and reporting `0` there would read as "empty" to every client that
    /// divides by `window`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) used: Option<u64>,
    /// The model's context window, omitted when Meka has no metadata for it. A percentage of an
    /// unknown denominator is worse than silence, so clients should suppress occupancy rather than
    /// assume a default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) window: Option<u64>,
    /// Estimated system prompt + tool schemas: the part of the window compaction cannot reclaim.
    ///
    /// Absent, not zero, when nothing has measured it. Same reasoning as `used`: the counter is
    /// only stamped mid-turn, so a session evicted or re-attached since its last turn has a real
    /// overhead of several thousand tokens and a recorded one of zero. Reporting `0` would make a
    /// client computing `used - overhead` confidently wrong rather than visibly uninformed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) overhead: Option<u64>,
    /// Occupancy at which auto-compaction fires, omitted when it is switched off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compact_at_percent: Option<u64>,
    /// How many times this session has already been compacted. Fidelity degrades with each pass,
    /// so a client deciding whether to fork rather than compact again wants this.
    pub(crate) generation: u64,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RewindRequestBody {
    /// The first turn to drop: the conversation goes back to how it stood before this turn, as
    /// `GET /v1/sessions/{id}/turns` names it, and every later turn goes too.
    pub(crate) turn_id: Uuid,
}

/// The refusal for a rewind or a branch to a turn the context does not hold: another session's,
/// one a compaction summarized, a compaction's own, one that left nothing in it, or none at all.
pub(crate) fn turn_not_in_context(id: Uuid, turn: Uuid) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::InvalidBody,
        StatusCode::UNPROCESSABLE_ENTITY,
        format!("turn '{turn}' has nothing in the conversation the model sees"),
    )
    .with("session_id", id.to_string())
    .with("turn_id", turn.to_string())
}

/// The 409 for a rewind of a session another process is running.
pub(crate) fn rewind_held_elsewhere(id: Uuid) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::SessionLocked,
        StatusCode::CONFLICT,
        "another Meka process is running this session, so its conversation cannot be rewound from \
         here",
    )
    .with("session_id", id.to_string())
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct TurnsQuery {
    /// How many turns at most. Default 50, clamped to 1..200.
    #[serde(default)]
    pub(crate) limit: Option<u32>,
    /// The id of the oldest turn already read; the page holds the turns before it.
    #[serde(default)]
    pub(crate) before: Option<Uuid>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct TurnsResponse {
    pub(crate) session_id: Uuid,
    /// Newest first.
    pub(crate) turns: Vec<crate::view::TurnView>,
    /// The id to pass back as `before` for the next page, when turns remain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_before: Option<Uuid>,
}

/// How many turns a page of `GET /v1/sessions/{id}/turns` holds for `limit`.
pub(crate) fn turns_limit(limit: Option<u32>) -> u32 {
    limit.unwrap_or(50).clamp(1, 200)
}

/// The 404 for a turn that did not begin on session `id`.
pub(crate) fn turn_not_found(id: Uuid, turn_id: Uuid) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        format!("no turn {turn_id} began on session {id}"),
    )
    .with("session_id", id.to_string())
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ImportResponse {
    /// Freshly minted id for the imported root. Import never reuses the exported ids, so the same
    /// envelope can be imported twice without collision.
    pub(crate) session_id: Uuid,
    /// Total sessions written, including sub-agent descendants.
    pub(crate) sessions_imported: usize,
}

/// Refuse an envelope large enough to hold the database against every other request.
fn store_too_large(count: usize) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::InvalidBody,
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "session export contains {} sessions, more than the {} this server imports in one \
             request; import it with `meka session import`",
            count,
            meka_store::export::MAX_IMPORT_SESSIONS
        ),
    )
}

/// The archive the body of `POST /v1/sessions/import` holds, refused as a 422 when it is none or
/// holds more sessions than one request imports.
pub(crate) fn import_archive(
    raw_body: &[u8],
) -> Result<meka_store::export::SessionExport, ProblemDetail> {
    let export = meka_store::export::parse_session_export(raw_body)
        .map_err(|error| ProblemDetail::invalid_body("session import", error))?;
    if export.sessions.len() > meka_store::export::MAX_IMPORT_SESSIONS {
        return Err(store_too_large(export.sessions.len()));
    }
    Ok(export)
}
