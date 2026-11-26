//! Background runs as their session's (`target.md` 4.7), and the door a host reaches them by.
//!
//! A session's engine hands each detached call to [`SessionRuns`], which puts every request on the
//! session's own channel, behind what the engine said before it: the session's task holds the
//! slots and the runs in its [`RunTable`], so it alone decides what holds a slot, hears each run
//! end, and stops and records every run as it closes. [`Tasks`] reaches a task by its own id:
//! through its session's task when the session is resident here, through its row otherwise.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, OnceLock},
};

use async_trait::async_trait;
use meka_agent::{Run, Runs};
use meka_base::{
    error::{MekaError, Result},
    task::{BackgroundTask, TaskStatus},
};
use meka_store::Store;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    handle::{Pending, answer_later, reply},
    process::Runtime,
    sink::Report,
};

// The port.

/// What the engine asks a session of its runs, on the session's own channel.
pub(crate) enum RunRequest {
    /// How many calls hold a slot.
    Count { answer: oneshot::Sender<usize> },
    /// A slot for the call `task`, stopped by `stop`, while fewer than `max` are held.
    Reserve {
        task: String,
        stop: CancellationToken,
        max: usize,
        answer: oneshot::Sender<bool>,
    },
    /// The slot of a call whose start step did not start it.
    Withdraw { task: String },
    /// A call its start step started, the session's to run from here on.
    Detach(Box<Run>),
    /// Hold each run detached from here on once its outcome is recorded, until `held` lets it go.
    #[cfg(test)]
    HoldEndsForTest(Arc<HeldEnds>),
}

/// What holds a run's task once its outcome is recorded: a run whose row has ended and whose end
/// its session has not heard. Said at `reached`, let go at `open`.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct HeldEnds {
    pub(crate) reached: tokio::sync::Notify,
    pub(crate) open: tokio::sync::Notify,
}

impl std::fmt::Debug for RunRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(test)]
            Self::HoldEndsForTest(_) => formatter.write_str("HoldEndsForTest"),
            Self::Count { .. } => formatter.write_str("Count"),
            Self::Reserve { task, max, .. } => formatter
                .debug_struct("Reserve")
                .field("task", task)
                .field("max", max)
                .finish_non_exhaustive(),
            Self::Withdraw { task } => formatter
                .debug_struct("Withdraw")
                .field("task", task)
                .finish(),
            Self::Detach(run) => formatter.debug_tuple("Detach").field(run).finish(),
        }
    }
}

/// [`Runs`] as a session of the runtime has them: each request sent to the session's task, which
/// holds the slots and the runs. A request no answer comes back for is refused as
/// [`MekaError::SessionClosed`]: the session is closing, or gone, and starts nothing.
pub(crate) struct SessionRuns {
    reports: mpsc::Sender<Report>,
    store: Store,
}

impl SessionRuns {
    /// The runs of the session whose channel `reports` sends on.
    pub(crate) fn new(reports: mpsc::Sender<Report>, store: Store) -> Self {
        Self { reports, store }
    }

    /// Send the request `make` builds, and wait for its answer.
    async fn ask<T>(&self, make: impl FnOnce(oneshot::Sender<T>) -> RunRequest) -> Result<T> {
        let (answer, answered) = oneshot::channel();
        if self
            .reports
            .send(Report::Run(Box::new(make(answer))))
            .await
            .is_err()
        {
            return Err(MekaError::SessionClosed);
        }
        answered.await.map_err(|_| MekaError::SessionClosed)
    }
}

#[async_trait]
impl Runs for SessionRuns {
    async fn count(&self, _session: Uuid) -> Result<usize> {
        self.ask(|answer| RunRequest::Count { answer }).await
    }

    async fn reserve(
        &self,
        task: &str,
        _session: Uuid,
        stop: CancellationToken,
        max: usize,
    ) -> Result<bool> {
        let task = task.to_string();
        self.ask(|answer| RunRequest::Reserve {
            task,
            stop,
            max,
            answer,
        })
        .await
    }

    async fn withdraw(&self, task: &str) {
        let request = RunRequest::Withdraw {
            task: task.to_string(),
        };
        if self
            .reports
            .send(Report::Run(Box::new(request)))
            .await
            .is_err()
        {
            tracing::debug!("a slot was handed back to a session that is gone");
        }
    }

    /// A session gone before the run reached it has nothing to run it on: its row says so now,
    /// rather than at the session's next opening.
    async fn detach(&self, run: Run) {
        let Err(mpsc::error::SendError(report)) = self
            .reports
            .send(Report::Run(Box::new(RunRequest::Detach(Box::new(run)))))
            .await
        else {
            return;
        };
        let Report::Run(request) = report else {
            return;
        };
        let RunRequest::Detach(run) = *request else {
            return;
        };
        let task = run.id().to_string();
        drop(run);
        if let Err(error) = self
            .store
            .background_store()
            .stop_background_tasks(vec![task.clone()], TaskStatus::Interrupted)
            .await
        {
            tracing::warn!("failed to record background task {task} as interrupted: {error}");
        }
    }
}

