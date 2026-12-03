//! `POST /v1/sessions/{id}/responses/{request_id}`: a person's answer to a prompt the session has
//! open, given on the session's client's behalf: it attends nothing, so no prompt's grace or limit
//! moves for it.

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
};
use meka_base::{error::MekaError, ports::ElicitationResponse};
use meka_runtime::{
    event::{Answer, ApprovalAnswer, Event, PromptKind},
    observer::Observer,
};
use serde::Deserialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    errors::{ErrorKind, ProblemDetail},
    frames::prompt_of,
    scope,
    sessions::agent_build_problem,
    state::ServeState,
};

#[utoipa::path(
    post,
    path = "/v1/sessions/{id}/responses/{request_id}",
    tag = "turn",
    params(
        ("id" = Uuid, Path, description = "Session UUID"),
        ("request_id" = String, Path, description = "Pending request id emitted by the matching `approval.requested` or `elicitation.requested` SSE event."),
    ),
    request_body = ResponseBody,
    responses(
        (status = 204, description = "Resolved; the parked turn continues"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "Session or request not found / already resolved", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid body, an answer of the other prompt's kind, `content` on anything but `accept`, an `accept` without `content` on a form or with it on a URL, or the id names a sub-agent's conversation (`/errors/session-not-drivable`), which no payload makes acceptable", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
pub(crate) async fn respond(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    Path((session_id, request_id)): Path<(Uuid, String)>,
    raw_body: Bytes,
) -> Result<StatusCode, ProblemDetail> {
    let body: ResponseBody = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("response", error))?;
    let catalog = state.runtime.catalog();
    let read_refused = |error| agent_build_problem(session_id, "failed to read session", error);
    // Read first, so a session nobody has is not found as a session.
    catalog.show(session_id).await.map_err(read_refused)?;
    // A sub-agent's questions are its root's, answered there.
    if let Some(terms) = catalog
        .spawn_terms(session_id)
        .await
        .map_err(read_refused)?
    {
        return Err(subagent_has_no_prompts(session_id, terms.parent));
    }
    let not_found = || request_not_found(session_id, &request_id);
    // A prompt is open only on a session resident here, and nothing is opened to look for one.
    let (Some(prompt), Some(handle)) = (prompt_of(&request_id), state.runtime.resident(session_id))
    else {
        return Err(not_found());
    };
    // Attached to read what is open, and only to watch: the answer is the client's, given by
    // request, which attends nothing.
    let mut reading = handle
        .attach(Observer {
            holds_no_turn: true,
            ..Observer::default()
        })
        .await
        .map_err(|error| {
            tracing::debug!("an answer to session {session_id}'s prompt could not attach: {error}");
            not_found()
        })?;
    let kind = match reading.next().await.map(|published| published.event) {
        Some(event) => match &*event {
            Event::Attached(snapshot) => snapshot
                .prompts
                .iter()
                .find(|open| open.id == prompt)
                .map(|open| match &open.kind {
                    PromptKind::Approval { .. } => PendingKind::Permission,
                    PromptKind::Elicitation { kind, .. } => PendingKind::Elicitation {
                        form: matches!(kind, meka_base::ports::ElicitationKind::Form { .. }),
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
    drop(reading);
    match handle.answer_for_the_client(prompt, answer).await {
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

/// Which prompt a parked request is, so the responses door can hold an answer to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingKind {
    Permission,
    /// Whether the elicitation asks for a form rather than a URL.
    Elicitation {
        form: bool,
    },
}

/// Outcome carried by `POST /responses/{request_id}` for permission resolution. `*_always` also
/// records a sticky decision for the tool once the waiting turn has taken the answer.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PermissionResolution {
    Allow,
    AllowAlways,
    Deny,
    DenyAlways,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResponseBody {
    pub(crate) outcome: ResponseOutcome,
    /// What the form was filled with, on an `accept`: an object of the fields the schema named.
    #[serde(default)]
    pub(crate) content: Option<serde_json::Value>,
}

/// The answers a parked prompt takes: the four an approval takes, and the three an elicitation
/// takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) enum ResponseOutcome {
    Allow,
    Deny,
    AllowAlways,
    DenyAlways,
    Accept,
    Decline,
    Cancel,
}

impl ResponseOutcome {
    /// Every answer, in the order a refusal and the schema list them.
    pub(crate) const ALL: [ResponseOutcome; 7] = [
        Self::Allow,
        Self::Deny,
        Self::AllowAlways,
        Self::DenyAlways,
        Self::Accept,
        Self::Decline,
        Self::Cancel,
    ];

    /// The answer's one spelling in a request body.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::AllowAlways => "allow_always",
            Self::DenyAlways => "deny_always",
            Self::Accept => "accept",
            Self::Decline => "decline",
            Self::Cancel => "cancel",
        }
    }
}

impl std::fmt::Display for ResponseOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl std::str::FromStr for ResponseOutcome {
    type Err = String;

    /// Refuses with the names that would have been accepted.
    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|outcome| outcome.name() == value)
            .ok_or_else(|| {
                format!(
                    "'{value}' is not an outcome. Supported: {}",
                    Self::ALL.map(Self::name).join(", ")
                )
            })
    }
}

impl TryFrom<String> for ResponseOutcome {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        value.parse()
    }
}

/// The schema of an answer: a string, one of the spellings [`ResponseOutcome::name`] gives.
impl utoipa::PartialSchema for ResponseOutcome {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::schema::ObjectBuilder::new()
            .schema_type(utoipa::openapi::schema::Type::String)
            .description(Some(
                "The answers a parked prompt takes: the four an approval takes, and the three an \
                 elicitation takes.",
            ))
            .enum_values(Some(Self::ALL.map(Self::name)))
            .into()
    }
}

