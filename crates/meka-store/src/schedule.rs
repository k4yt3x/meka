//! Schedules and their claims: the `schedules` table.

use meka_base::schedule::*;

use super::*;

/// What creating a schedule did: the row is in, or the session already holds as many as the cap
/// allows and nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleCreation {
    Created,
    AtCapacity { existing: usize },
}

/// What a cancel removed: the schedule, and the fire it had waiting, which nothing will read now.
/// A host with a feed says the withdrawal on it, as it says any other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanceledSchedule {
    /// The schedule's whole id.
    pub id: String,
    /// The session the schedule was on, or `None` when the row named it by something that is no
    /// id, which only a hand edit or damage leaves.
    pub(crate) session_id: Option<uuid::Uuid>,
    /// The inbox items withdrawn with it, each as it was and as the cancel left it; one whose row
    /// does not read is withdrawn and not named.
    pub withdrawn: Vec<super::inbox::ChangedItem>,
}

/// Scheduling's slice of the session database, handed out by
/// [`crate::Store::schedule_store`].
#[derive(Clone)]
pub struct ScheduleStore {
    pub(crate) connection: std::sync::Arc<super::connection::Connection>,
    memory: std::sync::Arc<SchedulerMemory>,
    clock: meka_base::clock::Clock,
}
/// The ids of schedules a listing could not decode and has already warned about, per process.
static UNREADABLE_SCHEDULES_WARNED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

impl ScheduleStore {
    /// A handle on the table over `connection`, sharing the scheduler's memory of held schedules
    /// and stamping by `clock`.
    pub(crate) fn new(
        connection: std::sync::Arc<super::connection::Connection>,
        memory: std::sync::Arc<SchedulerMemory>,
        clock: meka_base::clock::Clock,
    ) -> Self {
        Self {
            connection,
            memory,
            clock,
        }
    }

