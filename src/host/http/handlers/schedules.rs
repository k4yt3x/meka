//! Schedules and background tasks: the two kinds of work that outlive the request that
//! started them.
//!
//! `meka serve` is the durable host for both. It runs the scheduler over *every* schedule in the
//! database rather than only those belonging to an open conversation, because it can revive any
//! session on demand (`crate::host::http::schedule`), and it polls background-task outcomes on its
//! own timer.
//!
//! Schedules are keyed by `schedule:r` / `schedule:w` rather than `sessions:*`: a schedule survives
//! the conversation that created it and fires unattended, so the ability to plant one is a
//! materially different grant from the ability to run a turn. Background tasks stay on `sessions:*`
//! because they live and die inside one session's runtime.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    host::http::{
        errors::{ErrorKind, ProblemDetail},
        scope,
        state::ServerState,
    },
    permission::Permission,
    schedule::{Gate, GatePredicate, GateProbe, Schedule, Timing},
    task::TaskStatus,
    view::{BackgroundTaskView, ScheduleView},
};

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

#[utoipa::path(
    get,
    path = "/v1/schedules",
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
pub(crate) async fn list_all(
    State(state): State<ServerState>,
    scope::Scoped { principal, .. }: scope::Scoped<scope::ScheduleRead>,
    Query(query): Query<ListSchedulesQuery>,
) -> Result<Json<SchedulesResponse>, ProblemDetail> {
    let reveal_command = principal.has_scope("sessions:r");
    let schedule = state.shared.store.schedule_store();
    let schedules = match query.session {
        Some(id) => schedule.list_schedules(id).await,
        None => schedule.list_all_schedules().await,
    }
    .map_err(|error| ProblemDetail::internal_sanitized("failed to list schedules", error))?;
    Ok(Json(SchedulesResponse {
        schedules: render_batch(&state, schedules, reveal_command).await,
    }))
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
    /// ([`crate::schedule::GatePredicate::parse_request`]); a second, derived shape would drift
    /// from the tool schema and give different errors for the same mistake.
    #[serde(default)]
    pub(crate) when: Option<serde_json::Value>,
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
    State(state): State<ServerState>,
    scope::Scoped { principal, .. }: scope::Scoped<scope::ScheduleWrite>,
    raw_body: Bytes,
) -> Result<(StatusCode, Json<ScheduleView>), ProblemDetail> {
    // Refused rather than accepted-and-ignored. With `[schedule] enabled = false` the scheduler
    // task is a no-op and the `schedule_*` tools are not registered at all, so this endpoint is the
    // only way a schedule can still be created -- and it would be created into a server that will
    // never run it, persisted, and listed forever with a `next_fire_at` receding into the past.
    // Listing and canceling stay open, because clearing out schedules left over from before the
    // flag was flipped is exactly what an operator wants then.
    //
    // `not-found`, as the disabled skill and memory stores answer: nothing is wrong with the
    // request, there is nowhere for the schedule to go, and a client reading `invalid-body` would
    // rewrite its payload forever.
    if !state.shared.config.schedule.enabled {
        return Err(ProblemDetail::new(
            ErrorKind::NotFound,
            StatusCode::NOT_FOUND,
            "scheduling is disabled on this server (`[schedule] enabled = false`)",
        ));
    }

    let body: CreateScheduleRequest = serde_json::from_slice(&raw_body)
        .map_err(|error| ProblemDetail::invalid_body("schedule", error))?;
    let id = body.session_id;
    if body.prompt.trim().is_empty() {
        return Err(ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            "`prompt` cannot be empty",
        ));
    }

    // Read, not revived. Reviving would take the session's cross-process file lock for up to
    // `idle_timeout` and hand a `schedule:w` token the same lock-pinning reach a read token was
    // just denied on `GET /context`.
    //
    // Two reads, not one: this answers whether the session exists and what level a gate would be
    // authorized against, and `spawn_terms` below answers whether a schedule may belong to it at
    // all. `SessionSummary` carries `parent_id` but not `subagent_spec_json`, and the parent link
    // alone is the wrong question -- an imported sub-agent has spawn terms and no parent. Widening
    // the summary to fold these back into one read would put the column on every listing that
    // returns one, for a check two handlers make.
    let summary = state
        .shared
        .store
        .session_info(id)
        .await
        .map_err(|error| {
            ProblemDetail::internal_sanitized("failed to look up session", error)
                .with("session_id", id.to_string())
        })?
        .ok_or_else(|| crate::host::http::reattach::session_not_found(id))?;

    let spawned = state.shared.store.spawn_terms(id).await.map_err(|error| {
        ProblemDetail::internal_sanitized("failed to read session spawn terms", error)
    })?;
    if let Some(refusal) = refuse_subagent_session(id, spawned) {
        return Err(refusal);
    }

    let resident = state.sessions.read().await.get(&id).cloned();

    let now = state.shared.store.clock().now();
    let timing = parse_timing(&body, now)?;

    // The session's level, for both checks below rather than only the gate's.
    //
    // The shared predicate rather than a comparison, exactly as `schedule_create` does.
    let permission = match &resident {
        Some(entry) => entry.cells().permission.get(),
        None => permission_from_summary(&state, id, Some(&summary)),
    };

    // Refused for an *ungated* schedule too, which is the case a gate-shaped check misses.
    //
    // The fire door declines every schedule on a session at `none`, so accepting one here creates a
    // row that can never run. This endpoint is the only door that could: `schedule_create` requires
    // `read` to dispatch at all, so the agent cannot reach it, and a token's scopes say nothing
    // about the session's level. A client that means to raise the session later can do so and then
    // create the schedule; one that does not now finds out at the point it can act on it, rather
    // than by noticing months later that nothing ever fired.
    if !permission.allows_unattended_work() {
        return Err(ProblemDetail::new(
            ErrorKind::SessionPermission,
            StatusCode::FORBIDDEN,
            format!(
                "this session is at {permission}, where no tool runs; raise it with \
                 `PATCH /v1/sessions/{{id}}` first"
            ),
        )
        .with("session_id", id.to_string()));
    }

    let gate = match &body.gate {
        None => None,
        Some(requested) => {
            // `sessions:w` on top of `schedule:w`, because a gate is not really a scheduling
            // feature: the command runs on a timer, before the turn, as the server's user, and it
            // runs whether or not the turn works at all -- so a schedule whose gate is the payload
            // needs no provider, no credit and no model. `schedule:w` alone is meant to say "may
            // plant work on a session", and `GET /v1/schedules` already hands out every session id
            // in the database, so without this an operator who scoped a calendar bridge to
            // `schedule:*` and nothing else has in fact granted it unattended arbitrary shell.
            //
            // Requiring `sessions:w` puts gates in the tier that can already drive the agent, and
            // leaves the ordinary prompt-only schedule reachable by a schedule-only token.
            scope::require(&principal, "sessions:w").map_err(|_| {
                ProblemDetail::new(
                    ErrorKind::AuthScope,
                    StatusCode::FORBIDDEN,
                    "a `gate` runs a probe unattended, so it needs `sessions:w` as well as \
                     `schedule:w`",
                )
                .with("session_id", id.to_string())
            })?;
            let invalid = |message: String| {
                ProblemDetail::new(
                    ErrorKind::InvalidBody,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    message,
                )
            };
            let probe = GateProbe::parse_request(Some(&requested.check)).map_err(invalid)?;
            let predicate =
                GatePredicate::parse_request(requested.when.as_ref()).map_err(invalid)?;

            // Authority is re-checked at fire time as well; this is the early, specific refusal so
            // a client learns at `POST` rather than from a schedule that silently never fires.
            if let Err(refusal) = crate::schedule::gate_probe_is_authorized(
                &probe,
                permission,
                state.shared.gate_tools.as_deref(),
            ) {
                // Routed by what would actually fix it, because that is what clients switch on.
                //
                // Never `AuthScope`: the token is fine and a better one will never help. Reporting
                // a scope failure sends a client off to re-provision a token it already holds.
                //
                // `SessionPermission` only where raising the session is the remedy the docs promise
                // for that type. A misspelled tool, or one that resolves above `read`, is a bad
                // request: no level and no token changes the answer, and `PATCH /v1/sessions/{id}`
                // is a wild goose chase. Those are `InvalidBody`, alongside the malformed-`check`
                // refusals the parser above already returns that way.
                let (kind, status) = match refusal {
                    crate::schedule::GateRefusal::ShellNeedsUnrestricted
                    | crate::schedule::GateRefusal::SessionBelowTool => {
                        (ErrorKind::SessionPermission, StatusCode::FORBIDDEN)
                    }
                    crate::schedule::GateRefusal::ToolUnavailable
                    | crate::schedule::GateRefusal::ToolNotReadOnly(_) => {
                        (ErrorKind::InvalidBody, StatusCode::UNPROCESSABLE_ENTITY)
                    }
                };
                // A server mid-handshake resolves nothing, and every tool it provides is
                // `ToolUnavailable` for the second that takes. The status stays 422 rather than
                // gaining a taxonomy entry for a sub-second window, but the message says so: a
                // client that retries once is right, and one that concludes the tool does not
                // exist is wrong.
                let transient = matches!(refusal, crate::schedule::GateRefusal::ToolUnavailable)
                    && state
                        .shared
                        .gate_tools
                        .as_ref()
                        .is_some_and(|tools| tools.is_still_connecting(&probe.summary()));
                let explained = refusal.explain(&probe, permission);
                let detail = if transient {
                    format!(
                        "{explained}; its MCP server has not finished connecting, retry shortly"
                    )
                } else {
                    explained
                };
                return Err(
                    ProblemDetail::new(kind, status, detail).with("session_id", id.to_string())
                );
            }
            Some(Gate {
                probe,
                predicate,
                last_output: None,
                // See `schedule_create`: the level is recorded so `prepare` can re-check it at fire
                // time. The guard above has admitted this level for this probe, but the session's
                // is mutable through `PATCH /v1/sessions/{id}` and a tool's resolved level moves
                // with config, so the check above cannot stand in for one made when the probe
                // actually runs.
                permission,
            })
        }
    };

    let next_fire_at = timing.next_after(now).ok_or_else(|| {
        ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            "that time has no next occurrence; a one-shot time must be in the future",
        )
    })?;

    let schedule = Schedule {
        id: Uuid::new_v4().to_string(),
        session_id: id,
        timing,
        prompt: body.prompt,
        gate,
        created_at: now,
        last_fired_at: None,
        next_fire_at,
        attempts: 0,
    };
    // The cap is held where the row is written, in one transaction with the count, so two creates
    // racing for the last slot cannot both be told yes.
    let created = state
        .shared
        .store
        .schedule_store()
        .create_schedule(&schedule, state.shared.config.schedule.max_schedules)
        .await
        .map_err(|error| {
            ProblemDetail::internal_sanitized("failed to create schedule", error)
                .with("session_id", id.to_string())
        })?;
    if let crate::store::schedule::ScheduleCreation::AtCapacity { existing } = created {
        return Err(ProblemDetail::new(
            ErrorKind::InvalidBody,
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "session already has {existing} schedules, the configured limit; cancel one \
                 first"
            ),
        )
        .with("session_id", id.to_string()));
    }

    tracing::info!(
        "created schedule {schedule_id} on session {id} via HTTP, next fire {next_fire}",
        schedule_id = schedule.id,
        next_fire = schedule.next_fire_at.to_rfc3339()
    );
    // The caller just supplied this command, so echoing it back discloses nothing new. `withheld`
    // is `None` by construction: both refusals above have already run against this same level, so a
    // schedule that reached here can fire.
    Ok((
        StatusCode::CREATED,
        Json(ScheduleView::new(&schedule, true, None)),
    ))
}