impl ToSchema for ResponseOutcome {}

/// What a request answers a pending prompt with.
pub(crate) enum Given {
    Approval(PermissionResolution),
    Elicitation(ElicitationResponse),
}

/// What `body` answers request `request_id` of session `session_id` with, a prompt of `kind`; or
/// the 422 that says why it answers no prompt of that kind.
pub(crate) fn given(
    kind: PendingKind,
    body: ResponseBody,
    session_id: Uuid,
    request_id: &str,
) -> Result<Given, ProblemDetail> {
    let mismatch = |sentence: &str| {
        ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("request '{request_id}' {sentence}"),
        )
        .with("session_id", session_id.to_string())
        .with("request_id", request_id.to_string())
    };
    if body.content.is_some() && body.outcome != ResponseOutcome::Accept {
        return Err(mismatch(
            "takes `content` only on `accept`; drop it, or accept",
        ));
    }
    Ok(match (kind, body.outcome) {
        (PendingKind::Permission, ResponseOutcome::Allow) => {
            Given::Approval(PermissionResolution::Allow)
        }
        (PendingKind::Permission, ResponseOutcome::AllowAlways) => {
            Given::Approval(PermissionResolution::AllowAlways)
        }
        (PendingKind::Permission, ResponseOutcome::Deny) => {
            Given::Approval(PermissionResolution::Deny)
        }
        (PendingKind::Permission, ResponseOutcome::DenyAlways) => {
            Given::Approval(PermissionResolution::DenyAlways)
        }
        (PendingKind::Permission, _) => {
            return Err(mismatch(
                "is an approval; answer with allow, deny, allow_always or deny_always",
            ));
        }
        // A form's answer is its fields: an `accept` with none would reach the server as an
        // empty acceptance of a schema that asked for something.
        (PendingKind::Elicitation { form: true }, ResponseOutcome::Accept)
            if body.content.is_none() =>
        {
            return Err(mismatch(
                "is a form; `accept` carries `content`, the fields its schema names",
            ));
        }
        // A URL's answer is that the person opened it: what they gave went to the server's
        // page, and `content` here would be sent nowhere.
        (PendingKind::Elicitation { form: false }, ResponseOutcome::Accept)
            if body.content.is_some() =>
        {
            return Err(mismatch("is a URL to open; `accept` carries no `content`"));
        }
        (PendingKind::Elicitation { .. }, ResponseOutcome::Accept) => {
            Given::Elicitation(ElicitationResponse::Accept {
                content: body.content,
            })
        }
        (PendingKind::Elicitation { .. }, ResponseOutcome::Decline) => {
            Given::Elicitation(ElicitationResponse::Decline)
        }
        (PendingKind::Elicitation { .. }, ResponseOutcome::Cancel) => {
            Given::Elicitation(ElicitationResponse::Cancel)
        }
        (PendingKind::Elicitation { .. }, _) => {
            return Err(mismatch(
                "is an elicitation; answer with accept, decline or cancel",
            ));
        }
    })
}

/// The `session-not-drivable` refusal for session `session_id`, a sub-agent spawned by `parent`.
pub(crate) fn subagent_has_no_prompts(session_id: Uuid, parent: Option<Uuid>) -> ProblemDetail {
    let remedy = match parent {
        Some(parent) => {
            format!("; answer its prompts at `POST /v1/sessions/{parent}/responses/{{request_id}}`")
        }
        None => ", so it has no prompt of its own to answer".to_string(),
    };
    let detail = format!(
        "{}{remedy}",
        meka_runtime::catalog::SpawnTerms { parent }.describe(session_id)
    );
    ProblemDetail::new(
        ErrorKind::SessionNotDrivable,
        StatusCode::UNPROCESSABLE_ENTITY,
        detail,
    )
    .with("session_id", session_id.to_string())
}

pub(crate) fn request_not_found(session_id: Uuid, request_id: &str) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::RequestNotFound,
        StatusCode::NOT_FOUND,
        format!(
            "pending request '{request_id}' for session '{session_id}' is unknown or already resolved"
        ),
    )
    .with("session_id", session_id.to_string())
    .with("request_id", request_id.to_string())
}

#[cfg(test)]
mod tests;
