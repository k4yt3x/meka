//! Background runs as their session's, and the door a host reaches them by.
//!
//! A session's engine hands each detached call to [`SessionRuns`], which puts every request on the
//! session's own channel, behind what the engine said before it: the session's task holds the
//! slots and the runs in its [`RunTable`], so it alone decides what holds a slot, hears each run
//! end, and stops and records every run as it closes. [`Tasks`] reaches a task by its own id:
//! through its session's task when the session is resident here, through its row otherwise.
//!
//! A sub-agent is a session of its own, started by its parent's call through
//! [`SessionChildren`]: resident under its parent while it is at work, its one turn run by its own
//! task as the work of the call that waits for it, its questions its root's, its start and its end
//! told on its parent's channel, which its parent's task holds in its [`Children`].

use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use futures::future::BoxFuture;
use meka_agent::{Agent, Run, Runs, TurnCancellation};
use meka_base::{
    conversation::{ContentBlock, Conversation, InboxClass},
    error::{MekaError, Result},
    inbox::InboxItem,
    ports::{Asks, EngineEvent, Events, Files, NoticeKind},
    task::{BackgroundTask, Canceled, TaskStatus},
    turn::CancelReason,
};
use meka_store::Store;
/// How a host words a background task where it shows one: its label, how long it ran, the
/// tasks a report names, the stage direction a report and a replayed one are drawn as, and the
/// outcomes a run told at its end.
pub use meka_tools::background::{
    format_elapsed, render_outcomes, replayed_report_direction, report_direction, reported_tasks,
    shown_label,
};
/// Whether a call to the tool named runs a worker of its own: a background task of such a tool
/// is a sub-agent's run, counted as the sub-agent rather than as a task.
pub use meka_tools::subagent::runs_a_worker;
use meka_tools::{
    ToolContext,
    session::RunningGuard,
    subagent::{
        ChildEnding, ChildSessions, ChildTerms, STEERED_BY, StartedChild, SubagentSpec,
        ToolBuilderParams, steered, worker_binding,
    },
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    arrivals::SessionArrivals,
    children::{
        WorkerPlacement, build_worker, create_worker_session, encoded_spec, follow_up_turn,
        lock_worker, pinned_profile, record_follow_up, roll_back, spawn_turn, worker_conversation,
    },
    event::{InboxChange, OpenedOn},
    handle::{
        Answer, Leave, LetGoBy, NewInboxItem, Pending, SessionHandle, Undelivered, answer_later,
        reply,
    },
    process::{
        ChildPlace, Residence, Runtime, Tree, WeakRuntime, never_served, retire_what_was_left,
    },
    prompt::{self, Asking, Work},
    session::{ParentCall, Residency, Stays, edit_died},
    sink::{Intake, Report, Sink},
    stream::{ProcessEvent, Sharing},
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
    /// Cancel the session's task `task` as a tool asked: recorded canceled, then its run told to
    /// stop.
    Cancel {
        task: String,
        answer: oneshot::Sender<Result<Canceled>>,
    },
    /// Cancel every task of the session as a tool asked: answered with how many were recorded.
    CancelEvery {
        answer: oneshot::Sender<Result<usize>>,
    },
    /// Hold each run detached from here on once its outcome is recorded, until `held` lets it go.
    #[cfg(test)]
    HoldEndsForTest(Arc<HeldEnds>),
}

/// What holds a run's task once its outcome is recorded: a run whose row has ended and whose end
/// its session has not heard. Said at `reached`, let go at `open`.
#[cfg(any(test, feature = "testing"))]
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
            Self::Cancel { task, .. } => formatter
                .debug_struct("Cancel")
                .field("task", task)
                .finish_non_exhaustive(),
            Self::CancelEvery { .. } => formatter.write_str("CancelEvery"),
        }
    }
}

/// [`Runs`] as a session of the runtime has them: each request sent to the session's task, which
/// holds the slots and the runs. A request no answer comes back for is refused as
/// [`MekaError::SessionClosed`]: the session is closing, or gone, and starts nothing.
pub(crate) struct SessionRuns {
    reports: mpsc::Sender<Report>,
    store: Store,
    runtime: WeakRuntime,
}

impl SessionRuns {
    /// The runs of the session whose channel `reports` sends on, in the process `runtime`.
    pub(crate) fn new(reports: mpsc::Sender<Report>, store: Store, runtime: WeakRuntime) -> Self {
        Self {
            reports,
            store,
            runtime,
        }
    }

