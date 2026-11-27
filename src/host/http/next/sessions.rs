//! A session on the runtime: its creation and its record (`POST /v1/sessions`,
//! `GET /v1/sessions/{id}`), the listing and its search, a change of its settings, its deletion, a
//! copy of it, and the tools it may call.

use std::num::NonZeroU32;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use meka_base::error::{ErrorKind, MekaError};
use uuid::Uuid;

use super::{
    conversation::{edit_refused, unless_changed},
    frames::session_response,
    messages::refusal,
    state::ServeState,
};
use crate::{
    host::http::{
        errors::ProblemDetail,
        handlers::{
            sessions::{
                CHANGE_WHEN_IDLE, CreateSessionRequest, ListSessionsQuery, ListSessionsResponse,
                ListedSession, PatchSessionRequest, SessionResponse, accepted_cwd,
                default_working_directory, fork_body, listing_limit, no_default_directory,
                repin_held_elsewhere, requested_level, search_limit, search_takes_no_cursor,
                turn_in_flight_conflict,
            },
            stores::{ToolsResponse, tools_need_a_loaded_session},
        },
        http_frontend::SessionCapabilities,
        reattach::agent_build_problem,
        scope,
    },
    runtime::{
        assembly::spawned_refusal,
        catalog::{Listed, Page, SessionCursor, SessionFilter},
        edits::Fork,
        handle::SettingChange,
        process::{NewSession, WriteRow},
        prompt::ClientAnswers,
    },
    view::ToolView,
};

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
    // without its being opened.
    state
        .runtime
        .catalog()
        .set_all(id, changes)
        .await
        .map_err(|error| match error {
            MekaError::TurnInFlight { .. } => turn_in_flight_conflict(id, CHANGE_WHEN_IDLE),
            MekaError::SessionLocked(_) if !opens => repin_held_elsewhere(id),
            error => agent_build_problem(id, "failed to change the session", error),
        })?;
    if opens {
        state
            .runtime
            .session(id)
            .status()
            .await
            .map_err(|error| agent_build_problem(id, "failed to open the session", error))?;
    }
    shown(&state, id).await.map(Json)
}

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
    let copy = match catalog.fork(id, fork).await {
        Ok(copy) => copy,
        Err(error @ MekaError::TurnInFlight { .. }) => {
            return Err(busy_or_held(&state, id, error, || {
                ProblemDetail::for_error(&MekaError::SessionLocked(id), false)
            })
            .await);
        }
        Err(error) => return Err(edit_refused(id, "failed to fork session", error)),
    };
    let copy = copy.id().ok_or_else(|| {
        ProblemDetail::internal_sanitized("failed to fork session", "the copy has no row")
    })?;
    // A root's copy is opened before it is answered, so that its record is a held session's, its
    // checklist among it. A sub-agent's copy is a sub-agent's, which only a parent opens.
    let answered = async {
        if spawned.is_none() {
            state
                .runtime
                .session(copy)
                .status()
                .await
                .map_err(|error| {
                    agent_build_problem(copy, "failed to open the forked session", error)
                })?;
        }
        shown(&state, copy).await
    }
    .await;
    let response = match answered {
        Ok(response) => response,
        Err(problem) => {
            // Not left under an id the caller was never told.
            if let Err(failed) = catalog.delete(copy).await {
                tracing::warn!("failed to roll back fork {copy} after it was refused: {failed}");
            }
            return Err(problem);
        }
    };
    tracing::info!(
        "session forked: source={id} id={copy} token={token}",
        token = principal.token_id,
    );
    Ok((StatusCode::CREATED, Json(response)))
}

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
