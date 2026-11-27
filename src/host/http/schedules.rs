//! Schedules and background tasks: `/v1/schedules` and `/v1/tasks`, each one call on the
//! runtime's door for them, its refusals in these routes' words.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::Utc;
use meka_base::{
    error::MekaError,
    schedule::{GatePredicate, GateProbe, Timing, Withheld},
    task::{Canceled, TaskStatus},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    host::http::{
        errors::{ErrorKind, ProblemDetail},
        installation::refusal,
        scope,
        state::ServeState,
    },
    runtime::{schedules::NewSchedule, tree::TaskFilter},
    view::{BackgroundTaskView, ScheduleView},
};

#[utoipa::path(
    get,
    path = "/v1/schedules",
    operation_id = "list_all",
    tag = "schedule",
    params(ListSchedulesQuery),
    responses(
        (status = 200, description = "Schedules: every session's, or one session's with `session`", body = SchedulesResponse),
        (status = 400, description = "`session` is not a UUID (`/errors/invalid-body`)", body = ProblemDetail),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["schedule:r"]))
)]
pub(crate) async fn list(
    State(state): State<ServeState>,
    scope::Scoped { principal, .. }: scope::Scoped<scope::ScheduleRead>,
    Query(query): Query<ListSchedulesQuery>,
) -> Result<Json<SchedulesResponse>, ProblemDetail> {
    let reveal_command = principal.has_scope("sessions:r");
    let listed = state
        .runtime
        .schedules()
        .list(query.session)
        .await
        .map_err(refusal(&state, "failed to list schedules"))?;
    let schedules = listed
        .into_iter()
        .map(|listed| {
            let withheld = match listed.withheld {
                Withheld::Yes(reason) => Some(reason),
                Withheld::No | Withheld::Undetermined => None,
            };
            ScheduleView::new(
                &listed.schedule,
                reveal_command,
                withheld_for_scope(withheld, reveal_command),
            )
        })
        .collect();
    Ok(Json(SchedulesResponse { schedules }))
}

/// `POST /v1/schedules`: plant a schedule on a session.
#[utoipa::path(
    post,
    path = "/v1/schedules",
    tag = "schedule",
    request_body = CreateScheduleRequest,
    responses(
        (status = 201, description = "Schedule created", body = ScheduleView),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope, or a session that cannot do unattended work", body = ProblemDetail),
        (status = 404, description = "Session not found, or scheduling is disabled on this server (`[schedule] enabled = false`), so there is nowhere for a schedule to go", body = ProblemDetail),
        (status = 413, description = "Request body exceeds `[serve] max_body_bytes`", body = ProblemDetail),
        (status = 422, description = "Invalid timing, or the session's schedule limit is reached, or the id names a sub-agent's conversation, which nothing outside its parent can fire a schedule on (`/errors/session-not-drivable`)", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["schedule:w"]))
)]
pub(crate) async fn create(
    State(state): State<ServeState>,
    scope::Scoped { principal, .. }: scope::Scoped<scope::ScheduleWrite>,
    raw_body: Bytes,
) -> Result<(StatusCode, Json<ScheduleView>), ProblemDetail> {
    let body: CreateScheduleRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("schedule", error))?;
    let id = body.session_id;
    let timing = parse_timing(&body, state.clock.now())?;
    let gate = match &body.gate {
        None => None,
        Some(requested) => {
            gate_needs_sessions_write(&principal, id)?;
            Some(requested.parse()?)
        }
    };
    let new = NewSchedule {
        session: id,
        prompt: body.prompt,
        timing,
        gate,
    };
    let relay = state.config.relay_provider_errors;
    let schedule = state
        .runtime
        .schedules()
        .create(new)
        .await
        .map_err(|error| match error {
            MekaError::SchedulingDisabled => scheduling_disabled(),
            MekaError::EmptyPrompt => empty_prompt(),
            MekaError::UnattendedWorkRefused { level } => unattended_work_refused(id, level),
            MekaError::GateNotAuthorized {
                detail,
                the_level_lifts_it,
                still_connecting,
            } => gate_refused(id, the_level_lifts_it, detail, still_connecting),
            MekaError::ScheduleLimitReached { existing } => schedule_limit_reached(id, existing),
            error @ MekaError::SessionNotDrivable(_) => {
                ProblemDetail::for_error(&error, relay).with("session_id", id.to_string())
            }
            error if error.kind() == ErrorKind::Internal => {
                ProblemDetail::internal_sanitized("failed to create schedule", error)
                    .with("session_id", id.to_string())
            }
            error => ProblemDetail::for_error(&error, relay),
        })?;
    tracing::info!(
        "created schedule {schedule_id} on session {id} via HTTP, next fire {next_fire}",
        schedule_id = schedule.id,
        next_fire = schedule.next_fire_at.to_rfc3339()
    );
    // The caller just supplied this command, so echoing it back discloses nothing new; the door
    // refused one that could not fire.
    Ok((
        StatusCode::CREATED,
        Json(ScheduleView::new(&schedule, true, None)),
    ))
}

