//! The `schedule_*` tools: the agent arranging its own future turns ([`meka_base::schedule`]).
//!
//! Creating and listing gate at [`Permission::Read`], matching `memory_*` and `scratchpad_*`: a
//! scheduled prompt writes to a store Meka owns, and the turn it eventually produces is permission
//! -checked when it runs, so scheduling one grants nothing the session did not already have.
//!
//! The `gate` field is the exception, and is checked inside [`plant`], which every door that
//! creates a schedule runs, against [`meka_base::schedule::gate_probe_is_authorized`]. A gate runs
//! unattended, on a timer, until someone cancels it, which a tool call inside a turn is not. The
//! bar depends on what the gate runs: a shell command needs
//! `unrestricted` because it is unsandboxed, while a read-only tool call needs only what that tool
//! needs. [`Tool::required_permission`] is per-tool and cannot vary by argument, so the check has
//! to live in the body either way.
//!
//! Sub-agents deliberately get none of these tools. A sub-agent's session opens no turns of its
//! own, only the ones its parent's calls run, so a schedule keyed to it would come due with nothing
//! to open the turn it asks for.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use meka_base::{
    config::ResolvedScheduleConfig,
    error::{MekaError, Result},
    permission::Permission,
    schedule::{Gate, GatePredicate, GateProbe, GateRefusal, GateTools, Schedule, Timing},
};
use meka_provider::ToolDefinition;
use meka_store::{Store, schedule::ScheduleCreation};
use uuid::Uuid;

use super::{
    Tool, ToolOutput,
    registry::RegistryHandle,
    util::{optional_object, optional_str, require_str, resolve_session_id},
};

/// Shared by all three tools.
pub(super) struct ScheduleContext {
    store: Store,
    site: crate::session::ToolSite,
}

/// What `schedule_cancel` asks of whatever holds the session: the cancel, whose withdrawn fires a
/// session of the runtime tells in the order of its own writes. Creating is [`plant`]'s, which
/// `schedule_create` and the runtime's door both call, and listing is the store's, which the tool
/// calls.
#[async_trait]
pub trait Schedules: Send + Sync {
    /// Cancel the schedule of `session` whose id `prefix` begins, with the fires it had waiting:
    /// what was removed, or `None` when the prefix begins none, or the row was gone by the time
    /// the delete ran.
    async fn cancel(
        &self,
        session: Uuid,
        prefix: &str,
    ) -> Result<Option<meka_store::schedule::CanceledSchedule>>;
}

/// [`Schedules`] over the store, for the registry a test builds over the store alone
/// ([`crate::ToolRegistry::build_default_for_test`]).
#[cfg(any(test, feature = "testing"))]
pub(crate) struct StoreSchedules {
    store: Store,
}

#[cfg(any(test, feature = "testing"))]
impl StoreSchedules {
    pub(crate) fn new(store: Store) -> Self {
        Self { store }
    }
}

#[cfg(any(test, feature = "testing"))]
#[async_trait]
impl Schedules for StoreSchedules {
    async fn cancel(
        &self,
        session: Uuid,
        prefix: &str,
    ) -> Result<Option<meka_store::schedule::CanceledSchedule>> {
        self.store
            .schedule_store()
            .cancel_schedule(session, prefix)
            .await
    }
}

/// A schedule a door asks for, its timing and its gate read by the parsers every door shares.
#[derive(Debug, Clone)]
pub struct NewSchedule {
    pub session: Uuid,
    pub prompt: String,
    pub timing: Timing,
    pub gate: Option<(GateProbe, GatePredicate)>,
}

