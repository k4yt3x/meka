//! Background tasks: the `background_tasks` table.

use meka_base::task::{BackgroundTask, TaskStatus};

use super::*;

/// A scratchpad entry a background call's outcome writes: the entry the call named, the spill of
/// an output over the report's bound, or an image the report cannot carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedOutput {
    pub session_id: Uuid,
    pub name: String,
    pub content: String,
}

/// Background work's slice of the session database, handed out by
/// [`crate::Store::background_store`].
#[derive(Clone)]
pub struct BackgroundStore {
    pub(crate) connection: std::sync::Arc<super::connection::Connection>,
    clock: meka_base::clock::Clock,
}
impl BackgroundStore {
    /// A handle on the table over `connection`, stamping by `clock`.
    pub(crate) fn new(
        connection: std::sync::Arc<super::connection::Connection>,
        clock: meka_base::clock::Clock,
    ) -> Self {
        Self { connection, clock }
    }

    /// What this handle reads as now, for a caller whose `now` is compared with the stamps it
    /// writes.
    pub fn clock(&self) -> &meka_base::clock::Clock {
        &self.clock
    }

    /// Record a task as started. Written before the work is spawned, so a process that dies between
    /// the two leaves a `running` row the sweep will retire rather than a task nobody knows about.
    pub async fn start_background_task(
        &self,
        task: &BackgroundTask,
    ) -> meka_base::error::Result<()> {
        let id = task.id.clone();
        let session_id = task.session_id.to_string();
        let tool = task.tool.clone();
        let label = task.label.clone();
        let status = task.status.name().to_string();
        let started_at = task.started_at.to_rfc3339();

        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "INSERT INTO background_tasks \
                     (id, session_id, tool, label, status, started_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    rusqlite::params![id, session_id, tool, label, status, started_at],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to start background task: {error}"))
            })
    }

    /// Record a terminal outcome.
    ///
    /// Guarded on `status = 'running'` so a task that was canceled, or swept to `interrupted`,
    /// cannot be overwritten by its own work finishing a moment later. The first terminal write
    /// wins, which is what keeps a canceled task from reporting success.
    pub async fn finish_background_task(
        &self,
        id: &str,
        status: TaskStatus,
        outcome: Option<String>,
        scratchpad_entry: Option<String>,
    ) -> meka_base::error::Result<()> {
        let id = id.to_string();
        let status = status.name().to_string();
        let finished_at = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE background_tasks \
                     SET status = ?2, outcome = ?3, scratchpad_entry = ?4, finished_at = ?5 \
                     WHERE id = ?1 AND status = 'running'",
                    rusqlite::params![id, status, outcome, scratchpad_entry, finished_at],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to finish background task: {error}"))
            })
    }

    /// Record each of `ids` still running as stopped with `status`, in one transaction, and answer
    /// the ids whose row moved: the ones to signal, since a task whose own outcome landed first
    /// keeps it. Recorded ahead of the signal, because the work reacting to it reports an
    /// interruption, which would otherwise land as `failed` and tell the agent its build broke.
    pub async fn stop_background_tasks(
        &self,
        ids: Vec<String>,
        status: TaskStatus,
    ) -> meka_base::error::Result<Vec<String>> {
        if ids.is_empty() {
            return Ok(ids);
        }
        let status = status.name().to_string();
        let finished_at = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                let mut canceled = Vec::with_capacity(ids.len());
                for id in ids {
                    let moved = transaction.execute(
                        "UPDATE background_tasks SET status = ?3, finished_at = ?2 \
                         WHERE id = ?1 AND status = 'running'",
                        rusqlite::params![id, finished_at, status],
                    )?;
                    if moved > 0 {
                        canceled.push(id);
                    }
                }
                transaction.commit()?;
                Ok(canceled)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to stop background tasks: {error}"))
            })
    }

    /// [`Self::finish_background_task`] with the scratchpad entries its outcome writes, among them
    /// the one the row names as `scratchpad_entry`: saved with the outcome, in one transaction and
    /// only while the row is still running, so a task stopped before its work came back leaves no
    /// entry that no row names and has no say over an entry the model named.
    pub async fn finish_background_task_with_entries(
        &self,
        id: &str,
        status: TaskStatus,
        outcome: String,
        scratchpad_entry: Option<String>,
        entries: Vec<SavedOutput>,
    ) -> meka_base::error::Result<()> {
        let id = id.to_string();
        let status = status.name().to_string();
        let finished_at = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let finished = transaction.execute(
                    "UPDATE background_tasks \
                     SET status = ?2, outcome = ?3, scratchpad_entry = ?4, finished_at = ?5 \
                     WHERE id = ?1 AND status = 'running'",
                    rusqlite::params![id, status, outcome, scratchpad_entry, finished_at],
                )?;
                if finished > 0 {
                    for entry in entries {
                        transaction.execute(
                            "INSERT OR REPLACE INTO scratchpad_entries \
                             (session_id, name, content, created_at) VALUES (?1, ?2, ?3, ?4)",
                            rusqlite::params![
                                entry.session_id.to_string(),
                                entry.name,
                                entry.content,
                                finished_at
                            ],
                        )?;
                    }
                }
                transaction.commit()
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to finish background task: {error}"))
            })
    }

    /// Every task belonging to one session, newest first.
    pub async fn list_background_tasks(
        &self,
        session_id: Uuid,
    ) -> meka_base::error::Result<Vec<BackgroundTask>> {
        self.query_background_tasks(
            "SELECT id, session_id, tool, label, status, outcome, scratchpad_entry, \
             started_at, finished_at, announced_at, delivered_at, subagent_id FROM background_tasks \
             WHERE session_id = ?1 ORDER BY started_at DESC",
            vec![session_id.to_string()],
        )
        .await
    }

    /// A session's tasks still running, oldest first. Backs the `[Background]` index and the Ctrl+C
    /// survivor line.
    pub async fn list_running_background_tasks(
        &self,
        session_id: Uuid,
    ) -> meka_base::error::Result<Vec<BackgroundTask>> {
        self.query_background_tasks(
            "SELECT id, session_id, tool, label, status, outcome, scratchpad_entry, \
             started_at, finished_at, announced_at, delivered_at, subagent_id FROM background_tasks \
             WHERE session_id = ?1 AND status = 'running' ORDER BY started_at ASC",
            vec![session_id.to_string()],
        )
        .await
    }

    /// A session's finished-but-unreported tasks, oldest first. The delivery poll's query; served
    /// by `idx_background_tasks_session_id_status`.
    ///
    /// This and [`Self::mark_background_tasks_delivered`] are two statements, not one transaction,
    /// so two processes that both list before either marks would each render the same outcome. That
    /// is currently unreachable (delivery only happens inside a session, and a session is held by
    /// one process at a time from the moment its row exists), so the pair rests on the session
    /// lock rather than on its own atomicity. Anything that ever lets two hosts open one
    /// session at once has to make this a transaction first.
    pub async fn list_undelivered_background_tasks(
        &self,
        session_id: Uuid,
    ) -> meka_base::error::Result<Vec<BackgroundTask>> {
        self.query_background_tasks(
            "SELECT id, session_id, tool, label, status, outcome, scratchpad_entry, \
             started_at, finished_at, announced_at, delivered_at, subagent_id FROM background_tasks \
             WHERE session_id = ?1 AND status != 'running' AND delivered_at IS NULL \
             ORDER BY finished_at ASC",
            vec![session_id.to_string()],
        )
        .await
    }

    /// Stamp outcomes as delivered, answering each row the stamp won as the stamp left it, in the
    /// order of `ids`: a row another claimer stamped first is not answered.
    ///
    /// Called *before* the turn runs: an outcome that reliably wedges the process would otherwise
    /// be redelivered on every restart, turning one bad result into a boot loop. Losing one report
    /// is the cheaper failure.
    ///
    /// A schedule's occurrence is spent only once its fire is in the inbox
    /// ([`crate::schedule::ScheduleStore::queue_fire`]), because a lease plus an attempt
    /// ceiling gives it the same boot-loop protection without paying an occurrence for every
    /// crash. A background outcome has no lease to hold, so it keeps the cruder rule.
    pub async fn mark_background_tasks_delivered(
        &self,
        ids: &[String],
    ) -> meka_base::error::Result<Vec<BackgroundTask>> {
        let delivered_at = self.clock.now().to_rfc3339();
        // One transaction, so a failure part-way cannot leave half a batch stamped. The caller
        // renders every one of these into a single turn, and stamping only some of them would
        // repeat the rest alongside it on the next tick.
        self.stamp_delivered(
            ids,
            "UPDATE background_tasks SET delivered_at = ?2 WHERE id = ?1 AND delivered_at IS NULL",
            Some(delivered_at),
            "failed to mark tasks delivered",
        )
        .await
    }

    /// Put claimed outcomes back in the undelivered pool, for a claimer whose save of the message
    /// carrying them failed: a later turn then reads them, where otherwise nothing would. Answers
    /// each row it put back as it left it, in the order of `ids`: one that was not delivered is
    /// not answered. A crash releases nothing, which keeps the rule
    /// [`Self::mark_background_tasks_delivered`] gives.
    pub async fn release_background_tasks(
        &self,
        ids: &[String],
    ) -> meka_base::error::Result<Vec<BackgroundTask>> {
        self.stamp_delivered(
            ids,
            "UPDATE background_tasks SET delivered_at = ?2 \
             WHERE id = ?1 AND delivered_at IS NOT NULL",
            None,
            "failed to release background outcomes",
        )
        .await
    }

    /// Run `update`, which sets `delivered_at` to `?2` on the row `?1` when it moves it, over each
    /// of `ids` in one transaction, and read each row it moved in that transaction, after its
    /// update: the rows as the write left them, which no other writer can change before the
    /// commit. A row that moved and does not decode is said and left out. `failed` words the
    /// error.
    async fn stamp_delivered(
        &self,
        ids: &[String],
        update: &'static str,
        delivered_at: Option<String>,
        failed: &'static str,
    ) -> meka_base::error::Result<Vec<BackgroundTask>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = ids.to_vec();
        let rows = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                let mut moved = Vec::new();
                {
                    let mut stamp = transaction.prepare(update)?;
                    let mut read = transaction.prepare(
                        "SELECT id, session_id, tool, label, status, outcome, scratchpad_entry, \
                         started_at, finished_at, announced_at, delivered_at, subagent_id \
                         FROM background_tasks WHERE id = ?1",
                    )?;
                    for id in &ids {
                        if stamp.execute(rusqlite::params![id, delivered_at])? == 1 {
                            moved.push(read.query_row([id], BackgroundTaskRow::read)?);
                        }
                    }
                }
                transaction.commit()?;
                Ok(moved)
            })
            .await
            .map_err(|error| MekaError::Database(format!("{failed}: {error}")))?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id = row.id.clone();
                row.decode()
                    .inspect_err(|error| {
                        tracing::warn!("skipping unreadable background task {id}: {error}");
                    })
                    .ok()
            })
            .collect())
    }

    /// A session's finished-but-unannounced tasks, oldest first.
    ///
    /// The poller's own question, and deliberately not [`Self::list_undelivered_background_tasks`]:
    /// telling subscribers a task finished needs nothing from a live session, while telling the
    /// model needs a turn. An outcome that waits for one must stay undelivered without also being
    /// re-announced on every poll.
    ///
    /// Bounded to the undelivered pool, which is what keeps it news. `announced_at` is written only
    /// by `meka serve`, so every task a screen or ACP session ever ran is unannounced forever in a
    /// shared store; without this clause, opening one of those sessions in `meka serve` would fire
    /// `task.finished` for work that finished weeks ago and was reported at the time. A task still
    /// in the pool has been reported to nobody, which is the case worth pushing.
    pub async fn list_unannounced_background_tasks(
        &self,
        session_id: Uuid,
    ) -> meka_base::error::Result<Vec<BackgroundTask>> {
        self.query_background_tasks(
            "SELECT id, session_id, tool, label, status, outcome, scratchpad_entry, \
             started_at, finished_at, announced_at, delivered_at, subagent_id FROM background_tasks \
             WHERE session_id = ?1 AND status != 'running' AND announced_at IS NULL \
             AND delivered_at IS NULL ORDER BY finished_at ASC",
            vec![session_id.to_string()],
        )
        .await
    }

    /// Stamp a batch announced. One transaction, for the reason
    /// [`Self::mark_background_tasks_delivered`] gives.
    pub async fn mark_background_tasks_announced(
        &self,
        ids: &[String],
    ) -> meka_base::error::Result<Vec<String>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let ids = ids.to_vec();
        let announced_at = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let transaction = connection.transaction()?;
                let mut claimed = Vec::new();
                {
                    let mut statement = transaction.prepare(
                        "UPDATE background_tasks SET announced_at = ?2 \
                         WHERE id = ?1 AND announced_at IS NULL",
                    )?;
                    for id in &ids {
                        if statement.execute(rusqlite::params![id, announced_at])? == 1 {
                            claimed.push(id.clone());
                        }
                    }
                }
                transaction.commit()?;
                Ok(claimed)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to mark tasks announced: {error}"))
            })
    }

    /// Retire every `running` task in this session as [`TaskStatus::Interrupted`], returning how
    /// many were swept.
    ///
    /// Called when a process takes ownership of a session. The session lock
    /// ([`crate::Store::lock_session`]) is the lease: holding it means no other
    /// process can still be running this session's tasks, so any row that still says `running`
    /// belongs to a process that is gone. Without this a task in flight at shutdown would leave the
    /// agent waiting on a report that can never arrive, having very likely already promised one.
    pub async fn sweep_interrupted_background_tasks(
        &self,
        session_id: Uuid,
    ) -> meka_base::error::Result<usize> {
        let session_id = session_id.to_string();
        let status = TaskStatus::Interrupted.name().to_string();
        let finished_at = self.clock.now().to_rfc3339();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                let swept = connection.execute(
                    "UPDATE background_tasks SET status = ?2, finished_at = ?3 \
                     WHERE session_id = ?1 AND status = 'running'",
                    rusqlite::params![session_id, status, finished_at],
                )?;
                Ok(swept)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to sweep background tasks: {error}"))
            })
    }

    /// One task by its full id, whatever session it is in, or `None` when no task has it.
    pub async fn background_task_by_id(
        &self,
        id: &str,
    ) -> meka_base::error::Result<Option<BackgroundTask>> {
        let tasks = self
            .query_background_tasks(
                "SELECT id, session_id, tool, label, status, outcome, scratchpad_entry, \
                 started_at, finished_at, announced_at, delivered_at, subagent_id FROM background_tasks \
                 WHERE id = ?1",
                vec![id.to_string()],
            )
            .await?;
        Ok(tasks.into_iter().next())
    }

    /// Remove the row of a call that did not start, so the call leaves no task. A stop recorded on
    /// it while the call was starting goes with it, since nothing ran for a report to tell of; a
    /// row with an outcome or a delivery is not one this call alone wrote, and stays.
    pub async fn withdraw_background_task(&self, id: &str) -> meka_base::error::Result<()> {
        let id = id.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "DELETE FROM background_tasks \
                     WHERE id = ?1 AND outcome IS NULL AND delivered_at IS NULL",
                    rusqlite::params![id],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to withdraw a background task: {error}"))
            })
    }

    /// Record the sub-agent a backgrounded `agent_spawn` or `agent_followup` drives, on the task's
    /// row.
    pub async fn record_task_subagent(
        &self,
        task_id: &str,
        subagent_id: Uuid,
    ) -> meka_base::error::Result<()> {
        let task_id = task_id.to_string();
        self.connection
            .call(move |connection| -> rusqlite::Result<_> {
                connection.execute(
                    "UPDATE background_tasks SET subagent_id = ?2 WHERE id = ?1",
                    rusqlite::params![task_id, subagent_id.to_string()],
                )?;
                Ok(())
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to record the task's sub-agent: {error}"))
            })
    }

    /// Every session's tasks, newest first, or only those in one `status`.
    pub async fn list_all_background_tasks(
        &self,
        status: Option<TaskStatus>,
    ) -> meka_base::error::Result<Vec<BackgroundTask>> {
        match status {
            Some(status) => {
                self.query_background_tasks(
                    "SELECT id, session_id, tool, label, status, outcome, scratchpad_entry, \
                     started_at, finished_at, announced_at, delivered_at, subagent_id \
                     FROM background_tasks WHERE status = ?1 ORDER BY started_at DESC",
                    vec![status.name().to_string()],
                )
                .await
            }
            None => {
                self.query_background_tasks(
                    "SELECT id, session_id, tool, label, status, outcome, scratchpad_entry, \
                     started_at, finished_at, announced_at, delivered_at, subagent_id \
                     FROM background_tasks ORDER BY started_at DESC",
                    Vec::new(),
                )
                .await
            }
        }
    }

    /// The one task whose id `id_prefix` begins, in `within`'s tasks or in every session's: in one
    /// session's for a caller answering inside one conversation (a tool, the screen's `/task`), in
    /// every session's for `meka task show`, where the operator has an id and no session. `None`
    /// when it begins none, and an unusable prefix begins none, so a blank one cannot reach every
    /// task. A prefix that begins several is refused rather than picked from. The HTTP routes take
    /// a task's full id ([`Self::background_task_by_id`]).
    pub async fn resolve_background_task(
        &self,
        id_prefix: &str,
        within: Option<Uuid>,
    ) -> meka_base::error::Result<Option<BackgroundTask>> {
        if !meka_base::text::is_usable_id_prefix(id_prefix) {
            return Ok(None);
        }
        let wanted = meka_base::text::id_prefix_for_matching(id_prefix);
        let matches = match within {
            Some(session) => {
                self.query_background_tasks(
                    "SELECT id, session_id, tool, label, status, outcome, scratchpad_entry, \
                     started_at, finished_at, announced_at, delivered_at, subagent_id \
                     FROM background_tasks \
                     WHERE session_id = ?1 AND substr(id, 1, length(?2)) = ?2",
                    vec![session.to_string(), wanted],
                )
                .await?
            }
            None => {
                self.query_background_tasks(
                    "SELECT id, session_id, tool, label, status, outcome, scratchpad_entry, \
                     started_at, finished_at, announced_at, delivered_at, subagent_id \
                     FROM background_tasks WHERE substr(id, 1, length(?1)) = ?1",
                    vec![wanted],
                )
                .await?
            }
        };
        match matches.len() {
            0 => Ok(None),
            1 => Ok(matches.into_iter().next()),
            _ => Err(MekaError::Usage(format!(
                "task id '{}' is ambiguous; it matches {} tasks",
                id_prefix,
                matches.len()
            ))),
        }
    }

    /// Shared row decoder, mirroring `ScheduleStore::query_schedules`: one unreadable row is
    /// skipped with a warning rather than failing every other task in the query.
    pub(crate) async fn query_background_tasks(
        &self,
        sql: &'static str,
        params: Vec<String>,
    ) -> meka_base::error::Result<Vec<BackgroundTask>> {
        let rows: Vec<BackgroundTaskRow> = self
            .connection
            .call(move |connection| -> rusqlite::Result<_> {
                let mut statement = connection.prepare(sql)?;
                let rows = statement
                    .query_map(
                        rusqlite::params_from_iter(params.iter()),
                        BackgroundTaskRow::read,
                    )?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .map_err(|error| {
                MekaError::Database(format!("failed to load background tasks: {error}"))
            })?;

        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let id = row.id.clone();
                row.decode()
                    .inspect_err(|error| {
                        tracing::warn!("skipping unreadable background task {id}: {error}");
                    })
                    .ok()
            })
            .collect())
    }
}
/// Raw `background_tasks` row, decoded outside the database closure so a parse failure can be
/// logged and skipped individually.
pub(crate) struct BackgroundTaskRow {
    pub(crate) id: String,
    pub(crate) session_id: String,
    pub(crate) tool: String,
    pub(crate) label: String,
    pub(crate) status: String,
    pub(crate) outcome: Option<String>,
    pub(crate) scratchpad_entry: Option<String>,
    pub(crate) started_at: String,
    pub(crate) finished_at: Option<String>,
    pub(crate) announced_at: Option<String>,
    pub(crate) delivered_at: Option<String>,
    pub(crate) subagent_id: Option<String>,
}
impl BackgroundTaskRow {
    /// The row a query selected, its columns in the order every query here names them.
    pub(crate) fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            session_id: row.get(1)?,
            tool: row.get(2)?,
            label: row.get(3)?,
            status: row.get(4)?,
            outcome: row.get(5)?,
            scratchpad_entry: row.get(6)?,
            started_at: row.get(7)?,
            finished_at: row.get(8)?,
            announced_at: row.get(9)?,
            delivered_at: row.get(10)?,
            subagent_id: row.get(11)?,
        })
    }

    /// The row as a [`BackgroundTask`], or what about it did not parse.
    pub(crate) fn decode(self) -> std::result::Result<BackgroundTask, String> {
        let parse_time =
            |text: &str| -> std::result::Result<chrono::DateTime<chrono::Utc>, String> {
                chrono::DateTime::parse_from_rfc3339(text)
                    .map(|at| at.with_timezone(&chrono::Utc))
                    .map_err(|error| format!("bad timestamp '{text}': {error}"))
            };
        let parse_optional = |text: Option<String>| -> std::result::Result<_, String> {
            text.as_deref().map(parse_time).transpose()
        };

        Ok(BackgroundTask {
            id: self.id,
            session_id: Uuid::parse_str(&self.session_id)
                .map_err(|error| format!("bad session id: {error}"))?,
            tool: self.tool,
            label: self.label,
            status: self.status.parse()?,
            outcome: self.outcome,
            scratchpad_entry: self.scratchpad_entry,
            started_at: parse_time(&self.started_at)?,
            finished_at: parse_optional(self.finished_at)?,
            announced_at: parse_optional(self.announced_at)?,
            delivered_at: parse_optional(self.delivered_at)?,
            subagent_id: self
                .subagent_id
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|error| format!("bad sub-agent id: {error}"))?,
        })
    }
}

/// Helpers the store's background tests share with the background module's.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;

    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub async fn task_fixture(
        store: &Store,
        session_id: Uuid,
        label: &str,
    ) -> meka_base::task::BackgroundTask {
        let task = meka_base::task::BackgroundTask {
            id: Uuid::new_v4().to_string(),
            session_id,
            tool: "shell_execute".to_string(),
            label: label.to_string(),
            status: meka_base::task::TaskStatus::Running,
            outcome: None,
            scratchpad_entry: None,
            started_at: chrono::Utc::now(),
            finished_at: None,
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        };
        store
            .background_store()
            .start_background_task(&task)
            .await
            .expect("start background task");
        task
    }
}

#[cfg(test)]
mod tests;