// What a session holds of its runs.

/// A session's detached calls: each one's slot from its reservation, and its run from its detach
/// to its end. Only the session's task holds it.
#[derive(Default)]
pub(crate) struct RunTable {
    calls: HashMap<String, Call>,
    running: JoinSet<()>,
    /// The call each run's task runs, by the task.
    tasks: HashMap<tokio::task::Id, String>,
    #[cfg(test)]
    held_ends: Option<Arc<HeldEnds>>,
}

/// One call that holds a slot.
struct Call {
    stop: CancellationToken,
    /// What a stop marked the call with, which its run records when its work ends in an error: a
    /// stop that came before the call's row had landed had no row to record on.
    stopped_as: Arc<OnceLock<TaskStatus>>,
    /// Whether its run was detached: set where the run is, and nowhere else.
    detached: bool,
    /// The record last told of it, from its detach on.
    told: Option<BackgroundTask>,
}

impl RunTable {
    /// How many calls hold a slot, a call still starting included.
    pub(crate) fn held(&self) -> usize {
        self.calls.len()
    }

    /// Whether a run's task is running: what a closing session waits for.
    pub(crate) fn is_running(&self) -> bool {
        !self.running.is_empty()
    }

    /// How many runs no stop has reached.
    pub(crate) fn unstopped(&self) -> usize {
        self.calls
            .values()
            .filter(|call| call.detached && call.stopped_as.get().is_none())
            .count()
    }

    /// The ids of every call that holds a slot.
    pub(crate) fn ids(&self) -> Vec<String> {
        self.calls.keys().cloned().collect()
    }

    /// Claim a slot for the call `task`, stopped by `stop`, while fewer than `max` are held.
    pub(crate) fn reserve(&mut self, task: String, stop: CancellationToken, max: usize) -> bool {
        if self.calls.len() >= max {
            return false;
        }
        self.calls.insert(task, Call {
            stop,
            stopped_as: Arc::default(),
            detached: false,
            told: None,
        });
        true
    }

    /// Hand back the slot of the call `task`, which did not start.
    pub(crate) fn withdraw(&mut self, task: &str) {
        if self.calls.get(task).is_some_and(|call| !call.detached) {
            self.calls.remove(task);
        }
    }

    /// Hand back the slots of the calls a turn reserved that never started, once that turn has
    /// ended: nothing will start them now.
    pub(crate) fn forget_reservations(&mut self) {
        self.calls.retain(|_, call| call.detached);
    }

    /// Run `run` on a task of the table's own, under its own stop: answered with its record as it
    /// started.
    pub(crate) fn detach(&mut self, run: Box<Run>) -> BackgroundTask {
        let record = run.task().clone();
        let call = self.calls.entry(record.id.clone()).or_insert_with(|| Call {
            stop: run.stop().clone(),
            stopped_as: Arc::default(),
            detached: false,
            told: None,
        });
        call.detached = true;
        let stopped_as = Arc::clone(&call.stopped_as);
        #[cfg(test)]
        let held = self.held_ends.clone();
        let task = self.running.spawn(async move {
            (*run)
                .finish(move |is_error| {
                    std::future::ready(status_of(is_error, stopped_as.get().copied()))
                })
                .await;
            #[cfg(test)]
            if let Some(held) = held {
                held.reached.notify_one();
                held.open.notified().await;
            }
        });
        self.tasks.insert(task.id(), record.id.clone());
        record
    }

    /// Hold each run detached from here on once its outcome is recorded, until `held` lets it go.
    #[cfg(test)]
    pub(crate) fn hold_ends(&mut self, held: Arc<HeldEnds>) {
        self.held_ends = Some(held);
    }

    /// Whether a stop has reached the call `task`.
    pub(crate) fn stopped(&self, task: &str) -> bool {
        self.calls
            .get(task)
            .is_some_and(|call| call.stopped_as.get().is_some())
    }

    /// Mark the call `task` stopped as `status`, unless a stop marked it before, and fire its stop:
    /// whether the table holds it.
    pub(crate) fn stop(&mut self, task: &str, status: TaskStatus) -> bool {
        match self.calls.get(task) {
            Some(call) => {
                stop_call(call, status);
                true
            }
            None => false,
        }
    }

    /// [`Self::stop`] for every call: how many it reached.
    pub(crate) fn stop_all(&mut self, status: TaskStatus) -> usize {
        for call in self.calls.values() {
            stop_call(call, status);
        }
        self.calls.len()
    }

