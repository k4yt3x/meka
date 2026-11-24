//! Background tool calls: work the agent starts and does not wait for.
//!
//! An ordinary tool call blocks the turn until it returns. That is right for a file read and wrong
//! for a twenty-minute build, where the agent's only alternatives today are to hold the turn open
//! or to approximate detachment with `nohup … &` and then poll for a result nothing will announce.
//!
//! A backgrounded call returns a handle immediately and delivers its outcome later: as a turn, over
//! the same path [`meka_base::schedule`] already uses to inject one from outside the conversation,
//! or, while a turn is running, inside it at its next round boundary, the way a steer reaches it.
//!
//! The invariant that shapes everything here: **a task always ends in a delivered outcome.**
//! [`crate::agent::Agent::run_turn`] is not resumable mid-tool-loop, so work in flight when the
//! process dies cannot be recovered. Silence would be worse than never having offered, because the
//! agent has usually already told someone it would report back. So a task that cannot finish is
//! [`meka_base::task::TaskStatus::Interrupted`] and is delivered as such, and the lease that
//! decides *when* a task counts as dead is the session lock itself
//! ([`crate::store::Store::lock_session`]): holding it means nothing else can still be running that
//! session's tasks.

use chrono::Utc;
use meka_base::task::BackgroundTask;
use uuid::Uuid;

/// Live handles for the tasks *this process* started.
///
/// The database row is the durable record; this is the control surface. Deliberately not persisted
/// and deliberately not global: a `CancellationToken` cannot outlive the process holding it, and a
/// task started elsewhere is not this process's to stop. That asymmetry is exactly why the
/// session-load sweep exists, since a row with no handle behind it is a task nobody can finish.
#[derive(Clone, Default)]
pub(crate) struct BackgroundTasks {
    inner: std::sync::Arc<tokio::sync::Mutex<std::collections::HashMap<String, TaskHandle>>>,
}

struct TaskHandle {
    session_id: Uuid,
    cancellation: tokio_util::sync::CancellationToken,
    /// `None` between reserving the slot and spawning the work. Canceling in that window still
    /// works, because the token exists from the start; only joining has to wait.
    join: Option<tokio::task::JoinHandle<()>>,
    /// The status a [`BackgroundTasks::cancel_all`] signaled this task with, which its outcome
    /// reports in place of the failure its interruption reads as: the stop's own record may have
    /// come before the task's row existed.
    stopped_as: Option<meka_base::task::TaskStatus>,
}

impl BackgroundTasks {
    /// Claim a slot for `session_id`, or refuse because the ceiling is full.
    ///
    /// Check and insert happen under one lock, which is the whole point. Several background calls
    /// in a single assistant message are dispatched concurrently by `execute_tool_calls`, so a
    /// separate count-then-register would let every one of them read the same pre-registration
    /// count and sail past a ceiling of one.
    pub(crate) async fn try_reserve(
        &self,
        id: String,
        session_id: Uuid,
        cancellation: tokio_util::sync::CancellationToken,
        max_tasks: usize,
    ) -> bool {
        let mut guard = self.inner.lock().await;
        let running = guard
            .values()
            .filter(|handle| handle.session_id == session_id)
            .count();
        if running >= max_tasks {
            return false;
        }
        guard.insert(id, TaskHandle {
            session_id,
            cancellation,
            join: None,
            stopped_as: None,
        });
        true
    }

    /// The status task `id`'s work records: `completed` when it succeeded, else the status a stop
    /// signaled it with, else `failed`. A task stopped while it was starting has no row for the
    /// stop to record on, so its own outcome is the one place that can say why it ended.
    pub(crate) async fn outcome_status(
        &self,
        id: &str,
        is_error: bool,
    ) -> meka_base::task::TaskStatus {
        if !is_error {
            return meka_base::task::TaskStatus::Completed;
        }
        self.inner
            .lock()
            .await
            .get(id)
            .and_then(|handle| handle.stopped_as)
            .unwrap_or(meka_base::task::TaskStatus::Failed)
    }

    /// Attach the spawned work to a slot already reserved by [`Self::try_reserve`].
    pub(crate) async fn attach(&self, id: &str, join: tokio::task::JoinHandle<()>) {
        if let Some(handle) = self.inner.lock().await.get_mut(id) {
            handle.join = Some(join);
        }
    }