    /// The process a cancel made by the rows is told on: [`MekaError::Leaving`] once it is gone.
    fn process(&self) -> Result<Runtime> {
        self.runtime.upgrade().ok_or(MekaError::Leaving)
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

/// `task_cancel` in a session of the runtime: each cancel sent to the session's task, which holds
/// the runs, behind what the engine said before it. One the session is gone before it answers is
/// made by the row, as a host's cancel of a task dormant here is.
#[async_trait]
impl meka_tools::task_tools::Tasks for SessionRuns {
    async fn cancel(&self, task: &BackgroundTask) -> Result<Canceled> {
        let id = task.id.clone();
        match self
            .ask(|answer| RunRequest::Cancel { task: id, answer })
            .await
        {
            Ok(canceled) => canceled,
            Err(_closed) => cancel_by_the_row(&self.process()?, &self.store, &task.id).await,
        }
    }

    async fn cancel_every(&self, session: Uuid) -> Result<usize> {
        match self.ask(|answer| RunRequest::CancelEvery { answer }).await {
            Ok(recorded) => recorded,
            Err(_closed) => cancel_every_by_the_rows(&self.process()?, &self.store, session).await,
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
    #[cfg(any(test, feature = "testing"))]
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
        #[cfg(any(test, feature = "testing"))]
        let held = self.held_ends.clone();
        let task = self.running.spawn(async move {
            (*run)
                .finish(move |is_error| {
                    std::future::ready(status_of(is_error, stopped_as.get().copied()))
                })
                .await;
            #[cfg(any(test, feature = "testing"))]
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

    /// [`Self::stop`] for every call.
    pub(crate) fn stop_all(&mut self, status: TaskStatus) {
        for call in self.calls.values() {
            stop_call(call, status);
        }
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
pub struct TaskFilter {
    /// One session's: none for every session's.
    pub session: Option<Uuid>,
    /// In one status: none for every status.
    pub status: Option<TaskStatus>,
}

impl Runtime {
    /// The background tasks, by their own id, of sessions resident here or not.
    pub fn tasks(&self) -> Tasks {
        Tasks {
            runtime: self.clone(),
        }
    }

    /// Cancel every task of each session resident here, as [`Tasks::cancel_every`] cancels one
    /// session's: answered with how many runs were told to stop, or, once every session has
    /// answered, with the first failure one of them answered.
    pub fn stop_every_background_task(&self) -> Pending<usize> {
        // A sub-agent runs nothing in the background.
        let sent: Vec<_> = self
            .serving(Tree::Roots)
            .iter()
            .map(super::handle::SessionHandle::stop_runs)
            .collect();
        answered(async move {
            let mut signaled = Ok(0);
            for stopped in sent {
                match stopped.await {
                    Ok(Ok(stopped)) => signaled = signaled.map(|told| told + stopped.signaled),
                    Ok(Err(error)) => signaled = signaled.and(Err(error)),
                    Err(error) => tracing::debug!("a session closed under the stop: {error}"),
                }
            }
            signaled
        })
    }

    /// Begin leaving ([`Runtime::begin_leaving`]), then ask the turn running in each root session
    /// resident here to stop as the shutdown's, and answer how many were running: what each turn
    /// was opened on waits for whoever serves its session next, and none opens after it, since the
    /// process admits none from now on. A sub-agent's turn is stopped by its parent's; nothing
    /// closes. A turn admitted before leaving began is reached by the stop sent to its session,
    /// which serves it once the turn is admitted.
    pub fn stop_for_leaving(&self) -> Pending<usize> {
        self.begin_leaving();
        let sent: Vec<_> = self
            .serving(Tree::Roots)
            .iter()
            .map(|handle| handle.stop_for(None, CancelReason::ServerShutdown))
            .collect();
        answered(async move {
            let mut asked = 0;
            for stopped in sent {
                match stopped.await {
                    Ok(stopped) => asked += usize::from(stopped.turn.is_some()),
                    Err(error) => tracing::debug!("a session closed under the stop: {error}"),
                }
            }
            Ok(asked)
        })
    }
}

/// The door for background tasks. Every operation answers with a [`Pending`], sent when it is
/// called.
#[derive(Clone)]
pub struct Tasks {
    runtime: Runtime,
}

impl Tasks {
    fn store(&self) -> Store {
        self.runtime.assembly().store.clone()
    }

    /// The tasks `filter` keeps, newest first.
    pub fn list(&self, filter: TaskFilter) -> Pending<Vec<BackgroundTask>> {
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

    /// The task whose id `prefix` begins, in `within`'s tasks or in every session's, when it names
    /// one.
    pub fn resolve(&self, prefix: &str, within: Option<Uuid>) -> Pending<BackgroundTask> {
        let store = self.store();
        let prefix = prefix.to_string();
        answered(async move {
            store
                .background_store()
                .resolve_background_task(&prefix, within)
                .await?
                .ok_or(MekaError::TaskNotFound { task: prefix })
        })
    }

    /// Cancel the task `task`: recorded canceled, then its run told to stop when its session is
    /// resident here, through the session's task; recorded alone otherwise. One that had finished
    /// is answered so, and is no refusal. Never answered [`MekaError::SessionClosed`]: a session
    /// that closes before serving the cancel recorded its runs as it closed, which the row says.
    pub fn cancel(&self, task: &str) -> Pending<Canceled> {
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
            cancel_by_the_row(&runtime, &store, &task).await
        })
    }

    /// Cancel every running task of session `session`, as [`Self::cancel`] cancels one: answered
    /// with how many were recorded canceled.
    pub fn cancel_every(&self, session: Uuid) -> Pending<usize> {
        let sent = self
            .runtime
            .send_if_resident(session, super::handle::SessionHandle::stop_runs);
        let runtime = self.runtime.clone();
        let store = self.store();
        answered(async move {
            if let Some(sent) = sent {
                match sent.await {
                    Ok(stopped) => return stopped.map(|stopped| stopped.recorded),
                    Err(error) => {
                        tracing::debug!("session {session} closed under the cancel: {error}");
                    }
                }
            }
            cancel_every_by_the_rows(&runtime, &store, session).await
        })
    }

    /// Claim the announcement of the ended tasks `ids`, for a host that tells the outside world of
    /// each once: answered with the ids this caller won, each won by one caller in every process
    /// on the store.
    pub fn claim_announcement(&self, ids: Vec<String>) -> Pending<Vec<String>> {
        let store = self.store();
        answered(async move {
            store
                .background_store()
                .mark_background_tasks_announced(&ids)
                .await
        })
    }

    /// The tasks of every session resident here that have ended and whose announcement nobody
    /// has claimed: what a host sweeps after a `Gap`, or a claim of its own that failed. A session
    /// whose tasks cannot be read is warned about and left out.
    pub fn unannounced(&self) -> Pending<Vec<BackgroundTask>> {
        let store = self.store();
        let sessions: Vec<Uuid> = self
            .runtime
            // A sub-agent runs nothing in the background: its tasks are none.
            .serving(Tree::Roots)
            .iter()
            .filter_map(SessionHandle::id)
            .collect();
        answered(async move {
            let tasks = store.background_store();
            let mut unannounced = Vec::new();
            for session in sessions {
                match tasks.list_unannounced_background_tasks(session).await {
                    Ok(listed) => unannounced.extend(listed),
                    Err(error) => tracing::warn!(
                        "failed to list the unannounced background tasks of session {session}: \
                         {error}"
                    ),
                }
            }
            Ok(unannounced)
        })
    }
}

/// Cancel every running task of session `session` by its rows alone: nothing here runs them. Each
/// record that moved is told on the process stream.
async fn cancel_every_by_the_rows(
    runtime: &Runtime,
    store: &Store,
    session: Uuid,
) -> Result<usize> {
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
    for task in &moved {
        match background.background_task_by_id(task).await {
            Ok(Some(found)) => runtime.announce(ProcessEvent::Task(found)),
            Ok(None) => tracing::debug!("task {task} is gone by the time it is announced"),
            Err(error) => tracing::warn!("failed to read task {task}: {error}"),
        }
    }
    Ok(moved.len())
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
async fn cancel_by_the_row(runtime: &Runtime, store: &Store, task: &str) -> Result<Canceled> {
    let moved = store
        .background_store()
        .stop_background_tasks(vec![task.to_string()], TaskStatus::Canceled)
        .await?;
    let found = row(store, task).await?;
    if moved.is_empty() {
        return Ok(Canceled::Finished(found));
    }
    runtime.announce(ProcessEvent::Task(found.clone()));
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

// The children.

/// What a sub-agent's call is doing, as the call is told when the sub-agent's session goes without
/// answering it.
pub(super) const RUNNING_ITS_TURN: &str = "run the sub-agent's turn";

/// What a child tells its parent, on the parent's own channel: unbounded, so telling never waits,
/// and one, so a child's start cannot pass its end.
pub(crate) enum ChildNews {
    /// The child `child` is at work for the call `call`, in the background when `background`,
    /// reached by `handle`.
    Started {
        child: Uuid,
        call: String,
        background: bool,
        handle: SessionHandle,
    },
    /// The child `child` has given up its lock and closed.
    Ended { child: Uuid },
}

/// A child's one turn, as the call of its parent's that runs it sends it.
pub(crate) struct ChildTurn {
    pub(crate) input: meka_agent::TurnInput,
    pub(crate) opened_on: OpenedOn,
    /// What stops it: the call's own stop, which it means as its parent's.
    pub(crate) cancellation: TurnCancellation,
    /// Whose work it is: the call's, read on the call's own task.
    pub(crate) work: Work,
    /// Where the call is answered, as the child's session closes.
    pub(crate) answer: Answer<ChildEnding>,
    /// What closes once the call goes without its answer, its future dropped.
    pub(crate) call_gone: oneshot::Receiver<std::convert::Infallible>,
}

/// A session's children at work, from each one's start to its end as their channel tells them,
/// which only the session's task holds.
pub(crate) struct Children {
    news: mpsc::UnboundedReceiver<ChildNews>,
    /// In the order they started.
    at_work: Vec<(Uuid, SessionHandle)>,
    /// The session closes: a child that starts from now on is released at once.
    releasing: bool,
    /// What holds the channel unread but at a flight's end, for a test.
    #[cfg(any(test, feature = "testing"))]
    held: Option<oneshot::Receiver<()>>,
}

impl Children {
    /// No child at work yet, told of on `news`.
    pub(crate) fn new(news: mpsc::UnboundedReceiver<ChildNews>) -> Self {
        Self {
            news,
            at_work: Vec::new(),
            releasing: false,
            #[cfg(any(test, feature = "testing"))]
            held: None,
        }
    }

    /// What a child tells next; never once nothing can tell any more.
    pub(crate) async fn next(&mut self) -> Option<ChildNews> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(held) = &mut self.held {
            if held.await.is_err() {
                tracing::debug!("a test let a session's children be heard by dropping its hold");
            }
            self.held = None;
        }
        self.news.recv().await
    }

    /// What a child has told and was not heard yet, without waiting.
    pub(crate) fn try_next(&mut self) -> Option<ChildNews> {
        self.news.try_recv().ok()
    }

    /// Hear nothing but at a flight's end until `until` answers or is dropped.
    #[cfg(test)]
    pub(crate) fn hold_for_test(&mut self, until: oneshot::Receiver<()>) {
        self.held = Some(until);
    }

    /// The child `child` started, reached by `handle`: released at once when the session closes.
    pub(crate) fn started(&mut self, child: Uuid, handle: SessionHandle) {
        if self.releasing {
            release_child(&handle);
        }
        self.at_work.push((child, handle));
    }

    /// The child `child` ended: whether it was at work.
    pub(crate) fn ended(&mut self, child: Uuid) -> bool {
        let before = self.at_work.len();
        self.at_work.retain(|(id, _)| *id != child);
        self.at_work.len() != before
    }

    /// Release every child at work, and each that starts from now on, as their parent closing.
    pub(crate) fn release(&mut self) {
        self.releasing = true;
        for (_, handle) in &self.at_work {
            release_child(handle);
        }
    }

    /// How many children are at work.
    pub(crate) fn count(&self) -> usize {
        self.at_work.len()
    }

    /// The children at work, in the order they started.
    pub(crate) fn ids(&self) -> Vec<Uuid> {
        self.at_work.iter().map(|(id, _)| *id).collect()
    }
}

/// Release the child `handle` reaches as its parent closing: its turn stopped as its parent's. Not
/// waited for: its end is told on its parent's channel. No deadline is handed down: what gives the
/// child up is the give-up of what holds its call, which drops the call.
fn release_child(handle: &SessionHandle) {
    let leave = Leave {
        by: LetGoBy::Parent,
        give_up_after: None,
    };
    drop(handle.release_for(leave, Undelivered::Stay));
}

/// [`ChildSessions`] as the runtime's sessions have them: each child a session of its own, its
/// worker built by `build_worker` under its spawn's terms and run by its own task, which its
/// parent's call sends its one turn and waits on.
pub(crate) struct SessionChildren {
    runtime: WeakRuntime,
    /// The asker of the session these are the children of: each child asks through its own,
    /// which puts its questions to the same root.
    asking: Arc<Asking>,
    /// The session's channel of what its children tell it.
    news: mpsc::UnboundedSender<ChildNews>,
}

impl SessionChildren {
    /// The children of the session that asks through `asking` and hears them on `news`.
    pub(crate) fn new(
        runtime: WeakRuntime,
        asking: Arc<Asking>,
        news: mpsc::UnboundedSender<ChildNews>,
    ) -> Self {
        Self {
            runtime,
            asking,
            news,
        }
    }

    /// What the child `child`'s engine is wired to: a sink of its own, an asker that puts its
    /// questions to its root naming it, and a channel for its own children.
    fn wiring(&self, child: Uuid, store: &Store) -> Wiring {
        let (sender, reports) = Sink::channel();
        let shows_reasoning = Arc::new(AtomicBool::new(false));
        let asking = Arc::new(self.asking.for_child(child));
        let (interrupts, waiting) = watch::channel(Vec::new());
        let arrivals = Arc::new(SessionArrivals::new(waiting, sender.clone()));
        let (news, heard) = mpsc::unbounded_channel();
        let children = Arc::new(Self::new(self.runtime.clone(), Arc::clone(&asking), news));
        let sink = Sink::on(store.clone(), sender, Arc::clone(&shows_reasoning));
        Wiring {
            write_order: sink.write_order(),
            sink,
            asking,
            reports,
            shows_reasoning,
            interrupts,
            arrivals,
            heard,
            children,
        }
    }

    /// Build the child `child` on `wiring`, as `build_worker` builds a worker: what its engine says
    /// goes to its own stream and, of what a parent is shown, to its parent's events; what it asks,
    /// and the files it reads and writes, go to its own asker; its rows are written through its own
    /// sink, what arrives for it is its own session's, and its runs refuse every call.
    #[allow(
        clippy::too_many_arguments,
        reason = "`build_worker`'s, of which this decides the ports"
    )]
    async fn build(
        parent: &ToolBuilderParams,
        spec: &SubagentSpec,
        placement: WorkerPlacement,
        parent_session: Uuid,
        child: Uuid,
        tool_name: &'static str,
        call: &ToolContext,
        wiring: &Wiring,
    ) -> Result<Agent> {
        let events = Arc::new(ChildEngineEvents::new(
            Arc::clone(&wiring.sink) as Arc<dyn Events>,
            Arc::clone(&parent.cells.events),
            call.live_call_id().map(str::to_string),
        ));
        build_worker(
            parent,
            spec,
            placement,
            parent_session,
            child,
            tool_name,
            call,
            events,
            Arc::clone(&wiring.asking) as Arc<dyn Asks>,
            Arc::clone(&wiring.asking) as Arc<dyn Files>,
            Arc::clone(&wiring.children) as Arc<dyn ChildSessions>,
            // A worker's registry leaves background off, so its turn reads no outcome and no
            // task row names it: its session is asked for steers and interrupts alone.
            meka_agent::AgentPorts {
                journal: Arc::clone(&wiring.sink) as Arc<dyn meka_agent::Journal>,
                arrivals: Arc::clone(&wiring.arrivals) as Arc<dyn meka_agent::Arrivals>,
                runs: Arc::new(meka_agent::NoRuns),
            },
        )
        .await
    }

    /// Open the child `child`, built, on the place it was given: its session handed its parts, its
    /// start told to its parent, and the run that sends it its turn answered.
    async fn open(
        &self,
        runtime: &Runtime,
        place: ChildPlace,
        parent_session: Uuid,
        built: Built,
        call: &ToolContext,
    ) -> Result<StartedChild> {
        let Built {
            child,
            agent,
            wiring,
            lock,
            running,
            conversation,
            turn,
            mut unstarted,
        } = built;
        #[cfg(any(test, feature = "testing"))]
        let holds = runtime.child_holds_for_test();
        #[cfg(any(test, feature = "testing"))]
        if let Some(held) = &holds.built {
            held.here().await;
        }
        let store = &runtime.assembly().store;
        // Read while the lock is still this call's, so a spawn's row is rolled back under it.
        let read: Result<_> = async {
            let intake = Intake::open(store.clone(), Some(child)).await?;
            let row = super::process::session_row(store, child).await?;
            Ok((intake, row))
        }
        .await;
        let (intake, row) = match read {
            Ok(read) => read,
            Err(error) => {
                if let Some(unstarted) = unstarted {
                    unstarted.roll_back().await;
                }
                return Err(error);
            }
        };
        let spawned = unstarted.is_some();
        *meka_base::sync::lock(&agent.cells().session_lock) = match &mut unstarted {
            Some(unstarted) => unstarted.told_created(),
            None => lock,
        };
        let (send_turn, sent) = oneshot::channel();
        let parent_call = ParentCall::new(
            parent_session,
            child,
            sent,
            #[cfg(any(test, feature = "testing"))]
            holds.clone(),
        );
        let residency = ChildResidence {
            residence: place.residence,
            _running: running,
            news: self.news.clone(),
            child,
            told: AtomicBool::new(false),
        };
        let opened = runtime.child_parts(
            ChildEngine {
                agent: Arc::new(agent),
                conversation,
                intake,
                wiring,
            },
            row,
            spawned,
            Box::new(residency),
            parent_call,
        );
        // Told before the parts are handed over, so its end, which its session tells, follows it;
        // a child whose session never takes them tells its end as they are dropped.
        let call_id = call.tool_call_id.clone();
        if self
            .news
            .send(ChildNews::Started {
                child,
                call: call_id.clone().unwrap_or_default(),
                background: call.task_id.is_some(),
                handle: place.handle,
            })
            .is_err()
        {
            tracing::debug!("a child started for a parent that is gone");
        }
        if let Err(parts) = place.parts.send(opened) {
            // Its session is gone without them, and they hold its lock until dropped. They told
            // a spawn created as they were made, so the row rolled back is told deleted, ahead of
            // the release their drop tells: a reader of the stream holds no session that is gone.
            if let Some(unstarted) = unstarted {
                unstarted.roll_back().await;
            }
            drop(parts);
            return Err(edit_died(RUNNING_ITS_TURN));
        }
        if let Some(unstarted) = unstarted {
            unstarted.started();
        }
        let hold = ChildHold {
            turn: Some(send_turn),
            sent: None,
        };
        let opened_on = OpenedOn::Parent {
            parent: parent_session,
            call: call_id,
        };
        #[cfg(any(test, feature = "testing"))]
        let held = holds.turn;
        Ok(StartedChild {
            id: child,
            run: Box::new(
                move |context: ToolContext| -> BoxFuture<'static, ChildEnding> {
                    Box::pin(async move {
                        let mut hold = hold;
                        #[cfg(any(test, feature = "testing"))]
                        if let Some(held) = held {
                            held.here().await;
                        }
                        // Read here, on the call's own task: a detached call's start step ran on
                        // its turn's.
                        let work = prompt::this_work();
                        let cancellation =
                            TurnCancellation::child_of(&context.cancellation, CancelReason::Parent);
                        let (answer, answered) = oneshot::channel();
                        let (holding, call_gone) = oneshot::channel();
                        hold.send(
                            ChildTurn {
                                input: turn,
                                opened_on,
                                cancellation,
                                work,
                                answer,
                                call_gone,
                            },
                            holding,
                        );
                        let ending = answered
                            .await
                            .unwrap_or_else(|_| Err(edit_died(RUNNING_ITS_TURN)));
                        hold.answered();
                        ending.unwrap_or_else(|error| ChildEnding {
                            outcome: Err(error),
                            last_text: None,
                        })
                    })
                },
            ),
        })
    }
}

#[async_trait]
impl ChildSessions for SessionChildren {
    async fn start(
        &self,
        parent: &ToolBuilderParams,
        parent_session: Uuid,
        terms: ChildTerms,
        task: ContentBlock,
        call: &ToolContext,
    ) -> Result<StartedChild> {
        let turn = spawn_turn(task)?;
        let binding = worker_binding(parent, terms.spec.profile.as_deref(), "agent_spawn").await?;
        let spec_json = encoded_spec(&terms.spec)?;
        // A spawn's id is new, so the registry is asked only whether it takes sessions still,
        // before the row is written.
        let runtime = self.runtime.upgrade().ok_or(MekaError::Leaving)?;
        let place = runtime.open_child(parent_session, None)?;
        let store = &parent.materials.store;
        // Made ahead of the row's write and told the id with the registry: the store finishes a
        // write whose call is dropped inside it, and a guard made once the write has returned
        // is not there to take that row back.
        let mut unstarted = Unstarted::new(store, &self.runtime);
        // Told its id ahead of its row's write, so it is found by it from the moment a reader
        // can see the row.
        let told = |child| {
            place.handle.written(child);
            unstarted.claimed(child);
        };
        let made =
            create_worker_session(parent, parent_session, &terms, spec_json, &binding, told).await;
        #[cfg(any(test, feature = "testing"))]
        if let Some(held) = &runtime.child_holds_for_test().written {
            held.here().await;
        }
        let (child, lock) = match made {
            Ok(made) => made,
            Err(error) => {
                unstarted.unwritten();
                return Err(error);
            }
        };
        unstarted.written(lock);
        #[cfg(any(test, feature = "testing"))]
        let binding = runtime.child_script_for_test(child, binding);
        let wiring = self.wiring(child, store);
        let built = Self::build(
            parent,
            &terms.spec,
            WorkerPlacement {
                workspace: terms.workspace,
                binding,
                listings: terms.listings,
            },
            parent_session,
            child,
            "agent_spawn",
            call,
            &wiring,
        )
        .await;
        let agent = match built {
            Ok(agent) => agent,
            Err(error) => {
                unstarted.roll_back().await;
                return Err(error);
            }
        };
        // What `agent_list` reads to say the child is running.
        let running = parent.materials.core.running_subagents.run(child);
        let built = Built {
            child,
            agent,
            wiring,
            lock: None,
            running,
            conversation: Conversation::new(),
            turn,
            unstarted: Some(unstarted),
        };
        self.open(&runtime, place, parent_session, built, call)
            .await
    }

    async fn follow_up(
        &self,
        parent: &ToolBuilderParams,
        parent_session: Uuid,
        child: Uuid,
        terms: ChildTerms,
        prompt: String,
        call: &ToolContext,
    ) -> Result<StartedChild> {
        let turn = follow_up_turn(prompt)?;
        let pinned = pinned_profile(parent, child, &terms.spec).await?;
        // The registry before the lock: a child at work here is refused, one leaving here or under
        // an edit's claim is waited behind, and the lock's own refusal then means another process.
        let runtime = self.runtime.upgrade().ok_or(MekaError::Leaving)?;
        let place = runtime.open_child(parent_session, Some(child))?;
        if let Some(before) = &place.before {
            before.closed().await;
        }
        let lock = lock_worker(parent, child)?;
        let store = &parent.materials.store;
        retire_what_was_left(store, child).await;
        let binding = worker_binding(parent, pinned.as_deref(), "agent_followup").await?;
        #[cfg(any(test, feature = "testing"))]
        let binding = runtime.child_script_for_test(child, binding);
        let wiring = self.wiring(child, store);
        let agent = Self::build(
            parent,
            &terms.spec,
            WorkerPlacement {
                workspace: terms.workspace,
                binding,
                listings: terms.listings,
            },
            parent_session,
            child,
            "agent_followup",
            call,
            &wiring,
        )
        .await?;
        let running = parent.materials.core.running_subagents.run(child);
        let conversation = worker_conversation(&agent, child).await?;
        record_follow_up(parent, child, &agent, terms.permission).await?;
        let built = Built {
            child,
            agent,
            wiring,
            lock: Some(lock),
            running,
            conversation,
            turn,
            unstarted: None,
        };
        self.open(&runtime, place, parent_session, built, call)
            .await
    }

    async fn steer(
        &self,
        parent: &ToolBuilderParams,
        child: Uuid,
        class: InboxClass,
        body: String,
    ) -> Result<Option<InboxItem>> {
        steer_a_child(&self.runtime, &parent.materials.store, child, class, body).await
    }

    async fn delete(&self, parent: &ToolBuilderParams, child: Uuid) -> Result<()> {
        let Some(runtime) = self.runtime.upgrade() else {
            let store = &parent.materials.store;
            return store.delete_session_unless_attached(child).await.map(drop);
        };
        // Through the catalog's door, which tells each row deleted: one gone already is deleted.
        match runtime.catalog().delete(child).await {
            Err(MekaError::SessionNotFound(_)) => Ok(()),
            deleted => deleted,
        }
    }
}

/// Leave `body` for the sub-agent `child` as `class`, from its parent: through its session while
/// it is at work in `runtime`, which tells the item and cuts its turn at once for an interrupt; in
/// `store` otherwise, told on the process stream and waking nothing, since only its parent's call
/// runs a sub-agent's turn, or told to nobody with no process. Sent before anything is awaited.
pub(super) async fn steer_a_child(
    runtime: &WeakRuntime,
    store: &Store,
    child: Uuid,
    class: InboxClass,
    body: String,
) -> Result<Option<InboxItem>> {
    let item = NewInboxItem {
        class,
        source: Some(STEERED_BY.to_string()),
        body: body.clone(),
        key: None,
    };
    let runtime = runtime.upgrade();
    let sent = runtime.as_ref().and_then(|runtime| {
        runtime.send_if_resident(child, |handle| (handle.enqueue(item), handle.clone()))
    });
    if let Some((sent, to)) = sent {
        match sent.await {
            Ok(enqueued) => return Ok(Some(enqueued.item)),
            // Closing, or an opening that is not the child at work, refused: what it would have
            // read waits for its next follow-up.
            answered if never_served(&to, &answered) => {}
            Err(error) => return Err(error),
        }
    }
    let item = steered(child, class, body)?;
    let enqueued = store.inbox_store().enqueue(item).await?;
    if let (Some(runtime), Some(item)) = (runtime, &enqueued.item) {
        let change = InboxChange::arrived(item.clone(), None);
        runtime.announce(ProcessEvent::Inbox {
            session: child,
            whose: Sharing::Child,
            change,
        });
    }
    Ok(enqueued.item)
}

/// What a child's engine is wired to, made before the engine is built.
pub(super) struct Wiring {
    sink: Arc<Sink>,
    /// Its asker, which puts its questions to its root naming it and serves it its root's files.
    asking: Arc<Asking>,
    /// The write order its sink holds, which its session takes to change an inbox item itself.
    pub(super) write_order: Arc<tokio::sync::Mutex<()>>,
    pub(super) reports: mpsc::Receiver<Report>,
    pub(super) shows_reasoning: Arc<AtomicBool>,
    pub(super) interrupts: watch::Sender<Vec<Uuid>>,
    pub(super) arrivals: Arc<SessionArrivals>,
    /// Where its own children tell it.
    pub(super) heard: mpsc::UnboundedReceiver<ChildNews>,
    /// The port its own children start through.
    children: Arc<SessionChildren>,
}

/// A child built, whose session is to open on it.
struct Built {
    child: Uuid,
    agent: Agent,
    wiring: Wiring,
    /// A followed-up child's lock; a spawn's is its row's guard's until its engine takes it.
    lock: Option<meka_base::fs::FileLock>,
    running: RunningGuard,
    conversation: Conversation,
    turn: meka_agent::TurnInput,
    /// A spawn's row, written now, and its lock: none for a follow-up, whose row holds its
    /// conversation, and stays whatever becomes of the call.
    unstarted: Option<Unstarted>,
}

/// A spawned child's row from just ahead of its write to its handoff: taken back unless the
/// child's session takes its parts, since a row left behind is a sub-agent with no turn, which
/// `agent_list` advertises and `agent_followup` would resume into an empty conversation. Taken
/// back where a step in between fails ([`Self::roll_back`]) and where the call's future is
/// dropped in between, as the turn or the run that holds the call being aborted drops it: neither
/// the step's failure nor the handoff then runs. A call dropped inside the write itself leaves
/// the store to finish it, so the guard knows the row from the moment the store tells its id.
///
/// Not held past the handoff: once the worker has started, a provider error or a cancellation
/// leaves a conversation its parent may still read or follow up on.
struct Unstarted(Option<UnstartedRow>);

/// What taking a spawned child's row back needs.
struct UnstartedRow {
    store: Store,
    runtime: WeakRuntime,
    /// The row's id, once the store has told it, ahead of the row's write: until then the store
    /// was asked for no row, and there is none to take back.
    child: std::sync::OnceLock<Uuid>,
    /// The child's lock, once the write has answered it, which its row may have been written
    /// without, until its engine takes it: the row is taken back under it, so nothing takes the
    /// row in between.
    lock: Option<meka_base::fs::FileLock>,
    /// Whether the row was told created, as it is once its session's parts are made: taken back
    /// from then on, it is told deleted.
    told_created: bool,
}

impl Unstarted {
    /// The row a spawn is about to write in `store`, told on `runtime`'s stream.
    fn new(store: &Store, runtime: &WeakRuntime) -> Self {
        Self(Some(UnstartedRow {
            store: store.clone(),
            runtime: runtime.clone(),
            child: std::sync::OnceLock::new(),
            lock: None,
            told_created: false,
        }))
    }

    /// The store is about to write the row of `child`: it is taken back from here on.
    fn claimed(&self, child: Uuid) {
        if let Some(row) = &self.0 {
            row.child.get_or_init(|| child);
        }
    }

    /// The row is written, under `lock`.
    fn written(&mut self, lock: Option<meka_base::fs::FileLock>) {
        if let Some(row) = self.0.as_mut() {
            row.lock = lock;
        }
    }

    /// The store refused the row's write: there is no row.
    fn unwritten(mut self) {
        self.0 = None;
    }

    /// The child's lock, for its engine, as its session's parts are made, which tell the row
    /// created: what holds the parts holds the lock from here on.
    fn told_created(&mut self) -> Option<meka_base::fs::FileLock> {
        let row = self.0.as_mut()?;
        row.told_created = true;
        row.lock.take()
    }

    /// Take the row back now, for a step that failed, and wait for it: on a task of its own, so
    /// it runs to its end, the row told deleted when it was told created, though the call's
    /// future is dropped meanwhile.
    async fn roll_back(mut self) {
        if let Some(row) = self.0.take()
            && let Err(died) = tokio::spawn(row.take_back()).await
        {
            tracing::warn!("the task taking back a sub-agent's row ended before it did: {died}");
        }
    }

    /// The child's session took its parts: the row is its session's.
    fn started(mut self) {
        self.0 = None;
    }
}

impl Drop for Unstarted {
    fn drop(&mut self) {
        let Some(row) = self.0.take() else {
            return;
        };
        let Some(child) = row.child.get().copied() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(row.take_back());
            }
            Err(_) => tracing::warn!(
                "failed to take back the row of sub-agent {child}, which never started, outside \
                 the runtime"
            ),
        }
    }
}

impl UnstartedRow {
    /// Remove the row, under the child's lock where this still holds it, and tell it deleted when
    /// it was told created and went. A row whose write the store has still to make is removed
    /// behind it, since the store runs its calls in the order they were made.
    async fn take_back(self) {
        let Some(child) = self.child.get().copied() else {
            return;
        };
        if roll_back(&self.store, child).await
            && self.told_created
            && let Some(runtime) = self.runtime.upgrade()
        {
            runtime.announce(ProcessEvent::SessionDeleted { id: child });
        }
    }
}

/// A child's engine and what was built with it, which its session's parts are made of.
pub(super) struct ChildEngine {
    pub(super) agent: Arc<Agent>,
    pub(super) conversation: Conversation,
    pub(super) intake: Intake,
    pub(super) wiring: Wiring,
}

/// What the call holds of its child's one turn: the way to send it until it is sent, then its stop
/// and the end of the turn's `call_gone` until the child answers. Dropped with the call's future,
/// as when the turn or the run that holds the call is aborted or given up on, it ends the child:
/// a turn not sent never is, and the child lets itself go; one sent is stopped as its parent's
/// and given up on at once by the child's session, so the child does not outlive the call.
struct ChildHold {
    turn: Option<oneshot::Sender<ChildTurn>>,
    sent: Option<(TurnCancellation, oneshot::Sender<std::convert::Infallible>)>,
}

impl ChildHold {
    /// Send the child `turn`, whose `call_gone` closes as `holding` is dropped; one whose session
    /// is gone is answered as its task's death.
    fn send(&mut self, turn: ChildTurn, holding: oneshot::Sender<std::convert::Infallible>) {
        let Some(sender) = self.turn.take() else {
            return;
        };
        let stop = turn.cancellation.clone();
        if sender.send(turn).is_ok() {
            self.sent = Some((stop, holding));
        }
    }

    /// The child answered: nothing is left to stop.
    fn answered(&mut self) {
        self.sent = None;
    }
}

impl Drop for ChildHold {
    fn drop(&mut self) {
        if let Some((stop, holding)) = self.sent.take() {
            stop.cancel(CancelReason::Parent);
            drop(holding);
        }
    }
}

/// How many lines of a sub-agent's activity its parent's call shows. The whole block is sent again
/// on every update, since ACP replaces a call's content, so this bounds each update as well as its
/// height.
const MAX_ACTIVITY_LINES: usize = 20;

/// A sub-agent's events: each goes to its own session's sink, and what its parent is shown of them
/// goes to its parent's events too: an advisory notice as it is, and each call it starts as a line
/// of the activity of the call that runs it, while a live view is open on that call. The rest (its
/// words, its reasoning, its results, its checklist, its turn's start and end) is its own stream's
/// alone.
struct ChildEngineEvents {
    own: Arc<dyn Events>,
    parent: Arc<dyn Events>,
    /// The call that runs the sub-agent, by the id its parent's events show it under, while a live
    /// view is open on it. `None` for a call in the background, which shows no activity rather
    /// than sending it under an id that names whatever the id names next.
    call: Option<String>,
    /// What the sub-agent has started, oldest first, at most [`MAX_ACTIVITY_LINES`].
    activity: std::sync::Mutex<VecDeque<String>>,
}

impl ChildEngineEvents {
    fn new(own: Arc<dyn Events>, parent: Arc<dyn Events>, call: Option<String>) -> Self {
        Self {
            own,
            parent,
            call,
            activity: std::sync::Mutex::new(VecDeque::new()),
        }
    }

    /// What of `event` the sub-agent's parent is shown, if anything.
    fn shown_to_parent(&self, event: &EngineEvent) -> Option<EngineEvent> {
        match event {
            // Provider advisories about the sub-agent's request belong in the user's primary UI.
            // A stage direction does not: it says what Meka did with the sub-agent's reply, in
            // the register of the turn it belongs to, and shown in the parent's transcript it
            // would read as a note on the parent's own turn and its own list.
            EngineEvent::Notice(notice) => {
                (notice.kind == NoticeKind::Advisory).then(|| event.clone())
            }
            // Roll the sub-agent's tool calls up into the parent's `agent_spawn` tool call, so a
            // long-running sub-agent shows what it is doing instead of an opaque spinner. Only the
            // call being *started* is recorded: it answers "where is it now", which is the
            // question an unattended run leaves open, and results still arrive in the report.
            EngineEvent::ToolCallStarted {
                name,
                display_summary,
                ..
            } => {
                // Without a parent call there is nothing to attach the activity to, so it is
                // dropped rather than sent against a guessed correlation id.
                let tool_call_id = self.call.clone()?;
                let line = match display_summary {
                    Some(summary) => format!("{name}: {summary}"),
                    None => name.clone(),
                };
                let summary = self.record_activity(line);
                Some(EngineEvent::SubAgentActivity {
                    tool_call_id,
                    summary,
                })
            }
            // A nested sub-agent's activity is already summarized as a `agent_spawn` line in this
            // sub-agent's own record; forwarding it too would have two writers fighting over one
            // tool call's content.
            EngineEvent::SubAgentActivity { .. } => None,
            // Everything else (text deltas, thinking, tool results, checklists, token usage,
            // session lifecycle) is sub-agent chrome the user shouldn't see.
            //
            // [`EngineEvent::ToolCallOutputDelta`] and [`EngineEvent::ToolCallComposing`] must stay
            // in here rather than being forwarded. Both are keyed by the sub-agent's own
            // `tool_use_id`, which names no tool call the client has been told about, so a host
            // that holds state per call would accumulate an entry that nothing ever completes and
            // frees. Composing is the worse of the two: the event that closes it is this level's
            // `ToolCallStarted`, which the arm above turns into a `SubAgentActivity` -- so the id
            // would never be heard from again, and an indicator opened on it would never come down.
            _ => None,
        }
    }

    /// Append `line` and return the whole block to send.
    fn record_activity(&self, line: String) -> String {
        let mut activity = meka_base::sync::lock(&self.activity);
        if activity.len() == MAX_ACTIVITY_LINES {
            activity.pop_front();
        }
        activity.push_back(line);
        activity
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[async_trait]
impl Events for ChildEngineEvents {
    async fn emit(&self, event: EngineEvent) {
        let shown = self.shown_to_parent(&event);
        self.own.emit(event).await;
        if let Some(shown) = shown {
            self.parent.emit(shown).await;
        }
    }

    /// Its own sink's: the sub-agent's own stream is where its reasoning is shown.
    fn may_retry_silently(&self) -> bool {
        self.own.may_retry_silently()
    }
}

/// A child's place in the registry and its running registration, both given up as it closes, and
/// its end told to its parent: as it closes, or, for a child whose task was aborted, as this is
/// dropped.
struct ChildResidence {
    residence: Residence,
    _running: RunningGuard,
    news: mpsc::UnboundedSender<ChildNews>,
    child: Uuid,
    told: AtomicBool,
}

impl Residency for ChildResidence {
    fn leaving(&self) {
        self.residence.leaving();
    }

    fn leave_if_idle(
        &self,
        idle_for: Duration,
        unasked: &dyn Fn() -> bool,
    ) -> std::result::Result<(), Stays> {
        self.residence.leave_if_idle(idle_for, unasked)
    }

    fn ended(&self) {
        if !self.told.swap(true, Ordering::SeqCst)
            && self
                .news
                .send(ChildNews::Ended { child: self.child })
                .is_err()
        {
            tracing::debug!("a child ended for a parent that is gone");
        }
    }
}

impl Drop for ChildResidence {
    fn drop(&mut self) {
        self.ended();
    }
}

/// A point a test holds a task at: said at `reached`, let go at `open`.
#[cfg(any(test, feature = "testing"))]
#[derive(Default)]
pub struct Held {
    pub reached: tokio::sync::Notify,
    pub open: tokio::sync::Notify,
}

#[cfg(any(test, feature = "testing"))]
impl Held {
    pub(crate) async fn here(&self) {
        self.reached.notify_one();
        self.open.notified().await;
    }
}

/// Where a test holds the children a runtime opens from now on: each spawn's call once the write
/// of its row has answered, each one's call once its worker is built and before it sends the turn,
/// and each one's session as it begins to close and once it has answered the call.
#[cfg(any(test, feature = "testing"))]
#[derive(Clone, Default)]
pub struct ChildHolds {
    /// Each spawn's call once the store has answered the write of its row, before the call does
    /// anything with the answer: where a call dropped inside that write is dropped.
    pub written: Option<Arc<Held>>,
    /// Each one's call once its worker is built, before its session is opened on it.
    pub built: Option<Arc<Held>>,
    pub turn: Option<Arc<Held>>,
    pub closing: Option<Arc<Held>>,
    pub answered: Option<Arc<Held>>,
}

#[cfg(test)]
pub(super) mod tests;