    /// Note `record` as what was last told of its call: whether it is told. A call still starting
    /// is told nothing until its run is detached; a task the table does not hold is told as it is.
    pub(crate) fn told(&mut self, record: &BackgroundTask) -> bool {
        match self.calls.get_mut(&record.id) {
            Some(call) if !call.detached => false,
            Some(call) => {
                call.told = Some(record.clone());
                true
            }
            None => true,
        }
    }

    /// The call of the next run to end, once it has: never while none runs.
    pub(crate) async fn next_end(&mut self) -> String {
        loop {
            let task = match self.running.join_next_with_id().await {
                Some(Ok((task, ()))) => task,
                Some(Err(died)) => {
                    if died.is_panic() {
                        tracing::warn!("a background run's task panicked: {died}");
                    }
                    died.id()
                }
                None => return std::future::pending().await,
            };
            if let Some(call) = self.tasks.remove(&task) {
                return call;
            }
        }
    }

    /// Take the call `task`, whose run has ended, out, and fire its stop: a prompt of it still open
    /// closes, and its file pins go. Answered with what was last told of it.
    pub(crate) fn ended(&mut self, task: &str) -> Option<BackgroundTask> {
        let call = self.calls.remove(task)?;
        call.stop.cancel();
        call.told
    }

    /// Abort every run still running: a run that has not ended within its grace after its stop.
    pub(crate) fn give_up(&mut self) {
        self.running.abort_all();
    }
}

/// Mark `call` stopped as `status`, unless a stop marked it before, then fire its stop.
fn stop_call(call: &Call, status: TaskStatus) {
    if call.stopped_as.set(status).is_err() {
        tracing::debug!("a background call was stopped twice; the first stop's status stands");
    }
    call.stop.cancel();
}

/// The status a run's outcome is recorded with: completed when its work succeeded, else what a
/// stop marked it with, else failed.
fn status_of(is_error: bool, stopped_as: Option<TaskStatus>) -> TaskStatus {
    if !is_error {
        return TaskStatus::Completed;
    }
    stopped_as.unwrap_or(TaskStatus::Failed)
}

/// Whether `told` says what `row` says of its task: its status, its outcome and where it ended.
pub(crate) fn says_the_same(told: Option<&BackgroundTask>, row: &BackgroundTask) -> bool {
    told.is_some_and(|told| {
        told.status == row.status
            && told.outcome == row.outcome
            && told.scratchpad_entry == row.scratchpad_entry
            && told.finished_at == row.finished_at
    })
}

/// Record each of `ids` still running as stopped with `status`, ahead of any signal, so the work
/// reacting to it does not record its own interruption as a failure: the ids whose row moved. A
/// record that cannot be made is said, and what was asked to stop is stopped all the same.
pub(crate) async fn record_stopped(
    store: &Store,
    ids: Vec<String>,
    status: TaskStatus,
) -> Vec<String> {
    if ids.is_empty() {
        return ids;
    }
    match store
        .background_store()
        .stop_background_tasks(ids, status)
        .await
    {
        Ok(moved) => moved,
        Err(error) => {
            tracing::warn!(
                "failed to record background tasks as {}; stopping them anyway: {error}",
                status.name()
            );
            Vec::new()
        }
    }
}

// The door.

/// A cancel of a task, answered.
#[derive(Debug, Clone)]
pub(crate) enum Canceled {
    /// Recorded canceled, and its run, which runs here, told to stop: it reports once it has.
    Stopping(BackgroundTask),
    /// Recorded canceled, with nothing here to tell: its session is not resident here, or runs
    /// nothing by that id.
    Recorded(BackgroundTask),
    /// It had finished, as its record says.
    Finished(BackgroundTask),
}

/// What a stop of a session's runs reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RunsStopped {
    /// How many rows it recorded as stopped.
    pub(crate) recorded: usize,
    /// How many runs it told to stop.
    pub(crate) signaled: usize,
}

/// Which tasks a listing shows.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TaskFilter {
    /// One session's: none for every session's.
    pub(crate) session: Option<Uuid>,
    /// In one status: none for every status.
    pub(crate) status: Option<TaskStatus>,
}

impl Runtime {
    /// The background tasks, by their own id, of sessions resident here or not.
    pub(crate) fn tasks(&self) -> Tasks {
        Tasks {
            runtime: self.clone(),
        }
    }

    /// Stop the runs of every session resident here, each recorded canceled and then told to
    /// stop: answered with how many runs were told.
    pub(crate) fn stop_every_background_task(&self) -> Pending<usize> {
        let sent: Vec<_> = self
            .serving()
            .iter()
            .map(super::handle::SessionHandle::stop_runs)
            .collect();
        answered(async move {
            let mut signaled = 0;
            for stopped in sent {
                match stopped.await {
                    Ok(stopped) => signaled += stopped.signaled,
                    Err(error) => tracing::debug!("a session closed under the stop: {error}"),
                }
            }
            Ok(signaled)
        })
    }
}