/// Plant `new` on its session at `level`: the one sequence after what only its door can know, run
/// by `schedule_create` and by the runtime's door for every host. Refused before anything is
/// written as [`refusal_at`] refuses it, then as [`MekaError::Usage`] for a timing with no next
/// occurrence, the one `Usage` it answers, and as [`MekaError::ScheduleLimitReached`] for a session
/// that already holds `max_schedules`. `tools` is what a tool gate resolves against, and `asker`
/// the registry of the agent that asks, `None` where a client does.
pub async fn plant(
    store: &Store,
    level: Permission,
    tools: Option<&dyn GateTools>,
    asker: Option<&RegistryHandle>,
    max_schedules: usize,
    new: NewSchedule,
) -> Result<Schedule> {
    let probe = new.gate.as_ref().map(|(probe, _)| probe);
    if let Some(refusal) = refusal_at(level, probe, tools, asker) {
        return Err(refusal);
    }
    let now = store.clock().now();
    let next_fire_at = new.timing.next_after(now).ok_or_else(|| {
        MekaError::Usage(
            "that time has no next occurrence; a one-shot time must be in the future".to_string(),
        )
    })?;
    let schedule = Schedule {
        id: Uuid::new_v4().to_string(),
        session_id: new.session,
        timing: new.timing,
        prompt: new.prompt,
        // The level is recorded, not re-derived: the check above proves it now, and the fire door
        // checks it again against the session's live level before the probe runs, on whatever later
        // day and in whatever process.
        gate: new.gate.map(|(probe, predicate)| Gate {
            probe,
            predicate,
            last_output: None,
            permission: level,
        }),
        created_at: now,
        last_fired_at: None,
        next_fire_at,
        attempts: 0,
    };
    // The cap is held where the row is written, in one transaction with the count, so two creates
    // racing for the last slot cannot both be told yes.
    if let ScheduleCreation::AtCapacity { existing } = store
        .schedule_store()
        .create_schedule(&schedule, max_schedules)
        .await?
    {
        return Err(MekaError::ScheduleLimitReached { existing });
    }
    Ok(schedule)
}

/// What a schedule for a session at `level`, gated by `gate` when it is, is refused with before
/// anything about it is written: [`MekaError::UnattendedWorkRefused`] at a level where no tool
/// runs, so that nothing a fire opens could act or cancel the schedule, gated or not; then
/// [`MekaError::GateNotAuthorized`] for a gate the level or `tools` do not let run, since a gate
/// outlives the turn that creates it and runs with nobody watching, or for one on a tool the agent
/// of `asker` does not reach at `level`.
fn refusal_at(
    level: Permission,
    gate: Option<&GateProbe>,
    tools: Option<&dyn GateTools>,
    asker: Option<&RegistryHandle>,
) -> Option<MekaError> {
    if !level.allows_unattended_work() {
        return Some(MekaError::UnattendedWorkRefused {
            level: level.to_string(),
        });
    }
    let probe = gate?;
    // The process runs a gate's tool, by its name, whatever the session that set the gate is shown.
    // So one the asking agent does not reach resolves to nothing here, which is refused in the
    // words a name no tool has is refused in: told apart, the refusal would say the tool exists.
    let is_reached = match (probe, asker) {
        // Whatever the session's approvals switch says: the gate runs with nobody to ask, so what
        // its agent reaches only by asking is out of the gate's reach.
        (GateProbe::Tool { name, .. }, Some(registry)) => registry.reaches_unasked(name, level),
        _ => true,
    };
    let reached = tools.filter(|_| is_reached);
    let refusal = meka_base::schedule::gate_probe_is_authorized(probe, level, reached).err()?;
    let still_connecting = matches!(refusal, GateRefusal::ToolUnavailable)
        && tools.is_some_and(|tools| tools.is_still_connecting(&probe.summary()));
    Some(MekaError::GateNotAuthorized {
        detail: refusal.explain(probe, level),
        the_level_lifts_it: matches!(
            refusal,
            GateRefusal::ShellNeedsUnrestricted | GateRefusal::SessionBelowTool
        ),
        still_connecting,
    })
}

/// Absolute local time plus a relative offset, e.g. `Wed 2026-08-12 08:57 +02:00 (in 17h 35m)`.
///
/// Both halves earn their place: the absolute form is what the user can check against a calendar,
/// and the relative form is what catches a timing that parsed successfully but means something
/// other than intended. A model that writes `0 9 * * 1-5` believing it fires "in a few minutes"
/// sees `in 17h 35m` and can correct itself before the user ever finds out.
fn describe_fire_time(at: chrono::DateTime<Utc>) -> String {
    let delta = at - Utc::now();
    let relative = match delta.to_std() {
        Ok(std) => format!(
            "in {}",
            humantime_serde::re::humantime::format_duration(std::time::Duration::from_secs(
                std.as_secs()
            ))
        ),
        // Negative: the instant has already passed, which the scheduler will treat as due.
        Err(_) => "overdue".to_string(),
    };
    format!(
        "{} ({})",
        meka_base::text::format_timestamp(at, meka_base::text::Precision::WeekdayMinutes),
        relative
    )
}

pub(super) struct ScheduleCreateTool {
    /// The registry this tool is in, which says what the session's agent reaches and so what a
    /// gate it sets may name.
    pub(crate) registry: RegistryHandle,
    /// The dispatcher a tool gate resolves against, for the `[Scheduled]` reporting; `None` where
    /// the host has none.
    pub(crate) gate_tools: Option<Arc<dyn meka_base::schedule::GateTools>>,
    pub(crate) store: Store,
    pub(crate) site: crate::session::ToolSite,
    pub(crate) config: ResolvedScheduleConfig,
}