/// `DELETE /v1/schedules/{schedule_id}`: cancel a schedule.
///
/// Keyed on the schedule id alone, as the collection names every schedule.
///
/// Takes the full id and 404s when nothing matches: a client holds the id whole from the listing,
/// and answering 204 to an id that matched nothing would report a still-firing schedule as
/// canceled. A gated schedule kept alive that way goes on running a shell command unattended.
#[utoipa::path(
    delete,
    path = "/v1/schedules/{schedule_id}",
    tag = "schedule",
    params(("schedule_id" = String, Path, description = "Schedule id")),
    responses(
        (status = 204, description = "Schedule canceled"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No schedule has that id", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["schedule:w"]))
)]
pub(crate) async fn cancel(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::ScheduleWrite>,
    Path(schedule_id): Path<String>,
) -> Result<StatusCode, ProblemDetail> {
    // The door resolves a prefix, and this route takes the id whole, as the listing hands it out:
    // a 204 for a prefix would report a schedule canceled that the caller never named.
    if !is_whole_id(&schedule_id) {
        return Err(no_schedule(schedule_id));
    }
    match state.runtime.schedules().cancel(&schedule_id, None).await {
        Ok(_) => {}
        Err(MekaError::ScheduleNotFound { .. }) => return Err(no_schedule(schedule_id)),
        Err(error) if error.kind() == ErrorKind::Internal => {
            return Err(
                ProblemDetail::internal_sanitized("failed to cancel schedule", error)
                    .with("schedule_id", schedule_id),
            );
        }
        Err(error) => {
            return Err(ProblemDetail::for_error(
                &error,
                state.config.relay_provider_errors,
            ));
        }
    }
    tracing::info!("canceled schedule {schedule_id} via HTTP");
    Ok(StatusCode::NO_CONTENT)
}

/// Whether `id` is written whole, as this API hands out every schedule's id and every login's: a
/// UUID in its hyphenated lowercase form.
pub(crate) fn is_whole_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
}

/// `GET /v1/tasks`: the background tasks, newest first.
#[utoipa::path(
    get,
    path = "/v1/tasks",
    operation_id = "list_all_tasks",
    tag = "tasks",
    params(TasksQuery),
    responses(
        (status = 200, description = "Background tasks: every session's, or one session's with `session`", body = BackgroundTasksResponse),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 422, description = "`status` is not a task status", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:r"]))
)]
pub(crate) async fn list_tasks(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Query(query): Query<TasksQuery>,
) -> Result<Json<BackgroundTasksResponse>, ProblemDetail> {
    let filter = TaskFilter {
        session: query.session,
        status: query.status()?,
    };
    let tasks = state
        .runtime
        .tasks()
        .list(filter)
        .await
        .map_err(refusal(&state, "failed to list background tasks"))?;
    Ok(Json(BackgroundTasksResponse {
        tasks: tasks.into_iter().map(BackgroundTaskView::from).collect(),
    }))
}