    /// Drop a task's handle: on the way out of the work itself, and on the failure path between
    /// reserving a slot and spawning into it, so a refused start cannot leak the reservation and
    /// shrink the ceiling for the rest of the session.
    pub(crate) async fn forget(&self, id: &str) {
        self.inner.lock().await.remove(id);
    }

    /// How many tasks this process is running that nothing has told to stop, across sessions,
    /// since the screen that asks cannot name one for the same reason [`Self::cancel_all`] cannot.
    /// One told to stop is on its way out, its row already saying how it ended, so the screen's
    /// move to another session does not wait for it and its survivor line does not count it.
    pub(crate) async fn unstopped_count_all(&self) -> usize {
        self.inner
            .lock()
            .await
            .values()
            .filter(|handle| !handle.cancellation.is_cancelled())
            .count()
    }

    /// How many of `session_id`'s tasks are running here. Backs the `max_tasks` ceiling.
    pub(crate) async fn running_count(&self, session_id: Uuid) -> usize {
        self.inner
            .lock()
            .await
            .values()
            .filter(|handle| handle.session_id == session_id)
            .count()
    }

    /// Signal one task to stop. `false` when it isn't ours, which is the honest answer for a task
    /// whose process is gone: the row will be swept, not canceled.
    pub(crate) async fn cancel(&self, id: &str) -> bool {
        match self.inner.lock().await.get(id) {
            Some(handle) => {
                handle.cancellation.cancel();
                true
            }
            None => false,
        }
    }

    /// Stop every task this process runs, recording each still running as stopped with `status`
    /// first, so what the agent hears says why rather than the `failed` its own interruption would
    /// write; how many were signaled. Every one is signaled, a task still starting whose row has
    /// not landed included, since nothing else would stop it, and its outcome reports `status`
    /// ([`Self::outcome_status`]). One whose outcome landed first keeps it. A record that cannot be
    /// made stops them all the same: stopping is what was asked, and only the word the agent hears
    /// is lost.
    pub(crate) async fn stop_all(
        &self,
        store: &crate::store::background::BackgroundStore,
        status: meka_base::task::TaskStatus,
    ) -> usize {
        let ids: Vec<String> = self.inner.lock().await.keys().cloned().collect();
        if let Err(error) = store.stop_background_tasks(ids, status).await {
            tracing::warn!(
                "failed to record background tasks as {status}; stopping them anyway: {error}",
                status = status.name()
            );
        }
        self.cancel_all(status).await
    }

    /// Signal every task this process is running, each left `status` for its outcome to report,
    /// returning how many were signaled: the signal [`Self::stop_all`] sends once it has recorded
    /// why.
    pub(crate) async fn cancel_all(&self, status: meka_base::task::TaskStatus) -> usize {
        let mut guard = self.inner.lock().await;
        for handle in guard.values_mut() {
            handle.stopped_as.get_or_insert(status);
            handle.cancellation.cancel();
        }
        guard.len()
    }

    /// Wait for every task this process is running, for a host that is about to exit.
    ///
    /// [`Self::cancel_all`] only fires the tokens, and firing a token is not the same as the task
    /// acting on it. A task parked at an await is dropped without ever being polled again when the
    /// runtime goes, so it reaches neither the kill of its command's tree (leaving the
    /// `setsid()`-ed child running with no Meka process tracking it) nor `finish_background_task`
    /// (leaving the row `running` for the next session open to sweep to `interrupted`).
    ///
    /// Callers should bound this: canceling asks, and a task that does not answer must not hold
    /// the terminal.
    pub(crate) async fn wait_all(&self) {
        let joins = self.take_joins(|_| true).await;
        for (id, join) in joins {
            if let Err(error) = join.await {
                tracing::warn!("background task ended abnormally: {error}");
            }
            self.forget(&id).await;
        }
    }

    /// The join handles of the tasks `wanted` selects, leaving their entries registered: a wait
    /// that is cut short must leave `cancel_all` something to reach, and the joined entries are
    /// removed once each join has returned.
    async fn take_joins(
        &self,
        wanted: impl Fn(&TaskHandle) -> bool,
    ) -> Vec<(String, tokio::task::JoinHandle<()>)> {
        let mut guard = self.inner.lock().await;
        let ids: Vec<String> = guard
            .iter()
            .filter(|(_, handle)| wanted(handle))
            .map(|(id, _)| id.clone())
            .collect();
        let joins = ids
            .into_iter()
            .filter_map(|id| {
                guard
                    .get_mut(&id)
                    .and_then(|handle| handle.join.take())
                    .map(|join| (id, join))
            })
            .collect();
        drop(guard);
        joins
    }