#[async_trait]
impl Tool for ScheduleCreateTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "schedule_create".to_string(),
            description: "Schedule a self-contained prompt for this session. Give exactly one of `at`, `every`, or `cron`. A fire arrives as a message in this conversation: a running turn reads it at its next pause, and an idle session gets a turn for it. A running scheduler must serve the session for the schedule to fire; a saved schedule alone does not keep Meka running. Write the prompt as an unattended instruction, including the context it needs.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "What to do when the schedule fires. Self-contained: the \
                                        conversation that created it may be long gone."
                    },
                    "at": {
                        "type": "string",
                        "description": "One-shot. Either a duration from now ('20m', '2h', \
                                        '1h 30m') or an RFC 3339 timestamp. Note 'm' is minutes \
                                        and 'M' is months. Fires once, then deletes itself."
                    },
                    "every": {
                        "type": "string",
                        "description": "Recurring fixed interval ('30m', '1h', '1d'). Runs until \
                                        canceled."
                    },
                    "cron": {
                        "type": "string",
                        "description": "Recurring 5-field cron expression, read in `timezone` \
                                        ('0 9 * * 1-5' = 09:00 on weekdays). No seconds field."
                    },
                    "timezone": {
                        "type": "string",
                        "description": timezone_description()
                    },
                    "gate": {
                        "type": "object",
                        "description": "Optional. Check something first and fire only if it says \
                                        something happened. Turns an expensive poll into a cheap \
                                        one, so a short `every` becomes affordable.",
                        "properties": {
                            "check": {
                                "type": "object",
                                "description": "What to run. Either {\"command\": \"...\"} for a \
                                                shell command, which needs `unrestricted` because \
                                                it runs unsandboxed, or {\"tool\": \"name\", \
                                                \"arguments\": {...}} to call a read-only tool, \
                                                which needs only what that tool needs. Prefer the \
                                                tool form when one exists: it is available at lower \
                                                permission and returns structured data you can \
                                                point `when.at` into.",
                                "properties": {
                                    "command": {"type": "string"},
                                    "tool": {"type": "string"},
                                    "arguments": {"type": "object"}
                                }
                            },
                            "when": {
                                "default": "changed",
                                "description": "What counts as 'something happened'. \"changed\" \
                                                (default) fires when the whole result differs from \
                                                last time. \"succeeded\" fires while the command \
                                                exits 0 or the tool call does not error. \
                                                {\"matches\": \"regex\"} fires when the result \
                                                matches. {\"at\": \"/json/pointer\", \"is\": \
                                                \"not_empty\"|\"empty\"|\"changed\"} judges one \
                                                field. Use `at` for anything returning JSON: a \
                                                result carrying a timestamp or an id differs on \
                                                every call, so \"changed\" over the whole of it \
                                                fires every tick and costs the turns the gate is \
                                                meant to save."
                            }
                        },
                        "required": ["check"]
                    }
                },
                "required": ["prompt"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    /// What [`refusal_at`] answers for the schedule `input` asks for, as `execute` words it: the
    /// level, then a gate, which the level, the arguments and the tools of this process and of this
    /// session decide and no approval lifts. Arguments that do not read are `execute`'s to refuse,
    /// as they are at any level.
    async fn refusal_at_level(
        &self,
        level: Permission,
        input: &serde_json::Value,
    ) -> Option<ToolOutput> {
        let new = self.arguments(input).ok()?;
        let probe = new.gate.as_ref().map(|(probe, _)| probe);
        refusal_at(
            level,
            probe,
            self.gate_tools.as_deref(),
            Some(&self.registry),
        )
        .map(|refusal| ToolOutput::from_error(&worded(refusal)))
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let new = self.arguments(&input)?;
        let schedule = plant(
            &self.store,
            self.site.permission.get(),
            self.gate_tools.as_deref(),
            Some(&self.registry),
            self.config.max_schedules,
            new,
        )
        .await
        .map_err(worded)?;

        let short_id = schedule.short_id();
        let timing = schedule.timing.describe();
        let next_fire = schedule.next_fire_at.to_rfc3339();
        tracing::info!("schedule {short_id} ({timing}), next fire {next_fire}");

        let mut summary = format!(
            "Created schedule {} ({}). Next fire: {}.",
            schedule.short_id(),
            schedule.timing.describe(),
            describe_fire_time(schedule.next_fire_at)
        );
        if schedule.gate.is_some() {
            summary.push_str(" Gated: it fires only when the gate says so.");
        }
        summary.push_str(&format!(
            " Cancel with schedule_cancel(\"{}\").",
            schedule.short_id()
        ));
        Ok(ToolOutput::text(summary, false))
    }
}

