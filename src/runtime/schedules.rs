//! The schedules of every session, the door a host reaches them by, and the port `schedule_cancel`
//! cancels through in a session of the runtime.
//!
//! A cancel withdraws the fires its schedule had waiting, in the transaction that removes the row
//! ([`meka_store::schedule::ScheduleStore::delete_schedule`]), and each fire is told once, as the
//! cancel left it: by its session in the order of its own writes when the session is resident
//! here, through the sink when the cancel is a tool's, and on the process stream otherwise.

use std::{collections::HashMap, future::Future, sync::Arc};

use async_trait::async_trait;
use meka_base::{
    error::{MekaError, Result},
    permission::Permission,
    schedule::{Gate, GatePredicate, GateProbe, GateRefusal, Schedule, Timing, Withheld},
};
use meka_store::{
    SpawnTerms, Store,
    schedule::{CanceledSchedule, ScheduleCreation},
};
use uuid::Uuid;

use super::{
    catalog::whose,
    event::InboxChange,
    handle::{Pending, answer_later, reply},
    process::Runtime,
    sink::Sink,
    stream::ProcessEvent,
};
use crate::scheduler::{SessionLookup, live_permission};

/// A schedule a host asks for, its timing and its gate read by the parsers every door shares.
#[derive(Debug, Clone)]
pub(crate) struct NewSchedule {
    pub(crate) session: Uuid,
    pub(crate) prompt: String,
    pub(crate) timing: Timing,
    pub(crate) gate: Option<(GateProbe, GatePredicate)>,
}

/// A schedule as a listing shows it, with whether it can fire at its session's level now.
#[derive(Debug, Clone)]
pub(crate) struct ListedSchedule {
    pub(crate) schedule: Schedule,
    /// Its session's level, as the fire door reads it; none when it could not be read.
    pub(crate) level: Option<Permission>,
    pub(crate) withheld: Withheld,
}

impl Runtime {
    /// The schedules of every session, resident here or not.
    pub(crate) fn schedules(&self) -> Schedules {
        Schedules {
            runtime: self.clone(),
        }
    }
}

/// The door for schedules. Every operation answers with a [`Pending`], sent when it is called.
#[derive(Clone)]
pub(crate) struct Schedules {
    runtime: Runtime,
}

impl Schedules {
    /// Plant `new` on its session, refused as `POST /v1/schedules` refuses it today but for its
    /// token's scope, which is HTTP's: nowhere it could fire, a blank prompt, no such session, a
    /// sub-agent's, a level at which no tool runs, a gate the level or this process's tools do
    /// not let run, no next occurrence, and a session at its limit. Tells nothing: the sweep finds
    /// it at its next poll.
    pub(crate) fn create(&self, new: NewSchedule) -> Pending<Schedule> {
        let runtime = self.runtime.clone();
        answered(async move {
            let assembly = runtime.assembly();
            let config = &assembly.config.schedule;
            if !config.enabled {
                return Err(MekaError::SchedulingDisabled);
            }
            if meka_base::text::is_blank(&new.prompt) {
                return Err(MekaError::EmptyPrompt);
            }
            let store = &assembly.store;
            let id = new.session;
            let summary = store
                .session_info(id)
                .await?
                .ok_or(MekaError::SessionNotFound(id))?;
            if let Some(terms) = store.spawn_terms(id).await? {
                return Err(spawned_schedule_refusal(id, &terms));
            }
            let level = match runtime.lookup(id).and_then(|(_, live)| live.settings) {
                Some(settings) => settings.level,
                None => live_permission(SessionLookup::Read(Some(&summary)), config, id),
            };
            if !level.allows_unattended_work() {
                return Err(MekaError::UnattendedWorkRefused {
                    level: level.to_string(),
                });
            }
            let gate = match new.gate {
                None => None,
                Some((probe, predicate)) => {
                    let tools = assembly.gate_tools.as_deref();
                    if let Err(refusal) =
                        meka_base::schedule::gate_probe_is_authorized(&probe, level, tools)
                    {
                        let still_connecting = matches!(refusal, GateRefusal::ToolUnavailable)
                            && tools
                                .is_some_and(|tools| tools.is_still_connecting(&probe.summary()));
                        return Err(MekaError::GateNotAuthorized {
                            detail: refusal.explain(&probe, level),
                            the_level_lifts_it: matches!(
                                refusal,
                                GateRefusal::ShellNeedsUnrestricted | GateRefusal::SessionBelowTool
                            ),
                            still_connecting,
                        });
                    }
                    // The level is recorded so the fire door checks it again when the probe runs.
                    Some(Gate {
                        probe,
                        predicate,
                        last_output: None,
                        permission: level,
                    })
                }
            };
            let now = store.clock().now();
            let next_fire_at = new.timing.next_after(now).ok_or_else(|| {
                MekaError::Usage(
                    "that time has no next occurrence; a one-shot time must be in the future"
                        .to_string(),
                )
            })?;
            let schedule = Schedule {
                id: Uuid::new_v4().to_string(),
                session_id: id,
                timing: new.timing,
                prompt: new.prompt,
                gate,
                created_at: now,
                last_fired_at: None,
                next_fire_at,
                attempts: 0,
            };
            if let ScheduleCreation::AtCapacity { existing } = store
                .schedule_store()
                .create_schedule(&schedule, config.max_schedules)
                .await?
            {
                return Err(MekaError::ScheduleLimitReached { existing });
            }
            Ok(schedule)
        })
    }