    /// Wait for this session's tasks to finish, for a host with nowhere to deliver an outcome
    /// later. `--oneshot` is the case: the process exits with the turn, so a background call there
    /// has to degrade into a slow synchronous one rather than a promise nothing will keep.
    ///
    /// The handles stay registered while the wait runs, each task removing its own on the way
    /// out: a wait that takes them out first leaves a Ctrl+C during it with nothing for
    /// `cancel_all` to reach, and the work runs on untracked.
    pub(crate) async fn wait_for_session(&self, session_id: Uuid) {
        let joins = self
            .take_joins(|handle| handle.session_id == session_id)
            .await;
        for (id, join) in joins {
            // A panicking task has already written its own `failed` outcome via the dispatch
            // wrapper, so there is nothing to report here beyond not hanging on it.
            if let Err(error) = join.await {
                tracing::warn!("background task ended abnormally: {error}");
            }
            self.forget(&id).await;
        }
        // A wait that was cut short took the handles with it, so a second wait, after a cancel,
        // has none to join; the entry every task removes on its way out is what it waits on.
        while self.running_count(session_id).await > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
}

/// Ceiling on outcome text carried inline in the delivered turn. Past this the full output goes to
/// a scratchpad entry and the turn carries the head plus the entry name: a twenty-minute build log
/// would otherwise land in the conversation permanently, for a result that mattered once.
///
/// `split_outcome` keeps only the head, because an outcome arrives unbidden and should cost less
/// window than a result the model asked for. Nothing is lost either way: the scratchpad holds all
/// of it.
pub(crate) const OUTCOME_INLINE_BYTES: usize = 4 * meka_base::text::KIB;

/// Longest task label shown in the `[Background]` index and in delivered headers.
pub(crate) const LABEL_MAX_CHARS: usize = 80;

/// Keep only the outcomes a stamp actually won.
///
/// The stamps are compare-and-swaps that return the rows they took, and every caller must report
/// against that rather than against the snapshot it chose from: two claimers reading the same row
/// as unclaimed is the ordinary case, and acting on the read is how the same outcome reaches the
/// model twice.
pub(crate) fn only_what_was_won(
    ready: Vec<BackgroundTask>,
    claimed: &[String],
) -> Vec<BackgroundTask> {
    ready
        .into_iter()
        .filter(|task| claimed.contains(&task.id))
        .collect()
}

/// Claim every undelivered outcome of `session_id`: list, stamp, keep what the stamp won.
///
/// For a caller that puts the batch into the conversation at once: a turn at its round boundary,
/// a host folding it into the prompt it is about to run, the one-shot's post-turn report. The
/// stamp is undone only by the turn that carries the batch, when it is refused before it opens or
/// cannot store the message that carries it, so a caller that might not run a turn after all asks
/// the host layer's gated form, which first asks whether one can start.
pub(crate) async fn claim_outcomes_now(
    store: &crate::store::Store,
    session_id: Uuid,
) -> Vec<BackgroundTask> {
    let store = store.background_store();
    let ready = match store.list_undelivered_background_tasks(session_id).await {
        Ok(ready) => ready,
        Err(error) => {
            tracing::warn!("failed to load background task outcomes: {error}");
            return Vec::new();
        }
    };
    if ready.is_empty() {
        return ready;
    }
    let ids: Vec<String> = ready.iter().map(|task| task.id.clone()).collect();
    let claimed = match store.mark_background_tasks_delivered(&ids).await {
        Ok(claimed) => claimed,
        Err(error) => {
            tracing::warn!("failed to stamp background outcomes as delivered: {error}");
            return Vec::new();
        }
    };
    // Only what this caller won. Listing and stamping are two statements, and a poller can claim
    // the same row in the gap: whoever the `WHERE delivered_at IS NULL` refuses reports nothing,
    // rather than both of them reporting it.
    only_what_was_won(ready, &claimed)
}

/// How a call that went to the background is answered: the task it became and what it runs. The
/// directions the dispatcher adds after it are the model's.
pub(crate) fn started_notice(short_id: &str, label: &str) -> String {
    format!("Started in the background as task {short_id} ({label}).")
}

/// A task's label as a person or the model is shown it. Sanitized like an outcome: the label is
/// derived from the tool's primary argument, which for `shell_execute` is a shell command line the
/// *model* wrote, so it is no more trusted than the output it names.
pub(crate) fn shown_label(task: &BackgroundTask) -> String {
    elide(
        &meka_base::text::sanitize_text(&task.label),
        LABEL_MAX_CHARS,
    )
}

/// The tasks a report's `task_ids` name among `known`, in the report's order. A converted row
/// names a task by its short id, so a prefix matches; a task the store no longer holds is left
/// out.
pub(crate) fn reported_tasks(known: &[BackgroundTask], task_ids: &[String]) -> Vec<BackgroundTask> {
    task_ids
        .iter()
        .filter_map(|id| {
            known
                .iter()
                .find(|task| task.id.starts_with(id.as_str()))
                .cloned()
        })
        .collect()
}

/// The stage direction for a replayed report: the tasks [`reported_tasks`] finds, said as the
/// live run said them, or a bare direction when the store holds none of them.
pub(crate) fn replayed_report_direction(known: &[BackgroundTask], task_ids: &[String]) -> String {
    let tasks = reported_tasks(known, task_ids);
    if tasks.is_empty() {
        "Background task report".to_string()
    } else {
        report_direction(&tasks)
    }
}

/// The stage direction a screen says where a report lands: which tasks ended and how. The report
/// itself is the model's to read and stays off the screen, as every tool's output does; the reply
/// that follows carries what matters.
pub(crate) fn report_direction(tasks: &[BackgroundTask]) -> String {
    match tasks {
        [task] => format!(
            "Background task {} {} after {}",
            task.short_id(),
            task.status.headline(),
            format_elapsed(task, Utc::now())
        ),
        _ => {
            let ended = tasks
                .iter()
                .map(|task| format!("{} {}", task.short_id(), task.status.headline()))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{} background tasks: {ended}", tasks.len())
        }
    }
}

/// The retention a carrier prompt deserves once an outcome may be riding on it.
///
/// A recurring schedule asks for [`meka_base::conversation::PromptRetention::Withdraw`] because its
/// next occurrence regenerates the prompt, so a failed copy carries nothing worth keeping. That
/// stops being true the moment an outcome joins it: the row is stamped delivered when it is claimed
/// and is never handed out again, so withdrawing the message loses the only copy. Three hosts fold
/// an outcome into a fired schedule's prompt, and an interrupt lands one on the prompt of a turn in
/// flight; all four ask this, rather than each remembering.
pub(crate) fn retention_carrying(
    riding: &[BackgroundTask],
    schedule: meka_base::conversation::PromptRetention,
) -> meka_base::conversation::PromptRetention {
    if riding.is_empty() {
        schedule
    } else {
        meka_base::conversation::PromptRetention::Keep
    }
}

/// [`render_outcomes`] for a report that rides a prompt somebody else wrote, in that turn's
/// context block.
///
/// The standalone form ends "Pick the work back up from here", which is right when it *is* the
/// prompt and wrong above an unrelated question. Riding the prompt's own message rather than
/// being appended as a message of its own is what keeps this off the conversation as a turn
/// boundary: a lone user message opens a turn (`meka_base::conversation::opens_turn`), and one
/// nobody answers would be rewound in place of the user's last exchange and sent as a second
/// consecutive user turn.
pub(crate) fn render_outcomes_riding(tasks: &[BackgroundTask]) -> String {
    render_outcomes_with_trailer(tasks, PREAMBLE_TRAILER)
}

/// [`render_outcomes`] for a report read at a round boundary of a turn in flight, behind that
/// round's own blocks: the model is mid-task, so the trailer tells it to carry on rather than to
/// answer.
pub(crate) fn render_outcomes_mid_turn(tasks: &[BackgroundTask]) -> String {
    render_outcomes_with_trailer(tasks, MID_TURN_TRAILER)
}

/// What the standalone form tells the model to do next.
const STANDALONE_TRAILER: &str = "\nYou started these earlier and did not wait for them. Pick the \
    work back up from here; do not restate this header.\n";

/// The same, for a report that precedes a prompt of its own.
const PREAMBLE_TRAILER: &str = "\nYou started these earlier and did not wait for them. Read them, \
    then answer what follows; do not restate this header.\n";

/// The same, for a report landing while the model works.
const MID_TURN_TRAILER: &str = "\nYou started these earlier and did not wait for them. Carry on \
    with them in mind; do not restate this header.\n";

/// Render one or more finished tasks as the user-turn text that delivers them.
///
/// The header is not decoration, for the same reason [`crate::prompt::render_fire`] carries one:
/// without it the model reads a bare result as though a human had just typed it, and answers
/// conversationally to nobody. It also has to be unambiguous about *who* is speaking,
/// because a backgrounded `agent_spawn` reports in a sub-agent's words, and a sub-agent is
/// permission-clamped by `resolve_subagent_permission` while its words are not.
///
/// Several outcomes ready at once coalesce into one turn rather than one turn each, as the
/// scheduler already does for a backlog.
pub(crate) fn render_outcomes(tasks: &[BackgroundTask]) -> String {
    render_outcomes_with_trailer(tasks, STANDALONE_TRAILER)
}

fn render_outcomes_with_trailer(tasks: &[BackgroundTask], trailer: &str) -> String {
    let now = Utc::now();
    let mut rendered = format!(
        "[Background {} reporting at {}]",
        if tasks.len() == 1 {
            "task".to_string()
        } else {
            format!("tasks ({})", tasks.len())
        },
        meka_base::text::format_timestamp(now, meka_base::text::Precision::Minutes),
    );
    rendered.push_str(trailer);

    for task in tasks {
        rendered.push_str(&format!(
            "\n---\n\n**{}** ({}) {} after {}.\n",
            task.short_id(),
            shown_label(task),
            task.status.headline(),
            format_elapsed(task, now),
        ));
        if let Some(name) = &task.scratchpad_entry {
            rendered.push_str(&format!(
                "\nFull output is in scratchpad entry `{name}`; the beginning follows.\n"
            ));
        }
        if let Some(outcome) = &task.outcome
            && !outcome.trim().is_empty()
        {
            rendered.push('\n');
            // Sanitized for the same reason MCP text is: this is content from a shell command or a
            // sub-agent, and a terminal-control or bidi-override sequence in it would be rendered
            // to the user and fed to the model verbatim. Quoted, so no line of it can pass for the
            // report's header, the next task's or a prompt after the report; the quoting drops
            // the output's trailing line endings, a shell's final newline above all, which would
            // only put a blank line under it.
            rendered.push_str(&meka_base::text::quote_lines(
                &meka_base::text::sanitize_text(outcome),
            ));
            rendered.push('\n');
        }
    }
    rendered
}

/// Split a tool's output into what the turn carries inline and what, if anything, needs a
/// scratchpad entry. `None` in the second slot means it fit.
///
/// Measured in bytes throughout, including the cut. Deciding in bytes and then cutting in
/// characters would make the head of a non-ASCII log as much as four times the budget, and could
/// spill an output whose "head" is then the whole of it: a delivered turn announcing a scratchpad
/// entry and quoting the entire text it was supposed to spare the conversation.
pub(crate) fn split_outcome(output: &str) -> (String, Option<String>) {
    if output.len() <= OUTCOME_INLINE_BYTES {
        return (output.to_string(), None);
    }
    let mut end = OUTCOME_INLINE_BYTES;
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    (output[..end].to_string(), Some(output.to_string()))
}

/// Scratchpad entry name for a spilled outcome. Namespaced by the short id so two tasks of the same
/// tool cannot collide, and recognizable so the agent can find it without being told twice.
pub(crate) fn spill_entry_name(task_id: &str, tool_name: &str) -> String {
    let short = task_id.get(..8).unwrap_or(task_id);
    format!("task_{short}_{tool_name}")
}

/// How long a task ran, or has been running at `now`, as every surface states a duration.
pub(crate) fn format_elapsed(task: &BackgroundTask, now: chrono::DateTime<Utc>) -> String {
    meka_base::text::format_elapsed(task.elapsed(now).to_std().unwrap_or_default())
}

/// A single-line excerpt of `text`, whitespace collapsed and clipped to `limit`. For listing a
/// finished task's result without reprinting it.
pub(crate) fn excerpt(text: &str, limit: usize) -> String {
    elide(text, limit)
}

/// Shorten `text` to `limit` characters on a whitespace boundary.
fn elide(text: &str, limit: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= limit {
        return collapsed;
    }
    let clipped: String = collapsed.chars().take(limit).collect();
    let trimmed = match clipped.rfind(char::is_whitespace) {
        Some(space) => &clipped[..space],
        None => clipped.as_str(),
    };
    format!("{}…", trimmed.trim_end())
}

/// Name of the tool the `[Background]` index exists to drive. Without it the index would be a menu
/// with nothing to order from.
pub(crate) const TASK_INDEX_TOOL: &str = "task_list";
#[cfg(test)]
mod tests;