impl ScheduleCreateTool {
    /// The schedule `input` asks for on this session, read alike by `execute` and
    /// `refusal_at_level`.
    fn arguments(&self, input: &serde_json::Value) -> Result<NewSchedule> {
        let tool_name = "schedule_create";
        let session = resolve_session_id(&self.site.session_id, tool_name)?;
        let prompt = require_str(input, "prompt", tool_name)?;
        let timing = parse_timing(input, self.store.clock().now(), tool_name)?;
        let gate = parse_gate(input, tool_name)?;
        Ok(NewSchedule {
            session,
            prompt,
            timing,
            gate,
        })
    }
}

/// The gate `input` asks for, what it checks and when it says something happened, which [`plant`]
/// judges at the session's level.
fn parse_gate(
    input: &serde_json::Value,
    tool_name: &str,
) -> Result<Option<(GateProbe, GatePredicate)>> {
    let Some(raw) = optional_object(input, "gate", tool_name)? else {
        return Ok(None);
    };
    let refuse = |message: String| MekaError::ToolExecution {
        tool_name: tool_name.to_string(),
        message,
    };
    let probe = GateProbe::parse_request(raw.get("check")).map_err(refuse)?;
    let predicate = GatePredicate::parse_request(raw.get("when")).map_err(refuse)?;
    Ok(Some((probe, predicate)))
}

/// `refusal`, one [`plant`] answers, as `schedule_create` tells the model of it: in the tool's
/// words, each with what the model can do about it. Any other error is the call's as it is.
fn worded(refusal: MekaError) -> MekaError {
    let message = match refusal {
        // The model cannot raise the level; the person it works for can.
        MekaError::UnattendedWorkRefused { level } => format!(
            "this session is at `{level}`, where no tool runs, so a schedule on it would never \
             fire. Ask the user to raise the session's level if the task needs one."
        ),
        MekaError::GateNotAuthorized { detail, .. } => format!(
            "{detail}. Create the schedule without `gate` and check the condition inside the \
             prompt instead."
        ),
        // The one `Usage` `plant` answers.
        MekaError::Usage(_) => {
            "that time has no next occurrence. A one-shot time must be in the future.".to_string()
        }
        MekaError::ScheduleLimitReached { existing } => format!(
            "this session already has {existing} schedules (the limit). Cancel one with \
             schedule_cancel first."
        ),
        other => return other,
    };
    MekaError::ToolExecution {
        tool_name: "schedule_create".to_string(),
        message,
    }
}

/// The timing the tool input names, read by the one rule every door that creates a schedule uses.
fn parse_timing(
    input: &serde_json::Value,
    now: chrono::DateTime<Utc>,
    tool_name: &str,
) -> Result<Timing> {
    Timing::parse_request(
        optional_str(input, "at", tool_name)?,
        optional_str(input, "every", tool_name)?,
        optional_str(input, "cron", tool_name)?,
        optional_str(input, "timezone", tool_name)?,
        now,
    )
    .map_err(|message| MekaError::ToolExecution {
        tool_name: tool_name.to_string(),
        message,
    })
}

/// What `timezone` says, naming the machine's zone so the model knows what a pattern without one
/// is read in.
fn timezone_description() -> String {
    match meka_base::schedule::machine_zone_name() {
        Some(name) => {
            format!("IANA time zone a `cron` pattern is read in. Default: the machine's, {name}.")
        }
        None => "IANA time zone a `cron` pattern is read in. Default: the machine's.".to_string(),
    }
}

pub(super) struct ScheduleListTool {
    /// Carried only to resolve a gate's tool when reporting whether the gate can still fire;
    /// `None` where the host has no dispatcher.
    pub(crate) gate_tools: Option<Arc<dyn meka_base::schedule::GateTools>>,
    pub(crate) context: ScheduleContext,
}

