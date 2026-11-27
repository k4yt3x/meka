//! Schedules and background tasks on the runtime: `/v1/schedules` and `/v1/tasks`, each one call
//! on the runtime's door for them, its refusals in the words today's routes answer with.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use meka_base::{error::MekaError, schedule::Withheld, task::Canceled};
use uuid::Uuid;

use super::{installation::refusal, state::ServeState};
use crate::{
    host::http::{
        errors::{ErrorKind, ProblemDetail},
        handlers::schedules::{
            BackgroundTasksResponse, CreateScheduleRequest, ListSchedulesQuery, SchedulesResponse,
            TasksQuery, empty_prompt, gate_needs_sessions_write, gate_refused, no_schedule,
            no_task, parse_timing, schedule_limit_reached, scheduling_disabled,
            unattended_work_refused, withheld_for_scope,
        },
        scope,
    },
    runtime::{schedules::NewSchedule, tree::TaskFilter},
    view::{BackgroundTaskView, ScheduleView},
};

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
