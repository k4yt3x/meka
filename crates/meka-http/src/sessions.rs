//! A session: its creation and its record (`POST /v1/sessions`,
//! `GET /v1/sessions/{id}`), the listing and its search, a change of its settings, its deletion, a
//! copy of it, and the tools it may call.

use std::num::NonZeroU32;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use meka_base::{
    error::{ErrorKind, MekaError},
    permission::Permission,
};
use meka_runtime::{
    assembly::spawned_refusal,
    catalog::{Listed, Page, SessionCursor, SessionFilter},
    edits::Fork,
    handle::SettingChange,
    process::{NewSession, OpenOptions, WriteRow},
    prompt::ClientAnswers,
    view::{SessionView, ToolView},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    conversation::{edit_refused, unless_changed},
    errors::ProblemDetail,
    frames::session_response,
    messages::refusal,
    scope,
    state::ServeState,
};

/// POST /v1/sessions: create a session.
///
/// Requires scope `sessions:w`. The session is open by the time it is answered, so its first
/// `POST /turns` does not wait for it to open.
#[utoipa::path(
    post,
    path = "/v1/sessions",
    operation_id = "create_session",
    tag = "sessions",
    request_body = CreateSessionRequest,
    responses(
        (status = 201, description = "Session created", body = SessionResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
pub(crate) async fn create(
    State(state): State<ServeState>,
    scope::Scoped { principal, .. }: scope::Scoped<scope::SessionsWrite>,
    raw_body: Bytes,
) -> Result<(StatusCode, Json<SessionResponse>), ProblemDetail> {
    let body: CreateSessionRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("session creation", error))?;
    let directory = match body.working_directory {
        Some(path) => accepted_cwd(&path)?,
        None => default_working_directory().map_err(no_default_directory)?,
    };
    let levels = state.runtime.installation().levels();
    let level = requested_level(body.permission.as_deref(), levels.default)?;
    let capabilities: SessionCapabilities = body.capabilities.into();
    let new = NewSession {
        level,
        approvals: body.approvals.unwrap_or(levels.approvals),
        profile: body.profile,
        // Empty is the one spelling for none, as it is on a `PATCH`.
        project: body.project.filter(|name| !name.is_empty()),
        directory: directory.clone(),
        roots: Vec::new(),
        run_roots: Vec::new(),
        readable_roots: Vec::new(),
        answers: ClientAnswers {
            approvals: capabilities.supports_permission_prompts,
            elicitations: capabilities.supports_elicitation,
            on_return: capabilities.answers_prompts_on_return,
            shows_reasoning: capabilities.supports_reasoning_stream,
        },
        write_row: WriteRow::Now,
        token_id: Some(principal.token_id.clone()),
    };
    let relay = state.config.relay_provider_errors;
    let handle = state.runtime.create(new).await.map_err(|error| {
        if error.kind() == ErrorKind::Internal {
            ProblemDetail::internal_sanitized("failed to create session", error)
        } else {
            ProblemDetail::for_error(&error, relay)
        }
    })?;
    let id = handle.id().ok_or_else(|| {
        ProblemDetail::internal_sanitized("failed to create session", "its row was not written")
    })?;
    let response = shown(&state, id).await?;
    tracing::info!(
        "session created: id={id} cwd={directory:?} permission={level} token={token}",
        token = principal.token_id,
    );
    Ok((StatusCode::CREATED, Json(response)))
}

/// GET /v1/sessions/{id}: single session metadata.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}",
    operation_id = "get_session",
    tag = "sessions",
    params(("id" = Uuid, Path, description = "Session UUID")),
    responses(
        (status = 200, description = "Session record", body = SessionResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
pub(crate) async fn record(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Path(id): Path<Uuid>,
) -> Result<Json<SessionResponse>, ProblemDetail> {
    shown(&state, id).await.map(Json)
}

/// Session `id`'s record as `GET /v1/sessions/{id}` answers it.
async fn shown(state: &ServeState, id: Uuid) -> Result<SessionResponse, ProblemDetail> {
    let listed = state
        .runtime
        .catalog()
        .show(id)
        .await
        .map_err(|error| match error {
            MekaError::SessionNotFound(_) => ProblemDetail::for_error(&error, false),
            error => agent_build_problem(id, "failed to read session", error),
        })?;
    session_response(&listed, None).ok_or_else(|| {
        ProblemDetail::internal_sanitized("failed to read session", "its row is not written")
    })
}

/// GET /v1/sessions: paginated list. Returns every session the store holds, loaded or not, so
/// audit consumers can see everything whether or not a session was used lately.
#[utoipa::path(
    get,
    path = "/v1/sessions",
    operation_id = "list_sessions",
    tag = "sessions",
    params(ListSessionsQuery),
    responses(
        (status = 200, description = "Page of sessions; with `q`, the sessions a search found, best first", body = ListSessionsResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 422, description = "The cursor is not one this server issued, or was sent beside `q` (`/errors/invalid-body`)", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
pub(crate) async fn list(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Query(query): Query<ListSessionsQuery>,
) -> Result<Json<ListSessionsResponse>, ProblemDetail> {
    let filter = SessionFilter {
        project: query.project,
        include_children: query.include_children.unwrap_or(false),
        cwd: query.working_directory.map(std::path::PathBuf::from),
        parent: query.parent,
        profile: query.profile,
        pinned: query.pinned,
        updated_since: query.updated_since,
    };
    let catalog = state.runtime.catalog();
    let listed = |listed: &Listed, excerpt, excerpt_position| {
        session_response(listed, None).map(|session| ListedSession {
            session,
            excerpt,
            excerpt_position,
        })
    };
    let words = query.q.filter(|words| !meka_base::text::is_blank(words));
    let Some(words) = words else {
        let page = Page {
            limit: NonZeroU32::new(listing_limit(query.limit)),
            after: query.cursor.map(SessionCursor),
            title_chars: None,
        };
        let page = catalog
            .list(filter, page)
            .await
            .map_err(|error| refusal("failed to list sessions", error))?;
        return Ok(Json(ListSessionsResponse {
            sessions: page
                .sessions
                .iter()
                .filter_map(|session| listed(session, None, None))
                .collect(),
            next_cursor: page.next.map(|cursor| cursor.0),
        }));
    };
    if query.cursor.is_some() {
        return Err(search_takes_no_cursor());
    }
    let found = catalog
        .search(&words, filter, search_limit(query.limit))
        .await
        .map_err(|error| refusal("failed to search sessions", error))?;
    Ok(Json(ListSessionsResponse {
        sessions: found
            .into_iter()
            .filter_map(|hit| {
                listed(
                    &hit.session,
                    hit.excerpt,
                    hit.excerpt_at.map(|position| position.0),
                )
            })
            .collect(),
        next_cursor: None,
    }))
}

/// PATCH /v1/sessions/{id}: update mutable session knobs (permission, approvals, cwd, profile)
/// without re-creating the session. Returns the updated metadata.
///
/// A change of permission, approvals or working directory is written and then opens a session that
/// is not loaded, which answers with its refusal when the session can no longer be opened; a
/// title, a pin, a profile or a project is written to the session's record alone.
#[utoipa::path(
    patch,
    path = "/v1/sessions/{id}",
    operation_id = "patch_session",
    tag = "sessions",
    params(("id" = Uuid, Path, description = "Session UUID")),
    request_body = PatchSessionRequest,
    responses(
        (status = 200, description = "Updated session record", body = SessionResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 409, description = "A turn is in flight and the body names `working_directory`, `profile` or `project`; cancel first (`/errors/turn-in-flight`). Or another Meka process holds the session, so only that process may move it (`/errors/session-locked`)", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body, or the id names a sub-agent's conversation, whose permission, cwd and profile come from the terms its parent spawned it with (`/errors/session-not-drivable`)", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
pub(crate) async fn patch(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    Path(id): Path<Uuid>,
    raw_body: Bytes,
) -> Result<Json<SessionResponse>, ProblemDetail> {
    let body: PatchSessionRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("session patch", error))?;
    // Whatever the body names: a sub-agent's settings are the terms its parent spawned it on, and
    // its labels are its parent's to give.
    match state.runtime.catalog().spawn_terms(id).await {
        Ok(Some(terms)) => {
            return Err(agent_build_problem(
                id,
                "failed to read session",
                spawned_refusal(terms, id),
            ));
        }
        Ok(None) => {}
        Err(error) => return Err(agent_build_problem(id, "failed to read session", error)),
    }
    let level = match body.permission.as_deref() {
        Some(level) => Some(requested_level(
            Some(level),
            state.runtime.installation().levels().default,
        )?),
        None => None,
    };
    // What a turn reads opens the session to be changed; what the row alone holds does not.
    let opens = level.is_some() || body.approvals.is_some() || body.working_directory.is_some();
    let changes: Vec<SettingChange> = [
        body.title.map(|title| SettingChange::Title(Some(title))),
        level.map(SettingChange::Level),
        body.approvals.map(SettingChange::Approvals),
        body.working_directory.map(SettingChange::Directory),
        body.profile.map(SettingChange::Profile),
        // Empty is the one spelling for none.
        body.project
            .map(|project| SettingChange::Project((!project.is_empty()).then_some(project))),
        body.pinned.map(SettingChange::Pinned),
    ]
    .into_iter()
    .flatten()
    .collect();
    // Changed first, so a change refused opens nothing: a dormant session's is checked and written
    // without its being opened. A change a turn reads then opens it, before the change is told.
    let catalog = state.runtime.catalog();
    let changed = if opens {
        let changing = catalog.set_all_and_open(id, changes, OpenOptions::default());
        #[cfg(any(debug_assertions, feature = "mock-provider"))]
        mark_the_change(state.turn_hold.as_deref());
        changing.await
    } else {
        catalog
            .set_all(id, changes)
            .await
            .map(|record| (record, Ok(())))
    };
    let (_, opened) = changed.map_err(|error| match error {
        MekaError::TurnInFlight { .. } => turn_in_flight_conflict(id, CHANGE_WHEN_IDLE),
        MekaError::SessionLocked(_) if !opens => repin_held_elsewhere(id),
        error => agent_build_problem(id, "failed to change the session", error),
    })?;
    opened.map_err(|error| agent_build_problem(id, "failed to open the session", error))?;
    shown(&state, id).await.map(Json)
}

/// A test's sight of a change a turn reads being routed, where `MEKA_MOCK_TURN_HOLD` named a path:
/// the path with `.changing` appended is created once the change is sent to the session, or claims
/// it, with no await between, so whatever reaches the session after the mark waits behind the
/// change. No reading of the server from outside can say so: the session shows nothing of a
/// change until its row is written.
#[cfg(any(debug_assertions, feature = "mock-provider"))]
fn mark_the_change(hold: Option<&std::path::Path>) {
    let Some(path) = hold else {
        return;
    };
    if let Err(error) = std::fs::write(path.with_extension("changing"), b"") {
        tracing::warn!("MEKA_MOCK_TURN_HOLD: failed to mark the change: {error}");
    }
}

/// DELETE /v1/sessions/{id}: delete a session and its sub-agents, answered once their work has
/// stopped.
#[utoipa::path(
    delete,
    path = "/v1/sessions/{id}",
    operation_id = "delete_session",
    tag = "sessions",
    params(("id" = Uuid, Path, description = "Session UUID")),
    responses(
        (status = 204, description = "Session deleted (idempotent, also returned for unknown ids)"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 409, description = "A turn is in flight; cancel first (`/errors/turn-in-flight`). Or another Meka process holds the session (`/errors/session-locked`)", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
pub(crate) async fn delete(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ProblemDetail> {
    match state.runtime.catalog().delete(id).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(error @ MekaError::SessionNotFound(_)) => {
            tracing::debug!("answered 204 for a delete of session {id}: {error}");
            Ok(StatusCode::NO_CONTENT)
        }
        Err(error @ MekaError::TurnInFlight { .. }) => Err(busy_or_held(&state, id, error, || {
            ProblemDetail::for_error(&MekaError::SessionLocked(id), false)
        })
        .await),
        Err(error) => Err(refusal("failed to delete session", error)),
    }
}

/// POST /v1/sessions/{id}/fork: copy a session's conversation into a new one.
///
/// Requires scope `sessions:w`. The copy starts with the source's full conversation and is
/// immediately usable; the source is left untouched and need not be loaded, so a session left idle
/// forks just as well as one in use. A source with a turn in flight is refused, like every other
/// write to it: the copy would end on a prompt nothing answered.
#[utoipa::path(
    post,
    path = "/v1/sessions/{id}/fork",
    operation_id = "fork_session",
    tag = "sessions",
    params(
        ("id" = Uuid, Path, description = "Session UUID to fork"),
        ("If-Match" = Option<String>, Header, description = "The conversation's `ETag`, from `GET /v1/sessions/{id}/history` or `/context/messages`, the copy was decided on. The fork is refused with 412 when the source has changed since."),
    ),
    request_body = Option<ForkSessionBody>,
    responses(
        (status = 201, description = "Forked session; a sub-agent's copy is a sub-agent of the same parent", body = SessionResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 409, description = "A turn is in flight on the source; cancel first (`/errors/turn-in-flight`). Or another Meka process holds the source, or the source is a sub-agent at work (`/errors/session-locked`)", body = ProblemDetail),
        (status = 412, description = "`If-Match` names a conversation that has since changed (`/errors/precondition-failed`); `position` carries the current one", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body, or `turn_id` names no turn the source's context holds", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
pub(crate) async fn fork(
    State(state): State<ServeState>,
    scope::Scoped { principal, .. }: scope::Scoped<scope::SessionsWrite>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Result<(StatusCode, Json<SessionResponse>), ProblemDetail> {
    let body = fork_body(&raw_body)?;
    let directory = body
        .working_directory
        .as_deref()
        .map(accepted_cwd)
        .transpose()?;
    let unless_changed = unless_changed(&state, id, &headers).await?;
    let catalog = state.runtime.catalog();
    // The source's, which its copy takes with it.
    let spawned = catalog
        .spawn_terms(id)
        .await
        .map_err(|error| agent_build_problem(id, "failed to read session", error))?;
    let fork = Fork {
        at_turn: body.turn_id,
        unless_changed,
        directory,
        roots: None,
        token_id: Some(principal.token_id.clone()),
    };
    // A root's copy is opened before it is answered and told created, so that both carry a held
    // session's record, its checklist among it. A sub-agent's copy is a sub-agent's, which only a
    // parent opens.
    let forked = match spawned {
        None => {
            catalog
                .fork_and_open(id, fork, OpenOptions::default())
                .await
        }
        Some(_) => catalog.fork(id, fork).await.map(Ok),
    };
    let opened = match forked {
        Ok(opened) => opened,
        Err(error @ MekaError::TurnInFlight { .. }) => {
            return Err(busy_or_held(&state, id, error, || {
                ProblemDetail::for_error(&MekaError::SessionLocked(id), false)
            })
            .await);
        }
        Err(error) => return Err(edit_refused(id, "failed to fork session", error)),
    };
    // A copy that could not be opened is the runtime's to take back, and was told to nobody: the
    // refusal names the source.
    let copy = opened
        .map_err(|error| agent_build_problem(id, "failed to open the forked session", error))?;
    let copy = copy.id().ok_or_else(|| {
        ProblemDetail::internal_sanitized("failed to fork session", "the copy has no row")
    })?;
    let response = shown(&state, copy).await?;
    tracing::info!(
        "session forked: source={id} id={copy} token={token}",
        token = principal.token_id,
    );
    Ok((StatusCode::CREATED, Json(response)))
}

/// `GET /v1/sessions/{id}/tools`: what this session's agent can call.
///
/// Per-session rather than server-global because the catalog includes the session's MCP tools and
/// which of its tools are deferred or loaded, neither of which is the same for every session.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/tools",
    operation_id = "list_tools",
    tag = "discovery",
    params(("id" = uuid::Uuid, Path, description = "Session UUID")),
    responses(
        (status = 200, description = "Tool catalog", body = ToolsResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session not found", body = ProblemDetail),
        (status = 409, description = "Session is not loaded; run a turn first", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
pub(crate) async fn tools(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Path(id): Path<Uuid>,
) -> Result<Json<ToolsResponse>, ProblemDetail> {
    // A sub-agent's catalog is its parent's run's, never this server's to list.
    let spawned = state
        .runtime
        .catalog()
        .spawn_terms(id)
        .await
        .map_err(|error| agent_build_problem(id, "failed to read session", error))?;
    if spawned.is_some() {
        return Err(tools_need_a_loaded_session(id));
    }
    // Read without keeping the session loaded: a catalog is a loaded session's, never a reason to
    // load one.
    let Some((handle, _)) = state.runtime.lookup(id) else {
        shown(&state, id).await?;
        return Err(tools_need_a_loaded_session(id));
    };
    let tools = handle.tools().await.map_err(|error| match error {
        MekaError::SessionClosed => {
            tracing::debug!("answered 409 for the tools of session {id}: {error}");
            tools_need_a_loaded_session(id)
        }
        error => agent_build_problem(id, "failed to list the session's tools", error),
    })?;
    Ok(Json(ToolsResponse {
        tools: tools
            .into_iter()
            .map(|tool| ToolView::new(tool.name, tool.description, tool.permission, tool.deferred))
            .collect(),
    }))
}

/// What an edit of session `id` refused as `busy` is answered: a sub-agent's at work is its
/// parent's to hold, as a session another process runs is, and `held` words that; any other
/// session's runs a turn.
pub(crate) async fn busy_or_held(
    state: &ServeState,
    id: Uuid,
    busy: MekaError,
    held: impl FnOnce() -> ProblemDetail,
) -> ProblemDetail {
    match state.runtime.catalog().spawn_terms(id).await {
        Ok(Some(_)) => {
            tracing::debug!("answered session {id}'s refusal as held by its parent: {busy}");
            held()
        }
        Ok(None) => agent_build_problem(id, "failed to edit the session", busy),
        Err(error) => agent_build_problem(id, "failed to read session", error),
    }
}

/// Per-session capabilities flags declared at create time. Defaults match the bot/bridge use
/// case (server handles everything locally; SSE clients get assistant text + tool calls but not
/// thinking deltas). See the HTTP API docs § "Capabilities".
///
/// Stored with the session, so a session opened again keeps what its client declared.
#[derive(Debug, Clone, Copy, Serialize, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct SessionCapabilities {
    /// When `true`, the SSE stream includes `thinking.delta` events for extended-thinking
    /// content and `thinking.redacted` for a block the provider withheld. Default `false` so
    /// chat-transcript clients (Telegram bridges, etc.) don't surface reasoning inline.
    pub(crate) supports_reasoning_stream: bool,
    /// When `false`, a mid-turn permission request is denied immediately with a notice instead of
    /// waiting on the feed for an answer for up to 30 minutes.
    ///
    /// Streaming mode otherwise assumes the consumer can answer a prompt, which is wrong for a
    /// service-to-service client: it wants streaming for liveness on a long turn and has no
    /// interface to put an approval in front of, so a session with approvals on stalls for the
    /// whole approval timeout per gated call and then denies anyway. That reads as a hang rather
    /// than a misconfiguration. Setting this `false` gets blocking mode's behavior (immediate deny
    /// plus an explanatory notice), which is the same outcome without the stall and legible in
    /// the response rather than only in the timing.
    ///
    /// Defaults to `true`, so a client that declares nothing and an imported `capabilities_json`
    /// that omits the flag both park rather than refuse without asking.
    pub(crate) supports_permission_prompts: bool,
    /// When `true`, a prompt raised in a turn no request holds parks whether or not anyone is
    /// attending, and closes only on an answer, the turn's cancellation or its expiry: the
    /// session's client comes and goes and answers what it finds parked on return. A held turn
    /// keeps the grace rule, since absence stops it anyway.
    ///
    /// Defaults to `false`: a session nobody declared this for refuses a gated call with nobody
    /// attending rather than holding the session for the prompt's lifetime.
    pub(crate) answers_prompts_on_return: bool,
    /// When `true`, an MCP server's elicitation parks as an `elicitation.requested` event for an
    /// attending client to answer, under the attendance rule approvals follow; when `false` it
    /// is declined with a notice. Defaults to `false`: a bridge that answers approvals has no
    /// form to render, and a prompt nobody renders holds the call for its lifetime.
    #[serde(default)]
    pub(crate) supports_elicitation: bool,
}

/// The capabilities of a client that declared none, as the runtime reads a session with no record
/// of them: what the schema states as each field's default.
impl Default for SessionCapabilities {
    fn default() -> Self {
        meka_runtime::process::recorded_answers(None).into()
    }
}

impl From<ClientAnswers> for SessionCapabilities {
    fn from(answers: ClientAnswers) -> Self {
        Self {
            supports_reasoning_stream: answers.shows_reasoning,
            supports_permission_prompts: answers.approvals,
            answers_prompts_on_return: answers.on_return,
            supports_elicitation: answers.elicitations,
        }
    }
}

/// How a session that could not be opened or read reaches the caller.
///
/// A [`meka_base::error::MekaError`] inside answers as its own kind says, through
/// [`ProblemDetail::for_error`], the one mapping every refusal takes. A builder's refusal is the
/// caller's to act on and names what to do about it: a session pinned to a profile that has since
/// left `config.toml`, a profile whose account has no stored credential, a session another one
/// spawned, which only its parent can drive. `relay_provider_errors` is `false` because a builder
/// sends no request, so no upstream has spoken.
///
/// A `MekaError` of the [`ErrorKind::Internal`] kind, or an error that is no `MekaError`, is a
/// server fault: it answers "internal server error; consult server logs", with `context` and the
/// error in the log. [`meka_base::error::MekaError::Installation`] is one, Meka's own sentence but
/// naming the operator's `ca_cert_file`, proxy or `base_url`, which no caller can act on and none
/// should read.
///
/// Shared by every route that opens a session, so each answers a builder refusal the same way.
/// The twin of ACP's `build_failure_error`.
pub(crate) fn agent_build_problem(
    id: Uuid,
    context: &str,
    error: impl Into<anyhow::Error>,
) -> ProblemDetail {
    use meka_base::error::MekaError;
    // Builders answer in `anyhow` and the profile resolver in `MekaError`; both downcast the same
    // way once wrapped, so one discriminator serves every door.
    let error: anyhow::Error = error.into();
    let problem = match error.downcast_ref::<MekaError>() {
        Some(refusal) if refusal.kind() != ErrorKind::Internal => {
            ProblemDetail::for_error(refusal, false)
        }
        _ => ProblemDetail::internal_sanitized(context, error),
    };
    problem.with("session_id", id.to_string())
}

/// `deny_unknown_fields` rejects typos like `permision: "read"` with 422 instead of silently
/// falling back to defaults.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateSessionRequest {
    /// Absolute path. Defaults to the server process's `current_dir` if omitted.
    #[schema(value_type = Option<String>)]
    pub(crate) working_directory: Option<std::path::PathBuf>,
    /// Permission level the session starts in. Defaults to the server's configured default
    /// from `[permissions].default` (typically `read`). Must be in the enabled set.
    pub(crate) permission: Option<String>,
    /// Whether a call above the level is submitted for approval rather than refused. Defaults to
    /// the server's `[permissions].approvals`.
    pub(crate) approvals: Option<bool>,
    /// Profile the session runs on, and keeps for the rest of its life unless a later PATCH moves
    /// it. Defaults to the server's own default profile. Must name a profile in `config.toml`;
    /// `GET /v1/profiles` lists them.
    pub(crate) profile: Option<String>,
    /// Project the session opens on, which decides the memory tier its writes land in and the
    /// tiers it sees. Absent or empty, the session is on none. Must name a project the store has;
    /// `GET /v1/projects` lists them and `POST /v1/projects` adds one.
    pub(crate) project: Option<String>,
    /// Per-session capability flags. See the HTTP API docs § "Capabilities".
    #[serde(default)]
    pub(crate) capabilities: CapabilitiesBody,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CapabilitiesBody {
    /// When `true`, the SSE stream includes `thinking.delta` events for extended-thinking
    /// content. Default `false`: chat-transcript clients (Telegram bridges) don't want
    /// reasoning inline.
    #[serde(default)]
    pub(crate) supports_reasoning_stream: bool,
    /// When `false`, mid-turn permission requests are denied immediately with a notice instead of
    /// parking on the SSE channel. Streaming clients with no approval interface set this. Default
    /// `true`, so a client that says nothing keeps the chance to approve.
    #[serde(default = "default_true")]
    pub(crate) supports_permission_prompts: bool,
    /// When `true`, a prompt raised in a turn no request holds waits for this session's client to
    /// come back and answer it, instead of being refused with nobody attending or canceled when
    /// the last attending reader leaves. Default `false`.
    #[serde(default)]
    pub(crate) answers_prompts_on_return: bool,
    /// When `true`, an MCP server's elicitation parks as an `elicitation.requested` event for an
    /// attending client to answer at the responses route, as an approval does; when `false` it
    /// is declined with a notice. Default `false`.
    #[serde(default)]
    pub(crate) supports_elicitation: bool,
}

/// `#[serde(default)]` on a `bool` yields `false`; this is for the fields that default to `true`.
fn default_true() -> bool {
    true
}

impl Default for CapabilitiesBody {
    fn default() -> Self {
        Self {
            supports_reasoning_stream: false,
            supports_permission_prompts: true,
            answers_prompts_on_return: false,
            supports_elicitation: false,
        }
    }
}

impl From<CapabilitiesBody> for SessionCapabilities {
    fn from(body: CapabilitiesBody) -> Self {
        Self {
            supports_reasoning_stream: body.supports_reasoning_stream,
            supports_permission_prompts: body.supports_permission_prompts,
            answers_prompts_on_return: body.answers_prompts_on_return,
            supports_elicitation: body.supports_elicitation,
        }
    }
}

/// A session as this server answers for it: the row every host prints, under the facts only the
/// process holding the session can add.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct SessionResponse {
    /// The session's own fields, the same object `meka session show --format json` prints. A
    /// session loaded here reports the permission, approvals and working directory it runs with
    /// now.
    #[serde(flatten)]
    pub(crate) session: SessionView,
    /// Per-session capability flags declared at create time, echoed back so clients can confirm
    /// the settings their session actually ended up with.
    pub(crate) capabilities: SessionCapabilities,
    /// Whether a turn is running on this session right now.
    ///
    /// Exists so a client whose SSE stream dropped mid-turn can tell "my turn is still running"
    /// from "my turn died" without submitting a speculative turn and reading the 409. A dropped
    /// request does not stop the turn at once: a held turn runs on until nobody has watched it
    /// for `[serve] stream_reattach_grace`, and a detached one to its end; resubmitting would
    /// duplicate a reply the user is about to receive anyway.
    ///
    /// `false` for a session that is not loaded, since one is let go only while idle, and `true`
    /// for a sub-agent at work under its parent here. A session another process runs (a screen
    /// open on it) reads as idle: this server does not ask that process.
    pub(crate) turn_in_flight: bool,
    /// Inbox items waiting to be appended. Reported for a loaded session only, since it is what a
    /// client asks a session it is driving; a listing does not pay a query per row for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) inbox_pending: Option<u64>,
    /// Requests parked on this session, approvals and elicitations, waiting for a person's answer
    /// at `POST /v1/sessions/{id}/responses/{request_id}`. Reported for a session loaded here, on
    /// the listing too, since the count costs no query; it is what lets a session list say
    /// "waiting on a person" without a feed per row. The prompts themselves are on the feed, which
    /// replays every one still parked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) requests_pending: Option<u64>,
    /// The open checklist: every item the agent has committed to and not yet disposed of. Reported
    /// for a session this process holds, whose cell is the live list; a dormant session's list is
    /// in its conversation, which a record does not replay. `checklist.updated` on the feed
    /// carries the same list on every change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) checklist: Option<Vec<meka_base::checklist::ChecklistItem>>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct ListSessionsQuery {
    /// Search: only the sessions whose conversations hold these words, best first, each with the
    /// line they were found on. What was said is searched, not what tools were called with or
    /// returned; a session whose title holds every word comes first. Blank is no search.
    #[serde(default)]
    pub(crate) q: Option<String>,
    /// How many sessions at most: 50 by default, clamped to 1..200; with `q`, 20 by default,
    /// clamped to 1..100.
    #[serde(default)]
    pub(crate) limit: Option<u32>,
    #[serde(default)]
    pub(crate) cursor: Option<String>,
    /// Include sub-agent sessions. Default `false`, which lists only root conversations.
    ///
    /// Off by default because a dispatcher that spawns freely would otherwise bury its own
    /// sessions under the sub-agents it started, and a client paging through the list wants the
    /// conversations it created. Turn it on to audit what was spawned; `parent_id` on each row is
    /// what reconnects a sub-agent to the session that dispatched it.
    #[serde(default)]
    pub(crate) include_children: Option<bool>,
    /// Only list sessions whose working directory is this one, compared in the canonical spelling
    /// every session records.
    #[serde(default)]
    pub(crate) working_directory: Option<String>,
    /// Only sessions on this project; an empty value, the sessions on none.
    #[serde(default)]
    pub(crate) project: Option<String>,
    /// Only the sub-agents this session spawned, its direct children. A tree view expands one
    /// node with one call and recurses for depth. Names sub-agents by definition, so
    /// `include_children` is moot beside it; a session with none, or an id no session has, is an
    /// empty page, as every listing filter answers.
    #[serde(default)]
    pub(crate) parent: Option<Uuid>,
    /// Only the sessions on this profile.
    #[serde(default)]
    pub(crate) profile: Option<String>,
    /// Only pinned sessions (`true`) or only unpinned ones (`false`).
    #[serde(default)]
    pub(crate) pinned: Option<bool>,
    /// Only the sessions changed after this RFC 3339 instant, by the `updated_at` the record
    /// shows: a turn or a change to what the session runs as, never a title or a pin.
    #[serde(default)]
    pub(crate) updated_since: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ListSessionsResponse {
    pub(crate) sessions: Vec<ListedSession>,
    /// Present when more sessions remain: the `cursor` of the next page. A search answers its best
    /// `limit` and has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_cursor: Option<String>,
}

/// A session as the listing answers with it: the record, and with `q` the words it was found by.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ListedSession {
    #[serde(flatten)]
    pub(crate) session: SessionResponse,
    /// The line of the best-matching message that holds a query term, whitespace collapsed and
    /// cut short, marked `(summary)` when taken from a compaction summary. Omitted outside a
    /// search and for a session found by its title alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) excerpt: Option<String>,
    /// The position of the message the excerpt was taken from, for opening the history there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) excerpt_position: Option<i64>,
}

/// The directory a session works in when nothing names one: the server process's own, refused when
/// its path is not valid Unicode as any working directory's is. One definition, so what `GET
/// /v1/info` states is what a creation takes.
pub(crate) fn default_working_directory() -> std::io::Result<std::path::PathBuf> {
    let directory = std::env::current_dir()?;
    if !meka_base::workspace::is_unicode(&directory) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "its path is not valid Unicode",
        ));
    }
    Ok(directory)
}

/// The 500 for a session created with no directory on a server whose own cannot be named.
pub(crate) fn no_default_directory(error: std::io::Error) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::Internal,
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("server cannot resolve a default working directory: {error}"),
    )
}

/// The level a creation asks for, `default` when it names none, refused as a 422 when it names
/// no level.
pub(crate) fn requested_level(
    value: Option<&str>,
    default: Permission,
) -> Result<Permission, ProblemDetail> {
    match value {
        Some(value) => value.parse().map_err(|error| {
            ProblemDetail::new(
                ErrorKind::InvalidBody,
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("invalid `permission` value: {error}"),
            )
        }),
        None => Ok(default),
    }
}

/// A caller's `cwd` through the one acceptor, refused as a 422 like every other field of the body.
pub(crate) fn accepted_cwd(path: &std::path::Path) -> Result<std::path::PathBuf, ProblemDetail> {
    // A cwd refusal carries no provider text, so the relay flag has nothing to decide.
    meka_base::workspace::accept_cwd(path).map_err(|error| ProblemDetail::for_error(&error, false))
}

/// Body for `POST /v1/sessions/{id}/fork`. Every field is optional; omitted means "inherit from
/// the session being forked".
///
/// Only `cwd` is offered, mirroring ACP's `session/fork` request, which likewise carries a
/// workspace but no permission or capability fields. Both of those are inherited and remain
/// changeable afterwards via `PATCH /v1/sessions/{id}`.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForkSessionBody {
    /// Absolute path for the forked session. Absent → inherit the source's.
    #[schema(value_type = Option<String>)]
    pub(crate) working_directory: Option<std::path::PathBuf>,
    /// Branch before this turn: the copy holds the conversation as it stood before it, as a
    /// rewind of the copy to it would leave it. Absent → the whole conversation.
    #[serde(default)]
    pub(crate) turn_id: Option<Uuid>,
}

/// The body of `POST /v1/sessions/{id}/fork`, refused as a 422 when it is not one.
pub(crate) fn fork_body(raw_body: &[u8]) -> Result<ForkSessionBody, ProblemDetail> {
    // An empty body is the common case (`inherit everything`), and axum hands it to us as zero
    // bytes, which is not valid JSON.
    if raw_body.is_empty() {
        Ok(ForkSessionBody::default())
    } else {
        serde_json::from_slice(raw_body)
            .map_err(|error| ProblemDetail::invalid_body("session fork", error))
    }
}

/// How many sessions a page of the listing holds for `limit`.
pub(crate) fn listing_limit(limit: Option<u32>) -> u32 {
    // At least one: a zero-row page came back with no cursor, which reads as "no sessions" to a
    // paging client on a store full of them.
    limit.unwrap_or(50).clamp(1, 200)
}

/// How many sessions a search answers at most for `limit`.
pub(crate) fn search_limit(limit: Option<u32>) -> usize {
    limit.unwrap_or(20).clamp(1, 100) as usize
}

/// The 422 for a search sent with a cursor.
pub(crate) fn search_takes_no_cursor() -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::InvalidBody,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a search answers its best `limit` and has no next page, so it takes no `cursor`",
    )
}

/// The 409 for a move of the profile or the project of a session another process is running.
pub(crate) fn repin_held_elsewhere(id: Uuid) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::SessionLocked,
        StatusCode::CONFLICT,
        "another Meka process is running this session, so its profile or project cannot be \
         changed from here",
    )
    .with("session_id", id.to_string())
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchSessionRequest {
    /// New permission level (`none` / `read` / `workspace` / `unrestricted`). Must be in the
    /// server's enabled set. Absent → keep current.
    #[serde(default)]
    pub(crate) permission: Option<String>,
    /// Whether calls above the level are submitted for approval. Absent → keep current.
    #[serde(default)]
    pub(crate) approvals: Option<bool>,
    /// New working directory. Must be absolute. Absent → keep current.
    #[serde(default)]
    #[schema(value_type = Option<String>)]
    pub(crate) working_directory: Option<std::path::PathBuf>,
    /// Profile to move the session onto. Must name a profile in `config.toml`. Absent → keep
    /// current.
    ///
    /// Switching mid-conversation is allowed and is the client's call. Thinking blocks are tagged
    /// with the profile that produced them and are not replayed to a different one, so the
    /// reasoning recorded so far stops being visible to the model from the next turn onward. A
    /// profile with `vision = false` refuses the next turn while the session holds an image.
    #[serde(default)]
    pub(crate) profile: Option<String>,
    /// Project to move the session onto, which decides the memory tier its writes land in and the
    /// tiers it sees. Must name a project the store has; empty takes the session off its
    /// project. Absent → keep current. The next turn's context restates the memories the session
    /// now sees.
    #[serde(default)]
    pub(crate) project: Option<String>,
    /// The session's title, as every listing shows it. Empty clears it, so the session is labeled
    /// by its first words again. Absent → keep current. Does not move `updated_at`.
    #[serde(default)]
    pub(crate) title: Option<String>,
    /// Pin or unpin the session. A pinned session is listed first, newest pin on top. Absent →
    /// keep current. Does not move `updated_at`.
    #[serde(default)]
    pub(crate) pinned: Option<bool>,
}

/// What a `PATCH` naming the working directory, the profile or the project is refused while a turn
/// runs.
pub(crate) const CHANGE_WHEN_IDLE: &str =
    "change the session's working directory, profile or project";

/// The 409 a mutating session operation gets when it races a turn, from the one mapping every
/// refusal goes through. `doing` names what was refused; the variant carries no id, so it is
/// attached here. `relay_provider_errors` is `false` because there is no upstream body to decide
/// about.
pub(crate) fn turn_in_flight_conflict(id: Uuid, doing: &'static str) -> ProblemDetail {
    ProblemDetail::for_error(&meka_base::error::MekaError::TurnInFlight { doing }, false)
        .with("session_id", id.to_string())
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ToolsResponse {
    pub(crate) tools: Vec<ToolView>,
}

/// The 409 for the tools of a session that is not loaded: a catalog needs a live registry.
pub(crate) fn tools_need_a_loaded_session(id: uuid::Uuid) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::SessionNotLoaded,
        StatusCode::CONFLICT,
        "session is not loaded; submit a turn to load it",
    )
    .with("session_id", id.to_string())
}

#[cfg(test)]
mod tests;