/// `DELETE /v1/tasks/{task_id}`: stop a running background task.
#[utoipa::path(
    delete,
    path = "/v1/tasks/{task_id}",
    tag = "tasks",
    params(("task_id" = String, Path, description = "Background task id")),
    responses(
        (status = 204, description = "Task canceled, or already terminal"),
        (status = 401, description = "Authorization missing or invalid", body = ProblemDetail),
        (status = 403, description = "Insufficient scope", body = ProblemDetail),
        (status = 404, description = "No task has that id", body = ProblemDetail),
        (status = 500, description = "Internal server error", body = ProblemDetail),
    ),
    security(("bearerAuth" = ["sessions:w"]))
)]
pub(crate) async fn cancel_task(
    State(state): State<ServeState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    Path(task_id): Path<String>,
) -> Result<StatusCode, ProblemDetail> {
    match state.runtime.tasks().cancel(&task_id).await {
        // Already ended: a success, with nothing done.
        Ok(Canceled::Finished(_)) => return Ok(StatusCode::NO_CONTENT),
        Ok(Canceled::Stopping(_)) => {}
        // `warn`: the one outcome that differs from what the 204 claims. The row says `canceled`,
        // but nothing in this process runs the task, so another process holding its session runs
        // it on until it hears of the cancel.
        Ok(Canceled::Recorded(_)) => tracing::warn!(
            "background task {task_id} had no live handle in this process; recorded as canceled, \
             but anything still running was not signaled"
        ),
        Err(MekaError::TaskNotFound { .. }) => return Err(no_task(&task_id)),
        Err(error) if error.kind() == ErrorKind::Internal => {
            return Err(ProblemDetail::internal_sanitized(
                "failed to cancel the background task",
                error,
            )
            .with("task_id", task_id));
        }
        Err(error) => {
            return Err(ProblemDetail::for_error(
                &error,
                state.config.relay_provider_errors,
            ));
        }
    }
    tracing::info!("canceled background task {task_id} via HTTP");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct SchedulesResponse {
    pub(crate) schedules: Vec<ScheduleView>,
}

/// `GET /v1/schedules`: every schedule in the database, across all sessions.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct ListSchedulesQuery {
    /// Only the schedules planted on this session. A session with none, or an id no session has,
    /// answers an empty list, as every listing filter does.
    #[serde(default)]
    pub(crate) session: Option<Uuid>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateScheduleRequest {
    /// The session the schedule fires in.
    pub(crate) session_id: Uuid,
    /// What the agent is asked to do when the schedule fires.
    pub(crate) prompt: String,
    /// One-shot time: an RFC 3339 instant, or a duration from now (`"20m"`, `"1h 30m"`).
    #[serde(default)]
    pub(crate) at: Option<String>,
    /// Recurring interval (`"30m"`, `"6h"`).
    #[serde(default)]
    pub(crate) every: Option<String>,
    /// 5-field cron pattern, read in `timezone`.
    #[serde(default)]
    pub(crate) cron: Option<String>,
    /// IANA time zone a `cron` pattern is read in; the host machine's when omitted. Refused beside
    /// `at` or `every`, which read none.
    #[serde(default)]
    pub(crate) timezone: Option<String>,
    /// Guard the schedule on a probe: a shell command, or a call to a read-only tool.
    ///
    /// The level required depends on which. A shell command runs unattended and with no sandbox,
    /// so it needs `unrestricted` and no level that promises a boundary can honestly authorize it.
    /// A tool probe needs only what the tool itself resolves to, which a gate requires to be
    /// `read`.
    #[serde(default)]
    pub(crate) gate: Option<CreateGate>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateGate {
    /// What to run: `{"command": "…"}` for a shell command, or `{"tool": "mcp__server__tool",
    /// "arguments": {…}}` for a tool call.
    pub(crate) check: serde_json::Value,
    /// When to fire: `"changed"` (the default), `"succeeded"`, `{"matches": "<regex>"}`, or
    /// `{"at": "<json pointer>", "is": "not_empty" | "empty" | "changed"}`.
    ///
    /// Untyped here because one parser answers for this field on every door
    /// ([`meka_base::schedule::GatePredicate::parse_request`]); a second, derived shape would
    /// drift from the tool schema and give different errors for the same mistake.
    #[serde(default)]
    pub(crate) when: Option<serde_json::Value>,
}

/// The withheld reason as far as this reader's scope allows.
///
/// The reason is not a neutral sentence. `GateRefusal::explain` embeds `probe.summary()`, which for
/// a tool gate *is* the tool name that `check` beside it is nulled to hide; the level refusals name
/// the session's permission, which is otherwise behind `sessions:r`; and a standing probe failure
/// carries the first line of the check's own output. Attaching it unconditionally therefore handed
/// a `schedule:r` token everything the field next to it withholds, and one MCP server failing to
/// connect turned a server-wide endpoint into a listing of every internal tool name on the box.
///
/// The bare fact survives at that scope, because it is why a client polls this at all, and it
/// discloses nothing `kind` does not already.
pub(crate) fn withheld_for_scope(reason: Option<String>, reveal_command: bool) -> Option<String> {
    match reveal_command {
        true => reason,
        false => reason.map(|_| {
            "this schedule cannot currently fire; the reason needs `sessions:r`".to_string()
        }),
    }
}

/// The 404 for a schedule asked for where `[schedule].enabled` is off.
///
/// `not-found`, as the disabled skill and memory stores answer: nothing is wrong with the
/// request, there is nowhere for the schedule to go, and a client reading `invalid-body` would
/// rewrite its payload forever.
pub(crate) fn scheduling_disabled() -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        "scheduling is disabled on this server (`[schedule] enabled = false`)",
    )
}