/// The door for background tasks. Every operation answers with a [`Pending`], sent when it is
/// called.
#[derive(Clone)]
pub(crate) struct Tasks {
    runtime: Runtime,
}

impl Tasks {
    fn store(&self) -> Store {
        self.runtime.assembly().store.clone()
    }

    /// The tasks `filter` keeps, newest first.
    pub(crate) fn list(&self, filter: TaskFilter) -> Pending<Vec<BackgroundTask>> {
        let store = self.store();
        answered(async move {
            let background = store.background_store();
            match filter.session {
                Some(session) => Ok(background
                    .list_background_tasks(session)
                    .await?
                    .into_iter()
                    .filter(|task| filter.status.is_none_or(|status| task.status == status))
                    .collect()),
                None => background.list_all_background_tasks(filter.status).await,
            }
        })
    }

    /// The task `task`, by its whole id.
    pub(crate) fn show(&self, task: &str) -> Pending<BackgroundTask> {
        let store = self.store();
        let task = task.to_string();
        answered(async move { row(&store, &task).await })
    }

    /// The task of session `session` whose id `prefix` begins, when it names one.
    pub(crate) fn resolve(&self, session: Uuid, prefix: &str) -> Pending<BackgroundTask> {
        let store = self.store();
        let prefix = prefix.to_string();
        answered(async move {
            store
                .background_store()
                .resolve_background_task(session, &prefix)
                .await?
                .ok_or(MekaError::TaskNotFound { task: prefix })
        })
    }

    /// Cancel the task `task`: recorded canceled, then its run told to stop when its session is
    /// resident here, through the session's task; recorded alone otherwise. One that had finished
    /// is answered so, and is no refusal. Never answered [`MekaError::SessionClosed`]: a session
    /// that closes before serving the cancel recorded its runs as it closed, which the row says.
    pub(crate) fn cancel(&self, task: &str) -> Pending<Canceled> {
        let runtime = self.runtime.clone();
        let store = self.store();
        let task = task.to_string();
        answered(async move {
            let found = row(&store, &task).await?;
            if found.status.is_terminal() {
                return Ok(Canceled::Finished(found));
            }
            let sent = runtime
                .send_if_resident(found.session_id, |handle| handle.cancel_run(task.clone()));
            if let Some(sent) = sent {
                match sent.await {
                    Ok(canceled) => return Ok(canceled),
                    Err(error) => {
                        tracing::debug!(
                            "the session of task {task} closed under its cancel: {error}"
                        );
                    }
                }
            }
            cancel_by_the_row(&store, &task).await
        })
    }

    /// Cancel every running task of session `session`, as [`Self::cancel`] cancels one: answered
    /// with how many were recorded canceled.
    pub(crate) fn cancel_every(&self, session: Uuid) -> Pending<usize> {
        let sent = self
            .runtime
            .send_if_resident(session, super::handle::SessionHandle::stop_runs);
        let store = self.store();
        answered(async move {
            if let Some(sent) = sent {
                match sent.await {
                    Ok(stopped) => return Ok(stopped.recorded),
                    Err(error) => {
                        tracing::debug!("session {session} closed under the cancel: {error}");
                    }
                }
            }
            let background = store.background_store();
            let running = background
                .list_running_background_tasks(session)
                .await?
                .into_iter()
                .map(|task| task.id)
                .collect();
            let moved = background
                .stop_background_tasks(running, TaskStatus::Canceled)
                .await?;
            // The process stream announces each record here (step 3.9).
            Ok(moved.len())
        })
    }
}

/// The task `task` as its row has it now.
async fn row(store: &Store, task: &str) -> Result<BackgroundTask> {
    store
        .background_store()
        .background_task_by_id(task)
        .await?
        .ok_or_else(|| MekaError::TaskNotFound {
            task: task.to_string(),
        })
}

/// Cancel the task `task` by its row alone: its session is not resident here, so nothing here
/// runs it. A task of a session another process holds goes on there until that process hears of
/// it; what it reports then is refused, the row saying canceled.
async fn cancel_by_the_row(store: &Store, task: &str) -> Result<Canceled> {
    let moved = store
        .background_store()
        .stop_background_tasks(vec![task.to_string()], TaskStatus::Canceled)
        .await?;
    let found = row(store, task).await?;
    if moved.is_empty() {
        return Ok(Canceled::Finished(found));
    }
    // The process stream announces the record here (step 3.9).
    Ok(Canceled::Recorded(found))
}

/// The answer `work` gives, worked out on a task of its own.
fn answered<T: Send + 'static>(
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Pending<T> {
    let (answer, pending) = answer_later();
    tokio::spawn(async move { reply(answer, work.await) });
    pending
}

#[cfg(test)]
mod tests;