/// Render a batch of schedules, each paired with why it cannot fire.
///
/// One permission lookup per distinct *session* rather than per schedule: a listing of fifty
/// schedules on one session is the ordinary case, and the level is a property of the session. The
/// resident copy wins where there is one, matching the creation door two functions up.
///
/// A session whose level cannot be read does not silence the answer. `schedule_withheld` asks the
/// questions that need no level -- parking, above all -- before it asks for one, so a schedule that
/// is provably dead is still reported as such. Passing the level as an `Option` is what lets that
/// happen; resolving it to a default first, or skipping the call, reports a parked schedule as
/// healthy on the one surface a client would ask.
async fn render_batch(
    state: &ServerState,
    schedules: Vec<Schedule>,
    reveal_command: bool,
) -> Vec<ScheduleView> {
    // Snapshotted rather than held: the loop below awaits a database read, and keeping the sessions
    // lock across that would put a listing in the way of every attach and detach.
    let resident: std::collections::HashMap<Uuid, Permission> = {
        let sessions = state.sessions.read().await;
        sessions
            .iter()
            .map(|(id, entry)| (*id, entry.cells().permission.get()))
            .collect()
    };
    let tools = state.shared.gate_tools.as_deref();
    let mut levels: std::collections::HashMap<Uuid, Option<Permission>> =
        std::collections::HashMap::new();
    let mut out = Vec::with_capacity(schedules.len());
    for schedule in schedules {
        let level = match levels.get(&schedule.session_id) {
            Some(level) => *level,
            None => {
                let level = match resident.get(&schedule.session_id) {
                    Some(level) => Some(*level),
                    None => session_permission_from_row(state, schedule.session_id)
                        .await
                        .ok(),
                };
                levels.insert(schedule.session_id, level);
                level
            }
        };
        let withheld = match crate::schedule::schedule_withheld(
            state.shared.store.scheduler_memory(),
            &schedule,
            level,
            tools,
        ) {
            crate::schedule::Withheld::Yes(reason) => Some(reason),
            crate::schedule::Withheld::No | crate::schedule::Withheld::Undetermined => None,
        };
        out.push(ScheduleView::new(
            &schedule,
            reveal_command,
            withheld_for_scope(withheld, reveal_command),
        ));
    }
    out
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
fn withheld_for_scope(reason: Option<String>, reveal_command: bool) -> Option<String> {
    match reveal_command {
        true => reason,
        false => reason.map(|_| {
            "this schedule cannot currently fire; the reason needs `sessions:r`".to_string()
        }),
    }
}

/// Refuse a schedule on a session that is somebody's sub-agent, returning the problem when it is
/// one.
///
/// A schedule belongs to a root session, and this endpoint is the only door that could plant one
/// elsewhere: a sub-agent has no `schedule_*` tools by construction
/// ([`crate::tools::ToolRegistry::build_for_subagent`] passes no schedule config).
///
/// **The authority escalation is closed a level down**, by
/// [`crate::host::refuse_a_spawned_session`]: both agent builders refuse a session that records a
/// parent, so a schedule keyed to a sub-agent cannot wake it unrestricted because nothing can wake
/// it at all. What this refusal is worth is therefore narrow: a schedule on a sub-agent is refused
/// *when it is created*, naming the session to use instead, rather than being accepted and then
/// failing on every fire until someone reads a log. A diagnosis, not a boundary.
///
/// `SessionNotDrivable` rather than `AuthScope` or `SessionPermission`: no token and no permission
/// level changes the answer, so routing it at either would send a client off to re-provision a
/// token or to `PATCH /v1/sessions/{id}` for a refusal neither can lift. Nor `InvalidBody`, which
/// reads as "resend with a corrected payload"; the sibling doors that refuse the same id answer the
/// same `type`. [`create`] routes its gate refusals by the same rule.
///
/// Takes [`crate::store::SpawnTerms`] rather than a parent, so it asks the question
/// [`crate::host::refuse_a_spawned_session`] asks; keyed on the parent alone it admits a schedule
/// on an imported sub-agent, which then fails on every fire at the poll cadence.
fn refuse_subagent_session(
    id: Uuid,
    spawned: Option<crate::store::SpawnTerms>,
) -> Option<ProblemDetail> {
    let terms = spawned?;
    let remedy = match terms.parent {
        Some(parent) => {
            format!(", which runs it only while waiting on it; create the schedule on '{parent}'")
        }
        None => ", so nothing here can fire a schedule on it".to_string(),
    };
    let detail = format!("{}{remedy}", terms.describe(id));
    Some(
        ProblemDetail::new(
            ErrorKind::SessionNotDrivable,
            StatusCode::UNPROCESSABLE_ENTITY,
            detail,
        )
        .with("session_id", id.to_string()),
    )
}

/// The level a non-resident session's row asks for, narrowed to what this installation permits.
///
/// Split from the fetch so a caller that already holds the row does not read it again. The answer
/// is the scheduler's own, so the two doors cannot drift: a row that records no level, or one this
/// installation no longer enables, is `none`.
fn permission_from_summary(
    state: &ServerState,
    id: Uuid,
    summary: Option<&crate::store::SessionSummary>,
) -> Permission {
    crate::scheduler::live_permission(
        crate::scheduler::SessionLookup::Read(summary),
        &state.shared.config.schedule,
        id,
    )
}

async fn session_permission_from_row(
    state: &ServerState,
    id: Uuid,
) -> Result<Permission, ProblemDetail> {
    let summary = state.shared.store.session_info(id).await.map_err(|error| {
        ProblemDetail::internal_sanitized("failed to read session permission", error)
            .with("session_id", id.to_string())
    })?;
    Ok(permission_from_summary(state, id, summary.as_ref()))
}

/// The timing the body names, read by the one rule every door that creates a schedule uses.
fn parse_timing(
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
    State(state): State<ServerState>,
    _scoped: scope::Scoped<scope::ScheduleWrite>,
    Path(schedule_id): Path<String>,
) -> Result<StatusCode, ProblemDetail> {
    let removed = state
        .shared
        .store
        .schedule_store()
        .delete_schedule(&schedule_id)
        .await
        .map_err(|error| {
            ProblemDetail::internal_sanitized("failed to cancel schedule", error)
                .with("schedule_id", schedule_id.clone())
        })?;
    // `204` means this request canceled the schedule, which is what a client polls this endpoint to
    // establish. A schedule a scheduler sweep retired a moment earlier is a `404`, the same answer
    // the request would have got then, and true.
    let Some(canceled) = removed else {
        return Err(ProblemDetail::new(
            ErrorKind::NotFound,
            StatusCode::NOT_FOUND,
            format!("no schedule has id '{schedule_id}'"),
        )
        .with("schedule_id", schedule_id));
    };
    // `schedule.fired` named the waiting fire to whoever follows the session, so its withdrawal
    // is said there too, as an item's own `DELETE` says it.
    if !canceled.withdrawn.is_empty()
        && let Some(session_id) = canceled.session_id
        && let Some(entry) = state.sessions.read().await.get(&session_id).cloned()
    {
        for item_id in &canceled.withdrawn {
            entry.frontend.push_sse(
                crate::host::http::sse::SseEventType::InboxWithdrawn,
                serde_json::json!({ "item_id": item_id.to_string() }),
            );
        }
    }
    tracing::info!("canceled schedule {schedule_id} via HTTP");
    Ok(StatusCode::NO_CONTENT)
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

/// `GET /v1/tasks`: the background tasks, newest first.
#[utoipa::path(
    get,
    path = "/v1/tasks",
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
pub(crate) async fn list_all_tasks(
    State(state): State<ServerState>,
    _scoped: scope::Scoped<scope::SessionsRead>,
    Query(query): Query<TasksQuery>,
) -> Result<Json<BackgroundTasksResponse>, ProblemDetail> {
    let status = query
        .status
        .as_deref()
        .map(str::parse::<TaskStatus>)
        .transpose()
        .map_err(|error| {
            ProblemDetail::new(
                ErrorKind::InvalidBody,
                StatusCode::UNPROCESSABLE_ENTITY,
                error,
            )
        })?;
    let background = state.shared.store.background_store();
    let tasks = match query.session {
        Some(id) => background.list_background_tasks(id).await.map(|tasks| {
            tasks
                .into_iter()
                .filter(|task| status.is_none_or(|status| task.status == status))
                .collect()
        }),
        None => background.list_all_background_tasks(status).await,
    }
    .map_err(|error| ProblemDetail::internal_sanitized("failed to list background tasks", error))?;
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
    State(state): State<ServerState>,
    _scoped: scope::Scoped<scope::SessionsWrite>,
    Path(task_id): Path<String>,
) -> Result<StatusCode, ProblemDetail> {
    let Some(task) = state
        .shared
        .store
        .background_store()
        .background_task_by_id(&task_id)
        .await
        .map_err(|error| {
            ProblemDetail::internal_sanitized("failed to look up background task", error)
                .with("task_id", task_id.clone())
        })?
    else {
        return Err(ProblemDetail::new(
            ErrorKind::NotFound,
            StatusCode::NOT_FOUND,
            format!("no background task has id '{task_id}'"),
        )
        .with("task_id", task_id.clone()));
    };
    let id = task.session_id;
    if task.status.is_terminal() {
        return Ok(StatusCode::NO_CONTENT);
    }

    // Recorded before signaling, exactly as `task_cancel` does: the record writes only over a
    // `running` row, so a task finishing in the same instant keeps its outcome, is not signaled,
    // and answers as a finished one does.
    let stopped = state
        .shared
        .store
        .background_store()
        .stop_background_tasks(vec![task.id.clone()], TaskStatus::Canceled)
        .await
        .map_err(|error| {
            ProblemDetail::internal_sanitized("failed to record task cancellation", error)
                .with("task_id", task.id.clone())
        })?;
    if stopped.is_empty() {
        return Ok(StatusCode::NO_CONTENT);
    }

    // Read off the entry, not through `runtime.agent`: the registry is hoisted onto `SessionEntry`
    // precisely so this path does not wait on the mutex an in-flight turn holds, which is the
    // state a session is in whenever anyone actually wants to stop a detached task.
    //
    // A task belonging to an evicted session has a row here but no live handle. Recording the
    // cancellation is still right, and is what stops a resumed session waiting on an outcome that
    // will never arrive.
    let entry = state.sessions.read().await.get(&id).cloned();
    let signaled = match entry {
        Some(entry) => entry.cells().background_tasks.cancel(&task.id).await,
        None => false,
    };
    if !signaled {
        // `warn`, not `debug`: this is the one outcome that differs from what the 204 claims. The
        // row now says `canceled` and `GET /tasks` will agree, but nothing in this process could
        // reach the task, so if it is still running it will run to completion unnoticed -- and a
        // second cancel short-circuits on the now-terminal status. Worth seeing by default.
        tracing::warn!(
            "background task {task_id} had no live handle in this process; recorded as \
             canceled, but anything still running was not signaled",
            task_id = task.id
        );
    }
    tracing::info!(
        "canceled background task {task_id} via HTTP",
        task_id = task.id
    );
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A schedule may be planted on a root session and on nothing else.
    ///
    /// The refusal is a diagnosis rather than a boundary: `crate::host::refuse_a_spawned_session`
    /// is what stops a sub-agent being driven unrestricted, in the builders every door shares.
    /// This keeps the failure at creation time, where it can name the session to schedule on
    /// instead, rather than letting a schedule be accepted and fail on every fire.
    ///
    /// All three arms are asserted. A guard that refused everything would pass a refusal-only test
    /// while breaking every ordinary schedule, and one that read only the parent admits an imported
    /// sub-agent.
    #[test]
    fn a_schedule_is_refused_on_a_sub_agent_session_and_admitted_on_a_top_level_one() {
        let sub_agent = Uuid::new_v4();
        let parent = Uuid::new_v4();

        assert!(
            refuse_subagent_session(sub_agent, None).is_none(),
            "a session with no spawn terms is the ordinary case and must be admitted"
        );

        let refusal = refuse_subagent_session(
            sub_agent,
            Some(crate::store::SpawnTerms {
                parent: Some(parent),
            }),
        )
        .expect("a session with a parent cannot own a schedule");
        assert_eq!(refusal.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(refusal.type_uri, ErrorKind::SessionNotDrivable.type_uri());
        // Both ids, because the remedy is to re-issue the request against the parent and a client
        // that was handed the sub-agent's id may not know what spawned it.
        let detail = refusal.detail.as_deref().unwrap_or_default();
        assert!(
            detail.contains(&sub_agent.to_string()) && detail.contains(&parent.to_string()),
            "the refusal must name the sub-agent and the session to use instead: {detail}"
        );

        let orphaned =
            refuse_subagent_session(sub_agent, Some(crate::store::SpawnTerms { parent: None }))
                .expect("spawn terms with no parent are still a sub-agent's conversation");
        assert_eq!(orphaned.type_uri, ErrorKind::SessionNotDrivable.type_uri());
        let detail = orphaned.detail.as_deref().unwrap_or_default();
        assert!(
            detail.contains(&sub_agent.to_string()) && !detail.contains("create the schedule on"),
            "with no parent in the store there is no session to redirect to: {detail}"
        );
    }

    /// Nothing about *why* a schedule is held escapes to a token that may not see what the gate
    /// runs.
    ///
    /// Every refusal sentence carries something the scope withholds elsewhere: a tool name, a
    /// session's permission level, or a line of the check's own output. Asserting on the exact
    /// wording would be brittle, so this asserts the property -- none of the reason survives --
    /// against the three shapes the reasons actually take.
    #[test]
    fn a_low_scope_reader_learns_that_a_schedule_is_held_and_nothing_else() {
        let reasons = [
            "no gate tool named 'mcp__internal_bridge__unseen'. A gate can call a read-only tool",
            "a gate command runs unattended with no sandbox, so it needs `unrestricted` \
             (currently workspace)",
            "its gate keeps failing and cannot say whether to fire: gate points at `/x` but the \
             probe did not return JSON: sk-live-DO-NOT-DISCLOSE",
        ];
        for reason in reasons {
            let redacted = withheld_for_scope(Some(reason.to_string()), false)
                .expect("the fact that it is held still reaches the client");
            for leaked in [
                "mcp__internal_bridge__unseen",
                "workspace",
                "sk-live-DO-NOT-DISCLOSE",
                "unrestricted",
            ] {
                assert!(
                    !redacted.contains(leaked),
                    "{leaked:?} reached a reader that cannot see `check`: {redacted:?}"
                );
            }
            assert_eq!(
                withheld_for_scope(Some(reason.to_string()), true).as_deref(),
                Some(reason),
                "and a reader that can see `check` still gets the whole answer"
            );
        }
        assert_eq!(
            withheld_for_scope(None, false),
            None,
            "a schedule that can fire is not reported as held to anyone"
        );
    }
}