/// The 422 for a schedule whose prompt says nothing.
pub(crate) fn empty_prompt() -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::InvalidBody,
        StatusCode::UNPROCESSABLE_ENTITY,
        "`prompt` cannot be empty",
    )
}

/// The 403 for a schedule on session `id`, whose level `level` runs no tool.
pub(crate) fn unattended_work_refused(id: Uuid, level: impl std::fmt::Display) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::SessionPermission,
        StatusCode::FORBIDDEN,
        format!(
            "this session is at {level}, where no tool runs; raise it with \
             `PATCH /v1/sessions/{{id}}` first"
        ),
    )
    .with("session_id", id.to_string())
}

/// Refused unless `principal` may plant a gate on session `id`.
///
/// `sessions:w` on top of `schedule:w`, because a gate is not really a scheduling feature: the
/// command runs on a timer, before the turn, as the server's user, and it runs whether or not the
/// turn works at all -- so a schedule whose gate is the payload needs no provider, no credit and
/// no model. `schedule:w` alone is meant to say "may plant work on a session", and
/// `GET /v1/schedules` already hands out every session id in the database, so without this an
/// operator who scoped a calendar bridge to `schedule:*` and nothing else has in fact granted it
/// unattended arbitrary shell.
///
/// Requiring `sessions:w` puts gates in the tier that can already drive the agent, and leaves the
/// ordinary prompt-only schedule reachable by a schedule-only token.
pub(crate) fn gate_needs_sessions_write(
    principal: &crate::host::http::auth::Principal,
    id: Uuid,
) -> Result<(), ProblemDetail> {
    scope::require(principal, "sessions:w").map_err(|_| {
        ProblemDetail::new(
            ErrorKind::AuthScope,
            StatusCode::FORBIDDEN,
            "a `gate` runs a probe unattended, so it needs `sessions:w` as well as `schedule:w`",
        )
        .with("session_id", id.to_string())
    })
}

impl CreateGate {
    /// The probe and the predicate the gate names, read by the parsers every door shares.
    pub(crate) fn parse(&self) -> Result<(GateProbe, GatePredicate), ProblemDetail> {
        let invalid = |message: String| {
            ProblemDetail::new(
                ErrorKind::InvalidBody,
                StatusCode::UNPROCESSABLE_ENTITY,
                message,
            )
        };
        let probe = GateProbe::parse_request(Some(&self.check)).map_err(invalid)?;
        let predicate = GatePredicate::parse_request(self.when.as_ref()).map_err(invalid)?;
        Ok((probe, predicate))
    }
}