    /// Persist a new schedule, unless the session already holds `max_schedules`, in which case
    /// nothing is written. The count and the insert are one immediate transaction: two creates
    /// racing for the last slot cannot both find it free, whatever their doors counted ahead of
    /// the call. The caller owns computing `next_fire_at` from the schedule's anchor (see
    /// `Schedule::anchor`).
    pub async fn create_schedule(
        &self,
        schedule: &Schedule,
        max_schedules: usize,
    ) -> meka_base::error::Result<ScheduleCreation> {
        let id = schedule.id.clone();
        let session_id = schedule.session_id.to_string();
        let kind = schedule.timing.kind_str().to_string();
        let spec = schedule.timing.spec();
        let timezone = schedule.timing.timezone().map(str::to_string);
        let prompt = schedule.prompt.clone();
        let gate_kind = schedule
            .gate
            .as_ref()
            .map(|gate| gate.probe.kind_str().to_string());
        let gate_spec_json = schedule.gate.as_ref().map(|gate| gate.spec());
        let gate_last_output = schedule
            .gate
            .as_ref()
            .and_then(|gate| gate.last_output.clone());
        let gate_permission = schedule
            .gate
            .as_ref()
            .map(|gate| gate.permission.to_string());
        let created_at = schedule.created_at.to_rfc3339();
        let last_fired_at = schedule.last_fired_at.map(|at| at.to_rfc3339());
        let next_fire_at = schedule.next_fire_at.to_rfc3339();

        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let existing = transaction.query_row(
                    "SELECT count(*) FROM schedules WHERE session_id = ?1",
                    rusqlite::params![session_id],
                    |row| row.get::<_, i64>(0),
                )?;
                let existing = usize::try_from(existing).unwrap_or(usize::MAX);
                if existing >= max_schedules {
                    return Ok(ScheduleCreation::AtCapacity { existing });
                }
                transaction.execute(
                    "INSERT INTO schedules (id, session_id, kind, spec, prompt, gate_kind, \
                     gate_spec_json, gate_last_output, gate_permission, created_at, \
                     last_fired_at, next_fire_at, timezone) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    rusqlite::params![
                        id,
                        session_id,
                        kind,
                        spec,
                        prompt,
                        gate_kind,
                        gate_spec_json,
                        gate_last_output,
                        gate_permission,
                        created_at,
                        last_fired_at,
                        next_fire_at,
                        timezone
                    ],
                )?;
                transaction.commit()?;
                Ok(ScheduleCreation::Created)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to create schedule: {error}")))
    }

    /// Every schedule belonging to one session, soonest first.
    pub async fn list_schedules(
        &self,
        session_id: uuid::Uuid,
    ) -> meka_base::error::Result<Vec<Schedule>> {
        self.query_schedules(
            format!(
                "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE session_id = ?1 \
                 ORDER BY next_fire_at ASC"
            ),
            vec![session_id.to_string()],
        )
        .await
    }

    /// Every schedule in the database, soonest first. Backs `meka schedule list` and `meka schedule
    /// show`, which work from a schedule id and so cannot ask the caller which session to look in.
    pub async fn list_all_schedules(&self) -> meka_base::error::Result<Vec<Schedule>> {
        self.query_schedules(
            format!("SELECT {SCHEDULE_COLUMNS} FROM schedules ORDER BY next_fire_at ASC"),
            Vec::new(),
        )
        .await
    }

    /// Every schedule across all sessions whose `next_fire_at` has passed, soonest first. The
    /// scheduler's per-tick query; served by `idx_schedules_next_fire_at`.
    pub async fn list_due_schedules(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> meka_base::error::Result<Vec<Schedule>> {
        self.query_schedules(
            format!(
                "SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE next_fire_at <= ?1 AND {} \
                 ORDER BY next_fire_at ASC",
                no_live_claim("?1")
            ),
            vec![now.to_rfc3339()],
        )
        .await
    }

    /// Shared row decoder. A row that fails to decode (hand-edited spec, a `kind` from a future
    /// version) is skipped with a warning rather than failing the whole query: one bad row must not
    /// stop every other schedule in the database from firing.
    /// Every listing decodes every row, on every poll; the schedules already warned about, so the
    /// warning is said once per process rather than once per poll.
    pub(crate) async fn query_schedules(
        &self,
        sql: String,
        params: Vec<String>,
    ) -> meka_base::error::Result<Vec<Schedule>> {
        let rows: Vec<ScheduleRow> = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(&sql)?;
                let rows = statement
                    .query_map(rusqlite::params_from_iter(params.iter()), |row| {
                        Ok(ScheduleRow {
                            id: row.get(0)?,
                            session_id: row.get(1)?,
                            kind: row.get(2)?,
                            spec: row.get(3)?,
                            prompt: row.get(4)?,
                            gate_kind: row.get(5)?,
                            gate_spec_json: row.get(6)?,
                            gate_last_output: row.get(7)?,
                            gate_permission: row.get(8)?,
                            created_at: row.get(9)?,
                            last_fired_at: row.get(10)?,
                            next_fire_at: row.get(11)?,
                            attempts: row.get::<_, i64>(12)?.max(0) as u32,
                            timezone: row.get(13)?,
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to load schedules: {error}")))?;

        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id = row.id.clone();
                row.decode()
                    .inspect_err(|error| {
                        // Once per schedule per process: every scheduler poll in every process
                        // lists the schedules, and a row that never decodes would otherwise warn
                        // every five seconds for as long as it stood.
                        if meka_base::sync::lock(&UNREADABLE_SCHEDULES_WARNED).insert(id.clone()) {
                            tracing::warn!(
                                "skipping unreadable schedule {id}: {error}; cancel it by \
                                 id with `meka schedule cancel`"
                            );
                        } else {
                            tracing::debug!("skipping unreadable schedule {id}: {error}");
                        }
                    })
                    .ok()
            })
            .collect())
    }

    /// The full ids `id_prefix` names: in one session's schedules when `session` names one (the
    /// tool and the screen, which answer inside one conversation), in every session's when it does
    /// not (`meka schedule cancel`, where the operator has an id and no session). An unusable
    /// prefix names nothing, so a blank one cannot reach every schedule.
    ///
    /// Read from the column rather than the decoded listing: a row this build cannot decode is
    /// skipped by every listing, and a schedule nobody can list must still be a schedule somebody
    /// can cancel, or it warns on every poll and keeps its session out of retention for good.
    pub(crate) async fn schedule_ids_matching(
        &self,
        id_prefix: &str,
        session: Option<uuid::Uuid>,
    ) -> meka_base::error::Result<Vec<String>> {
        if !meka_base::text::is_usable_id_prefix(id_prefix) {
            return Ok(Vec::new());
        }
        let wanted = meka_base::text::id_prefix_for_matching(id_prefix);
        let session = session.map(|session| session.to_string());
        let mut ids: Vec<String> = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(
                    "SELECT id FROM schedules WHERE ?1 IS NULL OR session_id = ?1 ORDER BY id",
                )?;
                let ids = statement
                    .query_map([session], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to list schedule ids: {error}"))
            })?;
        ids.retain(|id| id.starts_with(&wanted));
        Ok(ids)
    }

    /// The one schedule whose id `id_prefix` begins, in `session`'s schedules or in every
    /// session's, as [`Self::schedule_ids_matching`] reads them; `None` when it begins none. A
    /// prefix that begins several is [`MekaError::AmbiguousScheduleId`], naming two, rather than an
    /// arbitrary pick.
    pub async fn resolve_schedule_id(
        &self,
        id_prefix: &str,
        session: Option<uuid::Uuid>,
    ) -> meka_base::error::Result<Option<String>> {
        match self
            .schedule_ids_matching(id_prefix, session)
            .await?
            .as_slice()
        {
            [] => Ok(None),
            [id] => Ok(Some(id.clone())),
            [first, second, ..] => Err(MekaError::AmbiguousScheduleId {
                prefix: id_prefix.to_string(),
                matches: vec![first.clone(), second.clone()],
            }),
        }
    }

    /// The session schedule `id`'s row names, as the row holds it; `None` when no row has the id.
    pub async fn schedule_session(&self, id: &str) -> meka_base::error::Result<Option<String>> {
        let id = id.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection
                    .query_row(
                        "SELECT session_id FROM schedules WHERE id = ?1",
                        [id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to read a schedule: {error}")))
    }

    /// Delete a schedule by full or unique-prefix id within `session_id`'s schedules. Returns what
    /// was actually removed, or `None` when nothing matched *or* when the row was gone by the time
    /// the delete ran. An ambiguous prefix is refused ([`Self::resolve_schedule_id`]).
    pub async fn cancel_schedule(
        &self,
        session_id: uuid::Uuid,
        id_prefix: &str,
    ) -> meka_base::error::Result<Option<CanceledSchedule>> {
        let Some(id) = self
            .resolve_schedule_id(id_prefix, Some(session_id))
            .await?
        else {
            return Ok(None);
        };

        // `None` when the row was already gone, not `Some(id)`.
        //
        // The listing above and the `DELETE` below are two statements, and a scheduler sweep can
        // retire the row between them: a one-shot's occurrence retires it, and a session deleted
        // elsewhere takes its schedules with it through the foreign key. Reporting the id
        // regardless tells the agent "Canceled schedule abc12345" about a schedule this call did
        // not cancel, which is the same sentence it gets when it did, and there is no way to tell
        // them apart afterwards, because both end with no such row.
        self.delete_schedule(&id).await
    }

    /// Delete a schedule by exact id, without the prefix resolution [`Self::cancel_schedule`] does.
    ///
    /// `Some` when a row was actually removed. Callers that report an outcome to a person or to the
    /// model must not treat `None` as success: it means something else removed the schedule first,
    /// and saying "canceled" then is a claim about work this call did not do.
    ///
    /// The one door every cancel converges on, so it is where a canceled schedule's waiting fire
    /// is withdrawn, in the transaction that removes the row. The scheduler's own retirements do
    /// not come through here: a spent one-shot's fire is the delivery it was spent on.
    pub async fn delete_schedule(
        &self,
        id: &str,
    ) -> meka_base::error::Result<Option<CanceledSchedule>> {
        // A schedule that no longer exists cannot be held back for permission, and the memory is
        // otherwise only cleared when a schedule is *authorized* again. A schedule canceled while
        // declined would therefore leave its id there for the life of a `meka serve`. Forgetting
        // here keeps the memory bounded by the schedules that exist rather than by every schedule
        // that ever did. This is not the only `DELETE` (`retire_unclaimed` and `close_claim_in`
        // have their own), but both of those forget the schedule themselves, on the path that
        // reaches them.
        self.memory.forget(id);
        let id = id.to_string();
        let now = self.clock.now().to_rfc3339();
        let removed = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                let Some(session_id) = transaction
                    .query_row(
                        "DELETE FROM schedules WHERE id = ?1 RETURNING session_id",
                        rusqlite::params![id],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                else {
                    return Ok(None);
                };
                let withdrawn = super::inbox::withdraw_fires_in(&transaction, &id, &now)?;
                transaction.commit()?;
                Ok(Some((id, session_id, withdrawn)))
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to delete schedule: {error}")))?;
        // Parsed once the cancel has committed: the remedy for a row damaged by hand is to cancel
        // it, so an id that does not parse costs only the announcement that would name it.
        Ok(removed.map(|(id, session_id, withdrawn)| CanceledSchedule {
            id,
            session_id: uuid::Uuid::parse_str(&session_id).ok(),
            withdrawn,
        }))
    }

    /// Take this occurrence for this process, by leasing the row rather than consuming it.
    ///
    /// One shape for both kinds of schedule. Arbitrating by consuming the row instead would need
    /// two: a recurring schedule advances `next_fire_at`, but a one-shot has no next occurrence and
    /// can only be *deleted*, which overloads one piece of state with two facts ("the user still
    /// wants this schedule" and "this occurrence is available"), and a host that stopped between
    /// the delete and the fire's write would lose the reminder with nothing to recover it from.
    ///
    /// A lease separates the facts. `claimed_by` says who is evaluating this occurrence and
    /// `claim_expires_at` says how long that claim is good for; the row itself stays put, so a
    /// cancellation is an unconditional `DELETE` that always wins and a crash expires rather than
    /// erasing. Every write after this one is scoped to `claimed_by`, so a late writer whose lease
    /// has since been taken changes nothing.
    ///
    /// `occurrence` is the value this host read into its due list, so exactly one host can take a
    /// given occurrence. `attempts` counts claims that were never closed, a host that stopped or a
    /// probe that could not answer and left its lease to expire; see [`Schedule::attempts`] and
    /// [`MAX_CLAIM_ATTEMPTS`].
    pub async fn claim_occurrence(
        &self,
        id: &str,
        occurrence: chrono::DateTime<chrono::Utc>,
        owner: &str,
        now: chrono::DateTime<chrono::Utc>,
        until: chrono::DateTime<chrono::Utc>,
    ) -> meka_base::error::Result<bool> {
        let id = id.to_string();
        let occurrence = occurrence.to_rfc3339();
        let owner = owner.to_string();
        let now = now.to_rfc3339();
        let until = until.to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    &format!(
                        "UPDATE schedules \
                         SET claimed_by = ?3, claim_expires_at = ?5, attempts = attempts + 1 \
                         WHERE id = ?1 AND {} AND {}",
                        SAME_OCCURRENCE,
                        no_live_claim("?4")
                    ),
                    rusqlite::params![id, occurrence, owner, now, until],
                )
            })
            .await
            .map(|changed| changed == 1)
            .map_err(|error| MekaError::Database(format!("failed to claim schedule: {error}")))
    }

    /// Give back the lease of each schedule whose gate this process was running when its sweep was
    /// stopped, taking back the attempt that claim counted, for a host on its way out: the schedule
    /// is due again at the next start rather than once `claim_lease` runs out, and leaving is not
    /// counted toward parking it. A lease the sweep left to run out is not among them: that wait is
    /// the backoff of a one-shot whose gate could not be evaluated, or of a fire the store refused,
    /// and given back at every exit it would have the gate tried at every start and the schedule
    /// never parked.
    pub async fn give_back_gates_cut_short(&self) -> meka_base::error::Result<()> {
        let schedule_ids = self.memory.take_gates_cut_short();
        if schedule_ids.is_empty() {
            return Ok(());
        }
        let owner = self.memory.owner().to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(
                    "UPDATE schedules SET claimed_by = NULL, claim_expires_at = NULL, \
                     attempts = max(attempts - 1, 0) WHERE id = ?1 AND claimed_by = ?2",
                )?;
                for schedule_id in &schedule_ids {
                    statement.execute(rusqlite::params![schedule_id, owner])?;
                }
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to give back leases: {error}")))
    }

    /// Close the occurrence without a fire: the gate was asked and said no, or could not be
    /// evaluated, so advance the schedule or retire it, recording `gate_baseline` when the gate
    /// measured one.
    ///
    /// See [`close_claim_in`] for the write and [`ClaimClosed`] for what the outcomes mean; only
    /// one of them is a problem.
    pub async fn complete_claim(
        &self,
        id: &str,
        owner: &str,
        next_fire_at: Option<chrono::DateTime<chrono::Utc>>,
        gate_baseline: Option<&str>,
    ) -> meka_base::error::Result<ClaimClosed> {
        let id = id.to_string();
        let owner = owner.to_string();
        let next_fire_at = next_fire_at.map(|at| at.to_rfc3339());
        let gate_baseline = gate_baseline.map(str::to_string);
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                close_claim_in(
                    connection,
                    &id,
                    &owner,
                    next_fire_at.as_deref(),
                    None,
                    gate_baseline.as_deref(),
                )
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to complete a schedule: {error}")))
    }

    /// Close the occurrence `fire` spends and queue the fire in the inbox of `schedule`'s session,
    /// in one transaction: the close [`Self::complete_claim`] makes, recording `fire.fired_at` as
    /// the schedule's `last_fired_at`, and, only if that took, the item
    /// ([`super::inbox::queue_fire_in`]). A schedule canceled while its gate ran, or a lease
    /// another host has taken since, queues nothing.
    ///
    /// Written once the gate has passed, never before it: until then this host holds a lease and
    /// the row is untouched, so a crash costs a retry rather than the occurrence.
    ///
    /// The fire is noted in the scheduler's memory as told to nobody, inside the write: only the
    /// one that takes the note ([`SchedulerMemory::take_untold_fire`]) may tell it.
    pub async fn queue_fire(
        &self,
        schedule: &Schedule,
        owner: &str,
        next_fire_at: Option<chrono::DateTime<chrono::Utc>>,
        gate_baseline: Option<&str>,
        fire: meka_base::inbox::Fire,
    ) -> meka_base::error::Result<ClaimClosed<super::inbox::QueuedFire>> {
        let id = schedule.id.clone();
        let session_id = schedule.session_id.to_string();
        let body = schedule.prompt.clone();
        let owner = owner.to_string();
        let next_fire_at = next_fire_at.map(|at| at.to_rfc3339());
        let gate_baseline = gate_baseline.map(str::to_string);
        let now = self.clock.now().to_rfc3339();
        let memory = std::sync::Arc::clone(&self.memory);
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                // Immediate, because the read of a waiting fire decides the write.
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let fired_at = fire.fired_at.to_rfc3339();
                let closed = match close_claim_in(
                    &transaction,
                    &id,
                    &owner,
                    next_fire_at.as_deref(),
                    Some(&fired_at),
                    gate_baseline.as_deref(),
                )? {
                    ClaimClosed::Yes(()) => ClaimClosed::Yes(super::inbox::queue_fire_in(
                        &transaction,
                        &session_id,
                        &body,
                        &fire,
                        &now,
                    )?),
                    ClaimClosed::RowGone => ClaimClosed::RowGone,
                    ClaimClosed::LeaseLost => ClaimClosed::LeaseLost,
                };
                // Noted as untold inside this call, never once it has answered: the connection
                // runs one call at a time, so no reader of the row runs before the note is there,
                // where a note the caller wrote after the write is one a reader of the row can
                // miss. Ahead of the commit, so that holds for a reader on any connection.
                if let ClaimClosed::Yes(queued) = &closed {
                    memory.fire_queued(queued.item_id, queued.replaces);
                }
                if let Err(error) = transaction.commit() {
                    if let ClaimClosed::Yes(queued) = &closed {
                        memory.forget_untold_fire(queued.item_id);
                    }
                    return Err(error);
                }
                Ok(closed)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to queue a schedule's fire: {error}"))
            })
    }

    /// Write `next_fire_at` verbatim, bypassing the `to_rfc3339` rendering every real writer goes
    /// through.
    ///
    /// Exists so a test can plant the shape [`SAME_OCCURRENCE`]'s second arm is for. Nothing in
    /// Meka can produce a timestamp in any other form, so without this the fallback would be
    /// unreachable from the test suite and its guarantee would rest on the comment alone.
    #[cfg(any(test, feature = "testing"))]
    pub async fn set_next_fire_at_verbatim_for_test(
        &self,
        id: &str,
        raw: &str,
    ) -> meka_base::error::Result<()> {
        let id = id.to_string();
        let raw = raw.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE schedules SET next_fire_at = ?2 WHERE id = ?1",
                    rusqlite::params![id, raw],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to plant a timestamp: {error}")))
    }

    /// Queue `fire` for `session_id` the way a sweep does, through [`Self::queue_fire`]: a one-shot
    /// of `fire`'s schedule id and `prompt`, due when `fire` was, claimed and spent by the write.
    /// For a test that needs a fire in the inbox and not the sweep that queues one.
    #[cfg(any(test, feature = "testing"))]
    pub async fn queue_fire_for_test(
        &self,
        session_id: uuid::Uuid,
        prompt: &str,
        fire: meka_base::inbox::Fire,
    ) -> meka_base::error::Result<super::inbox::QueuedFire> {
        let schedule = Schedule {
            attempts: 0,
            id: fire.schedule_id.clone(),
            session_id,
            timing: Timing::At(fire.due_at),
            prompt: prompt.to_string(),
            gate: None,
            created_at: fire.due_at,
            last_fired_at: None,
            next_fire_at: fire.due_at,
        };
        self.create_schedule(&schedule, usize::MAX).await?;
        let now = self.clock.now();
        if !self
            .claim_occurrence(
                &schedule.id,
                schedule.next_fire_at,
                "test",
                now,
                now + chrono::Duration::hours(1),
            )
            .await?
        {
            return Err(MekaError::Database("the occurrence is claimed".to_string()));
        }
        match self.queue_fire(&schedule, "test", None, None, fire).await? {
            ClaimClosed::Yes(queued) => Ok(queued),
            closed => Err(MekaError::Database(format!(
                "the fire was not queued: {closed:?}"
            ))),
        }
    }

    /// Drop a schedule nobody is delivering, for the one-shot whose moment passed while Meka was
    /// not running. Returns whether this call is the one that removed it.
    ///
    /// Scoped to the occurrence so that several hosts noticing the same expired schedule produce
    /// one announcement rather than one each.
    pub async fn retire_unclaimed(
        &self,
        id: &str,
        occurrence: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> meka_base::error::Result<bool> {
        let id = id.to_string();
        let occurrence = occurrence.to_rfc3339();
        let now = now.to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    &format!(
                        "DELETE FROM schedules WHERE id = ?1 AND {} AND {}",
                        SAME_OCCURRENCE,
                        no_live_claim("?3")
                    ),
                    rusqlite::params![id, occurrence, now],
                )
            })
            .await
            .map(|changed| changed == 1)
            .map_err(|error| MekaError::Database(format!("failed to retire schedule: {error}")))
    }

    /// Move a schedule to its next occurrence without claiming or delivering it, for a refusal made
    /// before any lease was taken.
    ///
    /// The occurrence is spent because the schedule was *considered*: that is the documented rule
    /// for a gate that says no, and a refusal is the same shape. `last_fired_at` is deliberately
    /// not written, because nothing fired.
    ///
    /// Matching nothing is ordinary here and is not reported: another host advanced the same
    /// occurrence first, or took it while this one was deciding, and either way the occurrence has
    /// moved off the value this host read. That is why this returns `()` where
    /// [`Self::retire_unclaimed`] returns `bool`: there, whether *this* call was the one that
    /// removed the row decides who announces it.
    pub async fn advance_unclaimed(
        &self,
        id: &str,
        occurrence: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
        next_fire_at: chrono::DateTime<chrono::Utc>,
    ) -> meka_base::error::Result<()> {
        let id = id.to_string();
        let occurrence = occurrence.to_rfc3339();
        let now = now.to_rfc3339();
        let next_fire_at = next_fire_at.to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    &format!(
                        "UPDATE schedules SET next_fire_at = ?4 \
                         WHERE id = ?1 AND {} AND {}",
                        SAME_OCCURRENCE,
                        no_live_claim("?3")
                    ),
                    rusqlite::params![id, occurrence, now, next_fire_at],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| MekaError::Database(format!("failed to advance a schedule: {error}")))
    }
}
/// Close this host's claim on an occurrence over `connection`: advance a schedule that lives on to
/// `next_fire_at`, or retire one whose moment is spent (`None`: a one-shot, or a cron pattern with
/// nothing left in range), which is the only place a schedule is deleted by the scheduler rather
/// than by a person. The write [`ScheduleStore::complete_claim`] and [`ScheduleStore::queue_fire`]
/// share.
///
/// `fired_at` is `Some` only for an occurrence that fired. One that was *considered*, which is
/// what a gate saying no amounts to, records none: `last_fired_at` means a fire happened, and
/// recording one for an evaluation would misreport the schedule in every listing and re-anchor an
/// interval schedule on evaluations rather than on fires.
fn close_claim_in(
    connection: &rusqlite::Connection,
    id: &str,
    owner: &str,
    next_fire_at: Option<&str>,
    fired_at: Option<&str>,
    gate_baseline: Option<&str>,
) -> rusqlite::Result<ClaimClosed> {
    if match next_fire_at {
        // `COALESCE` twice, so an evaluation leaves the previous fire time alone rather than
        // clearing it, and an ungated schedule leaves the baseline alone rather than erasing a
        // gate's memory.
        Some(next) => connection.execute(
            "UPDATE schedules SET next_fire_at = ?3, \
             last_fired_at = COALESCE(?4, last_fired_at), \
             gate_last_output = COALESCE(?5, gate_last_output), \
             claimed_by = NULL, claim_expires_at = NULL, attempts = 0 \
             WHERE id = ?1 AND claimed_by = ?2",
            rusqlite::params![id, owner, next, fired_at, gate_baseline],
        ),
        None => connection.execute(
            "DELETE FROM schedules WHERE id = ?1 AND claimed_by = ?2",
            rusqlite::params![id, owner],
        ),
    }? == 1
    {
        return Ok(ClaimClosed::Yes(()));
    }
    // Both statements are scoped to this owner's lease, so a zero count says only "no row
    // carrying my claim", which has two causes that mean opposite things. Asked here, on the
    // failure path only, because the answer decides whether the caller has a problem or has
    // merely been canceled.
    let still_there: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM schedules WHERE id = ?1)",
        rusqlite::params![id],
        |row| row.get(0),
    )?;
    Ok(match still_there {
        true => ClaimClosed::LeaseLost,
        false => ClaimClosed::RowGone,
    })
}
/// What became of an attempt to close out an occurrence, with what closing it produced when it
/// took: nothing for an occurrence that did not fire, the queued fire for one that did.
///
/// Three answers rather than two, because "the write matched nothing" has two causes that mean
/// opposite things and prescribe opposite remedies. Reporting the commoner one would tell a
/// healthy schedule, on every fire, to raise a setting that has nothing to do with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimClosed<Done = ()> {
    /// Written. The occurrence is spent.
    Yes(Done),
    /// The row is gone: the schedule was canceled, or its session deleted, while its gate ran.
    /// Nothing is wrong: there is no occurrence left to close, and a cancellation is meant to win.
    RowGone,
    /// The row is there, under someone else's lease. This one is a problem: the occurrence is
    /// still open, and whoever holds it now evaluates it again.
    LeaseLost,
}
/// The lease half of every availability test: a row is takeable when nothing holds it, or the hold
/// has run out. `now` names the bound parameter carrying the current instant, because the four
/// queries that ask this number their parameters differently.
///
/// One definition because two are what a stale lease exploits. This clause and `claimed_by IS NULL`
/// look interchangeable and are not: nothing clears `claimed_by` except a completion or a fresh
/// claim, so a host that dies holding a lease leaves it set for good. With the due query
/// and [`ScheduleStore::claim_occurrence`] on the expiry but [`ScheduleStore::retire_unclaimed`]
/// and [`ScheduleStore::advance_unclaimed`] (the two paths that move an occurrence *without*
/// taking a lease) on the column, a row with an expired lease is handed out on every sweep and
/// invisible to both, so a one-shot past its grace period is never retired, never fired and never
/// logged, and a recurring schedule refused before its claim never advances.
pub(crate) fn no_live_claim(now: &str) -> String {
    format!("(claimed_by IS NULL OR claim_expires_at IS NULL OR claim_expires_at < {now})")
}
/// The `next_fire_at` half of every claim-scoped `WHERE`, comparing `?2` against the stored column.
///
/// Textual equality is the fast path and is what matches in practice: every writer renders the
/// column with `DateTime::<Utc>::to_rfc3339`, and re-rendering a value parsed back out of it
/// reproduces the same bytes. The `julianday` arm is there so a row that reached the database any
/// other way (a hand-edited timestamp, a `Z` suffix, a non-UTC offset) is still claimable
/// rather than silently unclaimable forever, which is the shape this failure would take: the
/// compare-and-swap would match nothing, on every sweep, and the schedule would simply never fire
/// again with nothing logged. `julianday` returns `NULL` for anything it cannot parse and `NULL =
/// NULL` is not true, so an unreadable timestamp fails closed. It compares instants at millisecond
/// resolution, which cannot conflate two occurrences: `MIN_EVERY` is a second.
pub(crate) const SAME_OCCURRENCE: &str =
    "(next_fire_at = ?2 OR julianday(next_fire_at) = julianday(?2))";
