//! Calls that run in the background: the port a session's detached calls are handed to, and the
//! run itself, which every owner runs the same way.

use std::sync::Arc;

use async_trait::async_trait;
use meka_base::{
    error::{MekaError, Result},
    task::{BackgroundTask, TaskStatus},
};
use meka_store::Store;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    Agent,
    dispatch::{background_outcome, record_background_outcome},
};

/// Who owns a session's detached calls: the slots under its ceiling, and each run from the moment
/// its start step started it to its recorded end. The engine asks it for a slot, hands a slot
/// back for a call that did not start, and hands over the run of one that did; what holds the
/// runs, stops them and hears that they ended is the owner's.
#[async_trait]
pub trait Runs: Send + Sync {
    /// How many of `session`'s calls hold a slot now, one still starting included: what a call is
    /// admitted against before anybody is asked to approve it. An error is the owner's refusal of
    /// every call, which the call is answered with.
    async fn count(&self, session: Uuid) -> Result<usize>;

    /// Claim a slot for the call `task` of `session`, stopped by `stop`, while fewer than `max`
    /// are held: `false` when the ceiling is full, an error when the owner refuses every call. One
    /// step, since the calls of one reply start concurrently and a count followed by a claim would
    /// let all of them past a ceiling of one.
    async fn reserve(
        &self,
        task: &str,
        session: Uuid,
        stop: CancellationToken,
        max: usize,
    ) -> Result<bool>;

    /// Hand back the slot of a call whose start step did not start it.
    async fn withdraw(&self, task: &str);

    /// Take over `run`, a call its start step started: run it with [`Run::finish`] under the
    /// status the owner says it ended with, and hand its slot back once its outcome is recorded.
    /// Answered as soon as the run is handed over, never when it ends.
    async fn detach(&self, run: Run);
}

/// A detached call's run as its owner is handed it: the task's record as it started, the stop it
/// runs under, and the rest of the call, which [`Run::finish`] runs and records.
pub struct Run {
    /// The task as its row holds it once the call started: running, and linked to the sub-agent
    /// it drives when the link was written.
    pub(crate) task: BackgroundTask,
    pub(crate) tool: Arc<dyn meka_tools::Tool>,
    pub(crate) work: meka_tools::Running,
    /// What the work runs under: its own stop, the task it runs as, and no call a live view is
    /// open on.
    pub(crate) context: meka_tools::ToolContext,
    pub(crate) store: Store,
    /// The scratchpad entry the call named for its output, if it named one.
    pub(crate) requested_entry: Option<String>,
    /// The parent's entries the session reads but may not write, which a named entry may not
    /// shadow.
    pub(crate) inherited_names: Vec<String>,
}

impl Run {
    /// The task's id, which its row and every door that stops it name.
    pub fn id(&self) -> &str {
        &self.task.id
    }

    /// What stops the run: the token it was reserved with, which none of the turn's stops reach.
    pub fn stop(&self) -> &CancellationToken {
        &self.context.cancellation
    }

    /// The task's record as the call started it.
    pub fn task(&self) -> &BackgroundTask {
        &self.task
    }

    /// Run the call's work under its stop to its end, then record its outcome with the status
    /// `status` answers for how the work ended (`true`: as an error), through the doors a round's
    /// result takes. The record is written only over a row still running, so a run a stop
    /// recorded first keeps what the stop said.
    pub async fn finish<Status>(self, status: impl FnOnce(bool) -> Status)
    where
        Status: std::future::Future<Output = TaskStatus>,
    {
        let Self {
            task,
            tool,
            work,
            context,
            store,
            requested_entry,
            inherited_names,
        } = self;
        let task_id = task.id;
        let session_id = task.session_id;
        let tool_name = task.tool;
        let run = meka_base::frontend::scope_call_cancellation(
            context.cancellation.clone(),
            work.run(context),
        );
        // A panic must not escape this task. Nothing awaits its `JoinHandle` outside
        // `--oneshot`, so an unwind here would skip both the outcome write and the slot
        // release: the agent would wait forever on a report that is never coming, and the
        // ceiling would be permanently one lower. Turning it into a `failed` outcome is
        // what the rest of the machinery already knows how to deliver.
        use futures::FutureExt;
        let output = match std::panic::AssertUnwindSafe(run).catch_unwind().await {
            Ok(result) => Agent::tool_result(&*tool, result),
            Err(_) => {
                tracing::error!("background task {task_id} panicked");
                meka_tools::ToolOutput::text(
                    "The tool panicked while running in the background.".to_string(),
                    true,
                )
            }
        };

        let status = status(output.is_error).await;
        let (outcome, scratchpad_entry, named_entry) = background_outcome(
            &store,
            session_id,
            &task_id,
            &tool_name,
            output,
            requested_entry.as_deref(),
            &inherited_names,
        )
        .await;
        record_background_outcome(
            &store,
            &task_id,
            status,
            outcome,
            scratchpad_entry,
            named_entry,
        )
        .await;
    }
}