/// The refusal of a gate on session `id`, `explained`, routed by what would fix it: raising the
/// session's level when `the_level_lifts_it`, a corrected request otherwise.
///
/// Never `AuthScope`: the token is fine and a better one will never help. Reporting a scope
/// failure sends a client off to re-provision a token it already holds. A misspelled tool, or one
/// that resolves above `read`, is a bad request: no level and no token changes the answer, and
/// `PATCH /v1/sessions/{id}` is a wild goose chase.
///
/// A server mid-handshake resolves nothing, and every tool it provides is unavailable for the
/// second that takes: `still_connecting` says so, since a client that retries once is right, and
/// one that concludes the tool does not exist is wrong.
pub(crate) fn gate_refused(
    id: Uuid,
    the_level_lifts_it: bool,
    explained: String,
    still_connecting: bool,
) -> ProblemDetail {
    let (kind, status) = match the_level_lifts_it {
        true => (ErrorKind::SessionPermission, StatusCode::FORBIDDEN),
        false => (ErrorKind::InvalidBody, StatusCode::UNPROCESSABLE_ENTITY),
    };
    let detail = match still_connecting {
        true => format!("{explained}; its MCP server has not finished connecting, retry shortly"),
        false => explained,
    };
    ProblemDetail::new(kind, status, detail).with("session_id", id.to_string())
}

/// The 422 for a schedule on session `id`, which holds `existing`, the configured limit.
pub(crate) fn schedule_limit_reached(id: Uuid, existing: usize) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::InvalidBody,
        StatusCode::UNPROCESSABLE_ENTITY,
        format!("session already has {existing} schedules, the configured limit; cancel one first"),
    )
    .with("session_id", id.to_string())
}

/// The 404 for `schedule_id`, which no schedule has.
pub(crate) fn no_schedule(schedule_id: String) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        format!("no schedule has id '{schedule_id}'"),
    )
    .with("schedule_id", schedule_id)
}

/// The 404 for `task_id`, which no background task has.
pub(crate) fn no_task(task_id: &str) -> ProblemDetail {
    ProblemDetail::new(
        ErrorKind::NotFound,
        StatusCode::NOT_FOUND,
        format!("no background task has id '{task_id}'"),
    )
    .with("task_id", task_id.to_string())
}

/// The timing the body names, read by the one rule every door that creates a schedule uses.
pub(crate) fn parse_timing(
    body: &CreateScheduleRequest,
    now: chrono::DateTime<Utc>,
) -> Result<Timing, ProblemDetail> {
    Timing::parse_request(
        body.at.as_deref(),
        body.every.as_deref(),
        body.cron.as_deref(),
        body.timezone.as_deref(),
        now,
    )
    .map_err(|message| {
        ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            message,
        )
    })
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct BackgroundTasksResponse {
    pub(crate) tasks: Vec<BackgroundTaskView>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
pub(crate) struct TasksQuery {
    /// Only the tasks of this session. A session with none, or an id no session has, answers an
    /// empty list, as every listing filter does.
    #[serde(default)]
    pub(crate) session: Option<Uuid>,
    /// Only the tasks in this status: `running`, `completed`, `failed`, `canceled` or
    /// `interrupted`.
    #[serde(default)]
    pub(crate) status: Option<String>,
}

impl TasksQuery {
    /// The status the query asks for, refused when it is none a task can be in.
    pub(crate) fn status(&self) -> Result<Option<TaskStatus>, ProblemDetail> {
        self.status
            .as_deref()
            .map(str::parse::<TaskStatus>)
            .transpose()
            .map_err(|error| {
                ProblemDetail::new(
                    ErrorKind::InvalidBody,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    error,
                )
            })
    }
}

#[cfg(test)]
mod tests;
