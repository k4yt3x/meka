//! `POST /v1/sessions/{id}/responses/{request_id}` on the runtime: a person's answer to a prompt
//! the session has open, given by a short attachment that answers it and nothing else.

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
};
use meka_base::{error::MekaError, frontend::APPROVAL_TIMEOUT};
use uuid::Uuid;

use super::{frames::prompt_of, state::ServeState};
use crate::{
    host::http::{
        errors::ProblemDetail,
        handlers::responses::{
            Given, ResponseBody, given, request_not_found, subagent_has_no_prompts,
        },
        http_frontend::{PendingKind, PermissionResolution},
        reattach::agent_build_problem,
        scope,
    },
    runtime::{
        event::{Answer, ApprovalAnswer, Event, PromptKind},
        observer::{ElicitationKinds, Observer},
    },
};

pub(crate) async fn respond(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    Path((session_id, request_id)): Path<(Uuid, String)>,
    raw_body: Bytes,
) -> Result<StatusCode, ProblemDetail> {
    let body: ResponseBody = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("response", error))?;
    let listed = state
        .runtime
        .catalog()
        .show(session_id)
        .await
        .map_err(|error| agent_build_problem(session_id, "failed to read session", error))?;
    // A sub-agent's questions are its root's, answered there.
    if let Some(parent) = listed.record.row.as_ref().and_then(|row| row.parent_id) {
        return Err(subagent_has_no_prompts(session_id, Some(parent)));
    }
    let not_found = || request_not_found(session_id, &request_id);
    // A prompt is open only on a session resident here, and nothing is opened to look for one.
    let (Some(prompt), Some(handle)) = (prompt_of(&request_id), state.runtime.resident(session_id))
    else {
        return Err(not_found());
    };
    let mut answerer = handle
        .attach(Observer {
            attends: Some(Some(APPROVAL_TIMEOUT)),
            elicits: Some(ElicitationKinds::BOTH),
            holds_no_turn: true,
            ..Observer::default()
        })
        .await
        .map_err(|error| {
            tracing::debug!("an answer to session {session_id}'s prompt could not attach: {error}");
            not_found()
        })?;
    let kind = match answerer.next().await.map(|published| published.event) {
        Some(event) => match &*event {
            Event::Attached(snapshot) => snapshot
                .prompts
                .iter()
                .find(|open| open.id == prompt)
                .map(|open| match &open.kind {
                    PromptKind::Approval { .. } => PendingKind::Permission,
                    PromptKind::Elicitation { kind, .. } => PendingKind::Elicitation {
                        form: matches!(kind, meka_base::frontend::ElicitationKind::Form { .. }),
                    },
                }),
            _ => None,
        },
        None => None,
    }
    .ok_or_else(not_found)?;
    let answer = match given(kind, body, session_id, &request_id)? {
        Given::Approval(resolution) => Answer::Approval(match resolution {
            PermissionResolution::Allow => ApprovalAnswer::Allow,
            PermissionResolution::AllowAlways => ApprovalAnswer::AllowForTheSession,
            PermissionResolution::Deny => ApprovalAnswer::Deny,
            PermissionResolution::DenyAlways => ApprovalAnswer::DenyForTheSession,
        }),
        Given::Elicitation(response) => Answer::Elicitation(response),
    };
    match handle.answer(answerer.id(), prompt, answer).await {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        // Answered first by someone else, expired, or its work stopped.
        Err(MekaError::PromptGone { .. } | MekaError::SessionClosed) => Err(not_found()),
        Err(error) => Err(agent_build_problem(
            session_id,
            "failed to answer the prompt",
            error,
        )),
    }
}
