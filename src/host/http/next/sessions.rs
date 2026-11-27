//! A session's creation and its record on the runtime: `POST /v1/sessions` and
//! `GET /v1/sessions/{id}`.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
};
use meka_base::error::{ErrorKind, MekaError};
use uuid::Uuid;

use super::{frames::session_response, state::ServeState};
use crate::{
    host::http::{
        errors::ProblemDetail,
        handlers::sessions::{
            CreateSessionRequest, SessionResponse, accepted_cwd, default_working_directory,
            no_default_directory, requested_level,
        },
        http_frontend::SessionCapabilities,
        reattach::agent_build_problem,
        scope,
    },
    runtime::{
        process::{NewSession, WriteRow},
        prompt::ClientAnswers,
    },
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