/// The columns every schedule read selects, in the order [`ScheduleRow`] reads them.
const SCHEDULE_COLUMNS: &str = "id, session_id, kind, spec, prompt, gate_kind, gate_spec_json, \
                           gate_last_output, gate_permission, created_at, last_fired_at, \
                           next_fire_at, attempts, timezone";
/// Raw `schedules` row, decoded into a [`Schedule`] outside the database closure so parse
/// failures can be logged and skipped individually.
pub(crate) struct ScheduleRow {
    pub(crate) id: String,
    pub(crate) session_id: String,
    pub(crate) kind: String,
    pub(crate) spec: String,
    pub(crate) prompt: String,
    pub(crate) gate_kind: Option<String>,
    pub(crate) gate_spec_json: Option<String>,
    pub(crate) gate_last_output: Option<String>,
    pub(crate) gate_permission: Option<String>,
    pub(crate) created_at: String,
    pub(crate) last_fired_at: Option<String>,
    pub(crate) next_fire_at: String,
    pub(crate) attempts: u32,
    pub(crate) timezone: Option<String>,
}
impl ScheduleRow {
    /// The row as a [`Schedule`], or what about it did not parse.
    pub(crate) fn decode(self) -> std::result::Result<Schedule, String> {
        let parse_time =
            |text: &str| -> std::result::Result<chrono::DateTime<chrono::Utc>, String> {
                chrono::DateTime::parse_from_rfc3339(text)
                    .map(|at| at.with_timezone(&chrono::Utc))
                    .map_err(|error| format!("bad timestamp '{text}': {error}"))
            };

        let gate = match (self.gate_kind, self.gate_spec_json) {
            (Some(kind), Some(spec)) => Some(Gate::from_stored(
                &kind,
                &spec,
                self.gate_last_output,
                // Every write path stores a level alongside the gate, so an absent or unparseable
                // one means a hand-edited or damaged row. Reading that as `Unrestricted` would
                // hand an arbitrary shell command the authority the column exists
                // to record, so it resolves to `None`: the gate is refused at fire
                // time and the user is told to recreate the schedule. Failing closed
                // costs one re-creation; failing open costs the guarantee.
                //
                // Through `parse_recorded_permission` like the five session-row readers, so the
                // *unreadable* case is heard rather than folded into the absent one. Without the
                // warning the only clue is a later message saying the gate was authorized at
                // `none`, naming a level the schedule was never created at.
                meka_base::permission::parse_recorded_permission(
                    self.gate_permission.as_deref(),
                    &format_args!("the gate on schedule {}", self.id),
                )
                .unwrap_or(meka_base::permission::Permission::None),
            )?),
            // A half-written gate is a corrupt row, not a schedule without a gate: silently
            // dropping the condition would turn a watcher into an unconditional timer.
            (Some(_), None) | (None, Some(_)) => {
                return Err("gate_kind and gate_spec_json must both be set or both be null".into());
            }
            (None, None) => None,
        };

        Ok(Schedule {
            attempts: self.attempts,
            id: self.id,
            session_id: uuid::Uuid::parse_str(&self.session_id)
                .map_err(|error| format!("bad session id '{}': {}", self.session_id, error))?,
            timing: Timing::from_stored(&self.kind, &self.spec, self.timezone.as_deref())?,
            prompt: self.prompt,
            gate,
            created_at: parse_time(&self.created_at)?,
            last_fired_at: self.last_fired_at.as_deref().map(parse_time).transpose()?,
            next_fire_at: parse_time(&self.next_fire_at)?,
        })
    }
}

#[cfg(test)]
mod tests;