#[async_trait]
impl Tool for ScheduleListTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "schedule_list".to_string(),
            description: "List this session's schedules, with their next fire times, \
                gates, and full prompts. Your per-turn context already carries a short index, so \
                reach for this when you need a schedule's exact prompt or gate check."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {}
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let session_id = resolve_session_id(&self.context.site.session_id, "schedule_list")?;
        let schedules = self
            .context
            .store
            .schedule_store()
            .list_schedules(session_id)
            .await?;
        if schedules.is_empty() {
            return Ok(ToolOutput::text(
                "No schedules in this session.".to_string(),
                false,
            ));
        }

        let mut rendered = String::new();
        for schedule in &schedules {
            rendered.push_str(&format!(
                "{} ({})\n  next: {}\n",
                schedule.short_id(),
                schedule.timing.describe(),
                describe_fire_time(schedule.next_fire_at)
            ));
            if let Some(fired) = schedule.last_fired_at {
                rendered.push_str(&format!(
                    "  last fired: {}\n",
                    meka_base::text::format_timestamp(fired, meka_base::text::Precision::Minutes)
                ));
            }
            if let Some(gate) = &schedule.gate {
                // `detail`, not `summary`: this is the surface the model authored the schedule on,
                // and it cannot otherwise read back the arguments it wrote.
                rendered.push_str(&format!(
                    "  gate ({}): {}\n",
                    gate.predicate.summary(),
                    gate.probe.detail()
                ));
            }
            // A held schedule and a healthy one look identical without this line: both simply never
            // fire, and `last fired` is absent for a brand-new schedule too. Outside the `gate`
            // branch because an ungated schedule on a session at `none` is held as well. Reported
            // to the model because it can act on it: `schedule_cancel` needs only `read`.
            if let Some(reason) = meka_base::schedule::schedule_withheld_reason(
                self.context.store.scheduler_memory(),
                schedule,
                self.context.site.permission.get(),
                self.gate_tools.as_deref(),
            ) {
                rendered.push_str(&format!("  NOT FIRING: {reason}\n"));
            }
            rendered.push_str(&format!("  prompt: {}\n", schedule.prompt));
        }
        Ok(ToolOutput::text(rendered, false))
    }
}

pub(super) struct ScheduleCancelTool {
    pub(crate) context: ScheduleContext,
    pub(crate) schedules: Arc<dyn Schedules>,
}

#[async_trait]
impl Tool for ScheduleCancelTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "schedule_cancel".to_string(),
            description: "Cancel a schedule so it stops firing. Takes the id from \
                schedule_create or schedule_list; a unique prefix is enough."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Schedule id, or any unique prefix of one."
                    }
                },
                "required": ["id"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let tool_name = "schedule_cancel";
        let session_id = resolve_session_id(&self.context.site.session_id, tool_name)?;
        let id = require_str(&input, "id", tool_name)?;

        match self.schedules.cancel(session_id, &id).await? {
            Some(canceled) => {
                let canceled_id = &canceled.id;
                tracing::info!("canceled schedule {canceled_id}");
                // The fire the schedule had waiting went with it, and whoever follows the session
                // was told an item was queued.
                for changed in canceled.withdrawn {
                    context
                        .events
                        .emit(meka_base::ports::EngineEvent::InboxWithdrawn {
                            item_id: changed.item.id,
                        })
                        .await;
                }
                // By `get`, as `Schedule::short_id` words one: the row is gone already, and a
                // stored id this build did not write may hold a character across the cut.
                Ok(ToolOutput::text(
                    format!(
                        "Canceled schedule {}.",
                        canceled_id
                            .get(..meka_base::text::ID_PREFIX)
                            .unwrap_or(canceled_id)
                    ),
                    false,
                ))
            }
            None => Ok(ToolOutput::text(
                format!(
                    "No schedule matching '{id}' in this session. Use schedule_list to see \
                     what is there."
                ),
                false,
            )),
        }
    }
}

/// Build the three tools for `registry`, `schedule_cancel` canceling through `schedules`. Kept here
/// so the crate's root does not need to know their field shapes.
pub(super) fn build(
    store: Store,
    site: crate::session::ToolSite,
    config: ResolvedScheduleConfig,
    registry: RegistryHandle,
    gate_tools: Option<Arc<dyn meka_base::schedule::GateTools>>,
    schedules: Arc<dyn Schedules>,
) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ScheduleCreateTool {
            registry,
            gate_tools: gate_tools.clone(),
            store: store.clone(),
            config,
            site: site.clone(),
        }),
        Arc::new(ScheduleListTool {
            gate_tools,
            context: ScheduleContext {
                store: store.clone(),
                site: site.clone(),
            },
        }),
        Arc::new(ScheduleCancelTool {
            context: ScheduleContext { store, site },
            schedules,
        }),
    ]
}

#[cfg(test)]
mod tests;