impl std::fmt::Debug for Run {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Run")
            .field("task", &self.task)
            .finish_non_exhaustive()
    }
}

/// [`Runs`] that refuse every call: a worker's, which detaches nothing, since nothing opens a turn
/// of its own for a report between its follow-ups.
pub struct NoRuns;

#[async_trait]
impl Runs for NoRuns {
    async fn count(&self, _session: Uuid) -> Result<usize> {
        Err(refused())
    }

    async fn reserve(
        &self,
        _task: &str,
        _session: Uuid,
        _stop: CancellationToken,
        _max: usize,
    ) -> Result<bool> {
        Err(refused())
    }

    async fn withdraw(&self, _task: &str) {}

    /// Handed no run, since every slot is refused first; one handed anyway has nothing to run it
    /// on, and its row says so.
    async fn detach(&self, run: Run) {
        let task = run.task.id.clone();
        let store = run.store.clone();
        drop(run);
        if let Err(error) = store
            .background_store()
            .stop_background_tasks(vec![task.clone()], TaskStatus::Interrupted)
            .await
        {
            tracing::warn!("failed to record background task {task} as interrupted: {error}");
        }
    }
}

/// What [`NoRuns`] answers every call with.
fn refused() -> MekaError {
    MekaError::Usage("a sub-agent runs no call in the background".to_string())
}

/// [`Runs`] as a test's agent has them: the slots and the handles in the session's
/// [`meka_tools::background::BackgroundTasks`], which the test counts, waits on and stops, and each
/// run spawned on a task of its own.
#[cfg(any(test, feature = "testing"))]
pub(crate) struct RegisteredRuns(meka_tools::background::BackgroundTasks);

#[cfg(any(test, feature = "testing"))]
impl RegisteredRuns {
    /// The runs of the session `cells` belong to, in its registry of background tasks.
    pub(crate) fn of(cells: &meka_tools::session::SessionCells) -> Self {
        Self(cells.background_tasks.clone())
    }
}

#[cfg(any(test, feature = "testing"))]
#[async_trait]
impl Runs for RegisteredRuns {
    async fn count(&self, session: Uuid) -> Result<usize> {
        Ok(self.0.running_count(session).await)
    }

    async fn reserve(
        &self,
        task: &str,
        session: Uuid,
        stop: CancellationToken,
        max: usize,
    ) -> Result<bool> {
        Ok(self
            .0
            .try_reserve(task.to_string(), session, stop, max)
            .await)
    }

    async fn withdraw(&self, task: &str) {
        self.0.forget(task).await;
    }

    /// Spawned, then attached to the slot it was reserved with; the status a stop signaled it with
    /// is the registry's, and the run removes its own handle on its way out.
    async fn detach(&self, run: Run) {
        let task_id = run.task.id.clone();
        let join = tokio::spawn({
            let tasks = self.0.clone();
            let task_id = task_id.clone();
            async move {
                run.finish(|is_error| tasks.outcome_status(&task_id, is_error))
                    .await;
                tasks.forget(&task_id).await;
            }
        });
        self.0.attach(&task_id, join).await;
    }
}

#[cfg(test)]
mod tests;