    /// Session `session`'s schedules, or every session's, each with whether it can fire.
    pub(crate) fn list(&self, session: Option<Uuid>) -> Pending<Vec<ListedSchedule>> {
        let runtime = self.runtime.clone();
        answered(async move {
            let schedules = runtime.assembly().store.schedule_store();
            let listed = match session {
                Some(session) => schedules.list_schedules(session).await?,
                None => schedules.list_all_schedules().await?,
            };
            Ok(with_levels(&runtime, listed).await)
        })
    }

    /// The schedule whose id `prefix` begins, in `within`'s schedules or in every session's.
    pub(crate) fn show(&self, prefix: &str, within: Option<Uuid>) -> Pending<ListedSchedule> {
        let runtime = self.runtime.clone();
        let prefix = prefix.to_string();
        answered(async move {
            let schedules = runtime.assembly().store.schedule_store();
            let not_found = || MekaError::ScheduleNotFound { id: prefix.clone() };
            let id = schedules
                .resolve_schedule_id(&prefix, within)
                .await?
                .ok_or_else(not_found)?;
            let session = schedules
                .schedule_session(&id)
                .await?
                .and_then(|session| Uuid::parse_str(&session).ok())
                .ok_or_else(not_found)?;
            let schedule = schedules
                .list_schedules(session)
                .await?
                .into_iter()
                .find(|schedule| schedule.id == id)
                .ok_or_else(not_found)?;
            with_levels(&runtime, vec![schedule])
                .await
                .pop()
                .ok_or_else(not_found)
        })
    }

    /// Cancel the schedule whose id `prefix` begins, in `within`'s schedules or in every session's,
    /// with the fires it had waiting. Through its session's task when the session is resident
    /// here, so each fire is told after any change a turn's write made to it; under a claim on the
    /// session otherwise, never its lock, so a session another process holds has its schedule
    /// canceled as today, each fire announced on this process's stream. A schedule gone by the time
    /// of its delete is [`MekaError::ScheduleNotFound`], and nothing is told.
    pub(crate) fn cancel(&self, prefix: &str, within: Option<Uuid>) -> Pending<CanceledSchedule> {
        let runtime = self.runtime.clone();
        let prefix = prefix.to_string();
        answered(async move {
            let schedules = runtime.assembly().store.schedule_store();
            let id = schedules
                .resolve_schedule_id(&prefix, within)
                .await?
                .ok_or(MekaError::ScheduleNotFound { id: prefix })?;
            let gone = |id: &str| MekaError::ScheduleNotFound { id: id.to_string() };
            let Some(owner) = schedules.schedule_session(&id).await? else {
                return Err(gone(&id));
            };
            // A row that names no session, which only damage leaves: canceled, with nobody to
            // tell.
            let Ok(session) = Uuid::parse_str(&owner) else {
                return schedules
                    .delete_schedule(&id)
                    .await?
                    .ok_or_else(|| gone(&id));
            };
            let sent = id.clone();
            let announcing = runtime.clone();
            runtime
                .catalog()
                .edit(
                    session,
                    move |handle| handle.cancel_schedule(sent.clone()),
                    move |catalog, claim| async move {
                        let _claim = claim;
                        let whose = whose(catalog.store(), session).await?;
                        #[cfg(test)]
                        catalog.held_dormant(session).await;
                        let canceled = catalog
                            .store()
                            .schedule_store()
                            .delete_schedule(&id)
                            .await?
                            .ok_or_else(|| gone(&id))?;
                        for changed in canceled.withdrawn.iter().cloned() {
                            if let Some(change) = InboxChange::when_its_state_changed(changed) {
                                announcing.announce(ProcessEvent::Inbox {
                                    session,
                                    whose,
                                    change,
                                });
                            }
                        }
                        Ok(canceled)
                    },
                )
                .await
        })
    }
}

/// Each of `schedules` with whether it can fire: at its session's level, read once a session, and
/// against the tools this process can reach.
async fn with_levels(runtime: &Runtime, schedules: Vec<Schedule>) -> Vec<ListedSchedule> {
    let assembly = runtime.assembly();
    let mut levels: HashMap<Uuid, Option<Permission>> = HashMap::new();
    let mut listed = Vec::with_capacity(schedules.len());
    for schedule in schedules {
        let level = match levels.get(&schedule.session_id) {
            Some(level) => *level,
            None => {
                let level = level_of(runtime, schedule.session_id).await;
                levels.insert(schedule.session_id, level);
                level
            }
        };
        let withheld = meka_base::schedule::schedule_withheld(
            assembly.store.scheduler_memory(),
            &schedule,
            level,
            assembly.gate_tools.as_deref(),
        );
        listed.push(ListedSchedule {
            schedule,
            level,
            withheld,
        });
    }
    listed
}

/// The level session `session` holds now: what it shows when resident here, and otherwise what
/// its row says as the fire door reads it; none when its row cannot be read.
async fn level_of(runtime: &Runtime, session: Uuid) -> Option<Permission> {
    if let Some(settings) = runtime.lookup(session).and_then(|(_, live)| live.settings) {
        return Some(settings.level);
    }
    let assembly = runtime.assembly();
    match assembly.store.session_info(session).await {
        Ok(summary) => Some(live_permission(
            SessionLookup::Read(summary.as_ref()),
            &assembly.config.schedule,
            session,
        )),
        Err(error) => {
            tracing::debug!("failed to read session {session}: {error}");
            None
        }
    }
}

/// What a schedule for session `id`, spawned on `terms`, is refused with: a schedule is a root
/// session's, and nothing outside its parent's call runs a sub-agent.
fn spawned_schedule_refusal(id: Uuid, terms: &SpawnTerms) -> MekaError {
    let remedy = match terms.parent {
        Some(parent) => {
            format!(", which runs it only while waiting on it; create the schedule on '{parent}'")
        }
        None => ", so nothing here can fire a schedule on it".to_string(),
    };
    MekaError::SessionNotDrivable(format!("{}{remedy}", terms.describe(id)))
}

/// The answer `work` gives, worked out on a task of its own.
fn answered<T: Send + 'static>(
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Pending<T> {
    let (answer, pending) = answer_later();
    tokio::spawn(async move { reply(answer, work.await) });
    pending
}

// The port.

/// `schedule_cancel` in a session of the runtime: the cancel made in the sink's write order, and
/// the fires it withdrew sent as that write's rows, so the session tells each once, behind every
/// change a write of its turn made to it.
pub(crate) struct SessionSchedules {
    sink: Arc<Sink>,
    store: Store,
}

impl SessionSchedules {
    pub(crate) fn new(sink: Arc<Sink>, store: Store) -> Self {
        Self { sink, store }
    }
}

#[async_trait]
impl meka_tools::schedule::Schedules for SessionSchedules {
    async fn cancel(&self, session: Uuid, prefix: &str) -> Result<Option<CanceledSchedule>> {
        let schedules = self.store.schedule_store();
        self.sink
            .ordered_write(async move {
                let canceled = schedules.cancel_schedule(session, prefix).await?;
                let withdrawn = canceled
                    .as_ref()
                    .map(|canceled| canceled.withdrawn.clone())
                    .unwrap_or_default();
                Ok((canceled, withdrawn))
            })
            .await
    }
}

#[cfg(test)]
mod tests;
