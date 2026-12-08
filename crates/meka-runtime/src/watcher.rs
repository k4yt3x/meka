//! What waits for a session, and the schedule sweep.
//!
//! One task of the runtime learns that something waits for a session (an inbox item, a fire, a
//! background outcome) and sends that session a wake, making it resident first when the process
//! may serve it; the session's own loop opens the turn, and the watcher opens none. Work queued in
//! this process tells it directly ([`Watcher::tell`]); work another process queued is found by
//! polling the store, since nothing in the store signals it. A session that is not resident here
//! is opened only for work that is due now: what the poll finds is due by its query, and what the
//! watcher is told of is asked of the store first. It never waits on a session: it sends and goes
//! on, and what an opening it started answers comes back to its own loop.
//!
//! The sweep is [`crate::scheduler`]'s, called as every host calls it: it takes the schedules of
//! the sessions the same rule gives the watcher, probes a gate at its session's live level, and
//! tells the watcher of each fire it queues.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::{StreamExt, stream::FuturesUnordered};
use meka_base::{
    error::{MekaError, Result},
    permission::Permission,
    schedule::Schedule,
};
use meka_store::{Store, inbox::QueuedFire};
use tokio::{sync::mpsc, task::JoinHandle};
use uuid::Uuid;

use super::{
    assembly::Assembly,
    catalog::whose,
    event::InboxChange,
    handle::{Pending, SessionHandle, SessionStatus},
    process::{ItemErrorText, Runtime, Serves, Tree, WeakRuntime},
    session::put_off_for_the_longest_wait,
    stream::{ProcessEvent, ProcessStream},
};
use crate::scheduler::{ResidentPermissions, SchedulerScope};

/// What waits for a session that the watcher is told of.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Waiting {
    /// An item left for it in this process.
    Item,
    /// A fire the sweep queued for it.
    Fire(QueuedFire),
    /// A background run's outcome, which never opens a dormant session: it waits for the
    /// session's next opening.
    Outcome,
}

impl Waiting {
    /// Tell the session behind `handle`: for a fire, answered once the session has told it.
    fn tell(self, handle: &SessionHandle) -> Option<Pending<()>> {
        match self {
            Self::Fire(fire) => Some(handle.arrived(fire.item_id)),
            Self::Item | Self::Outcome => {
                handle.wake();
                None
            }
        }
    }
}

/// The process's watcher and its schedule sweep. Both end with the process: stopped at its
/// shutdown ahead of the sessions' release, or aborted when the last [`Runtime`] is dropped.
pub(crate) struct Watcher {
    told: mpsc::UnboundedSender<(Uuid, Waiting)>,
    store: Store,
    tasks: Mutex<Tasks>,
}

#[derive(Default)]
struct Tasks {
    watching: Option<JoinHandle<()>>,
    sweep: Option<JoinHandle<()>>,
}

impl Watcher {
    /// The watcher of `runtime`, and its sweep while `[schedule].enabled`: none for a process that
    /// serves nothing.
    pub(crate) fn start(
        runtime: &Runtime,
        assembly: &Assembly,
        serves: Serves,
        inbox_retry_ceiling: Duration,
        item_error_text: Option<ItemErrorText>,
    ) -> Option<Self> {
        if serves == Serves::Nothing {
            return None;
        }
        let (told, receiver) = mpsc::unbounded_channel();
        let store = assembly.store.clone();
        let watching = tokio::spawn(watch(runtime.downgrade(), receiver, Watching {
            serves,
            store: store.clone(),
            stream: Arc::clone(runtime.stream()),
            inbox_retry_ceiling,
            item_error_text,
            outcomes: assembly.config.background.enabled,
            poll_interval: assembly.config.schedule.poll_interval,
        }));
        let sweep = assembly
            .config
            .schedule
            .enabled
            .then(|| sweep(runtime, assembly, serves, told.clone()));
        Some(Self {
            told,
            store,
            tasks: Mutex::new(Tasks {
                watching: Some(watching),
                sweep,
            }),
        })
    }

    /// Something waits for `session` that this process queued: the one call for every producer.
    pub(crate) fn tell(&self, session: Uuid, waiting: Waiting) {
        if self.told.send((session, waiting)).is_err() {
            tracing::debug!("work for session {session} was told to a watcher that has ended");
        }
    }

    /// Stop the sweep and the watcher where they stand, at once: neither wakes or opens a session,
    /// nor takes a schedule, from here on. A gate the sweep was running stops with it.
    pub(crate) fn stop(&self) {
        let tasks = meka_base::sync::lock(&self.tasks);
        for task in tasks.sweep.iter().chain(&tasks.watching) {
            task.abort();
        }
    }

    /// Once both have ended, hand back the lease of each schedule whose gate the sweep was running
    /// when it was stopped: due again at the next start rather than once its lease runs out, and
    /// leaving is not counted toward parking it. Waited for first, so nothing the sweep writes
    /// lands after.
    pub(crate) async fn give_back_leases(&self) {
        let Tasks { watching, sweep } = std::mem::take(&mut *meka_base::sync::lock(&self.tasks));
        for task in [sweep, watching].into_iter().flatten() {
            task.abort();
            if let Err(error) = task.await
                && error.is_panic()
            {
                tracing::warn!("the watcher's task panicked: {error}");
            }
        }
        if let Err(error) = self
            .store
            .schedule_store()
            .give_back_gates_cut_short()
            .await
        {
            tracing::warn!("{error}");
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let tasks = meka_base::sync::lock(&self.tasks);
        for task in tasks.watching.iter().chain(&tasks.sweep) {
            task.abort();
        }
    }
}

// The watcher's loop.

/// What the watcher serves by.
struct Watching {
    serves: Serves,
    store: Store,
    /// Where what it does to a session nobody holds here is told.
    stream: Arc<ProcessStream>,
    inbox_retry_ceiling: Duration,
    /// How the process states an error on an inbox item it puts off or gives up on.
    item_error_text: Option<ItemErrorText>,
    /// `[background].enabled`: whether outcomes are looked for.
    outcomes: bool,
    /// `[schedule].poll_interval`, which every poller of the store polls at.
    poll_interval: Duration,
}

/// Whether the work a session is reached for is known to be due now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Due {
    /// The poll found it so, by its own query.
    Now,
    /// The watcher was told of it: the store is not asked yet.
    Unasked,
}

/// The openings the watcher started, each answered once it has ended, with the fire it was started
/// for when it was one.
type Openings = FuturesUnordered<
    Pin<Box<dyn Future<Output = (Uuid, Option<QueuedFire>, Result<SessionStatus>)> + Send>>,
>;

/// The fires handed to sessions resident here, each answered once its session told it: one whose
/// session closed before it could is told by the watcher.
type Handed =
    FuturesUnordered<Pin<Box<dyn Future<Output = (Uuid, QueuedFire, Result<()>)> + Send>>>;

/// What became of the work the watcher was told of.
enum Reached {
    /// Handed to the session, resident here, which tells it, answered on what it holds for a fire.
    Handed(Option<Pending<()>>),
    /// Handed to an opening the watcher started, which [`Watching::opened`] hears the end of.
    Opening,
    /// Handed to nobody: what waits is found again at the next pass.
    Neither,
}

/// The watcher's one loop: at each tick, the sessions with work in the store; at each message, the
/// session it names; at each answer, an opening it started. Ends when the process is gone.
async fn watch(
    runtime: WeakRuntime,
    mut told: mpsc::UnboundedReceiver<(Uuid, Waiting)>,
    watching: Watching,
) {
    let mut ticker = tokio::time::interval(watching.poll_interval);
    // The first tick resolves at once; skipped, as every poller of the store skips it, so the
    // process's startup is not competing with it.
    ticker.tick().await;
    let mut openings = Openings::new();
    let mut handed = Handed::new();
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let Some(runtime) = runtime.upgrade() else {
                    return;
                };
                watching.pass(&runtime, &mut openings).await;
            }
            Some((session, waiting)) = told.recv() => {
                let Some(runtime) = runtime.upgrade() else {
                    return;
                };
                let reached = watching
                    .reach(&runtime, session, waiting, Due::Unasked, &mut openings)
                    .await;
                // A fire is told as arrived at most once, by whoever takes its note: the session
                // that reads it or is handed it, the write of a turn that takes it, `opened` for an
                // opening that ends without one, below for a session that closed before it told
                // it, and here for every other ending.
                match (waiting, reached) {
                    (Waiting::Fire(fire), Reached::Neither) => {
                        watching.tell_arrived(session, fire).await;
                    }
                    (Waiting::Fire(fire), Reached::Handed(Some(told))) => {
                        handed.push(Box::pin(async move { (session, fire, told.await) }));
                    }
                    _ => {}
                }
            }
            Some((session, fire, told)) = handed.next(), if !handed.is_empty() => {
                if let Err(error) = told {
                    tracing::debug!("session {session} did not tell a fire: {error}");
                    watching.tell_arrived(session, fire).await;
                }
            }
            Some((session, fire, answered)) = openings.next(), if !openings.is_empty() => {
                watching.opened(session, fire, answered).await;
            }
        }
    }
}

impl Watching {
    /// One pass over what waits in the store: every root session with an item due now, and every
    /// session resident here with an outcome that wakes a host.
    async fn pass(&self, runtime: &Runtime, openings: &mut Openings) {
        if runtime.is_leaving() {
            return;
        }
        let now = self.store.clock().now();
        match self.store.inbox_store().sessions_with_work(now).await {
            Ok(sessions) => {
                for session in sessions {
                    self.reach(runtime, session, Waiting::Item, Due::Now, openings)
                        .await;
                }
            }
            Err(error) => tracing::warn!("failed to list sessions with inbox work: {error}"),
        }
        if !self.outcomes {
            return;
        }
        // A sub-agent's registry leaves background off, so no task row names its session: a
        // detached sub-agent is its parent's run, whose outcome is its parent's to deliver.
        for handle in runtime.serving(Tree::Roots) {
            let Some(session) = handle.id() else {
                continue;
            };
            match self
                .store
                .background_store()
                .list_undelivered_background_tasks(session)
                .await
            {
                Ok(ready) if ready.iter().any(|task| task.status.wakes_a_host()) => {
                    self.reach(runtime, session, Waiting::Outcome, Due::Now, openings)
                        .await;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!("failed to list the outcomes of session {session}: {error}");
                }
            }
        }
    }

    /// Tell `session` that `waiting` waits for it, a root: no item, fire or outcome the watcher is
    /// told names a sub-agent, whose turns only its parent's call runs. Work `due` does not say is
    /// due, for a session not resident here, is asked of the store first, ahead of any probe: a
    /// fire that joined one waiting out a retry, or an item put off, opens nothing, and the poll
    /// finds it once it is due. Then [`Self::serve`]. Answers what became of the work; the session
    /// it is handed to tells a fire, its answer handed back for the caller to tell it should the
    /// session close first, and the caller tells one handed to nobody.
    async fn reach(
        &self,
        runtime: &Runtime,
        session: Uuid,
        waiting: Waiting,
        due: Due,
        openings: &mut Openings,
    ) -> Reached {
        if due == Due::Unasked
            && !matches!(waiting, Waiting::Outcome)
            && runtime.lookup_in(session, Tree::Roots).is_none()
            && !self.has_work_due(session).await
        {
            return Reached::Neither;
        }
        self.serve(runtime, session, waiting, openings)
    }

    /// Tell `session` of `waiting` when the process serves it, as [`takes`] says: handed to it
    /// when it is resident here, which reads its own inbox; otherwise opened first, for an item or
    /// a fire, the opening's answer joining `openings` with the fire it was started for. An outcome
    /// never opens a dormant session: it waits for the session's next opening. Nothing for a
    /// session leaving or held: what waits is found again at the next pass.
    fn serve(
        &self,
        runtime: &Runtime,
        session: Uuid,
        waiting: Waiting,
        openings: &mut Openings,
    ) -> Reached {
        if !takes(runtime, &self.store, self.serves, session) {
            return Reached::Neither;
        }
        if let Some((handle, _)) = runtime.lookup_in(session, Tree::Roots) {
            return Reached::Handed(waiting.tell(&handle));
        }
        if matches!(waiting, Waiting::Outcome) {
            return Reached::Neither;
        }
        let handle = runtime.session(session);
        // The opening's own answer says whether a fire was told: [`Self::opened`].
        drop(waiting.tell(&handle));
        let fire = match waiting {
            Waiting::Fire(fire) => Some(fire),
            Waiting::Item | Waiting::Outcome => None,
        };
        // Behind the wake, so answered once the opening has ended, with its refusal if it failed.
        openings.push(Box::pin(
            async move { (session, fire, handle.status().await) },
        ));
        Reached::Opening
    }

    /// Whether `session` has an item a turn may take now, as the poll asks of every session.
    async fn has_work_due(&self, session: Uuid) -> bool {
        let now = self.store.clock().now();
        match self
            .store
            .inbox_store()
            .take_pending(session, &[], now)
            .await
        {
            Ok(due) => !due.is_empty(),
            Err(error) => {
                tracing::warn!("failed to read the inbox of session {session}: {error}");
                false
            }
        }
    }

    /// An opening the watcher started has ended. One that failed, for whatever reason, tells the
    /// `fire` it was started for as arrived, which the session would have told had it opened. One
    /// that failed for a reason of the session's own then has its due items put off by the longest
    /// wait, counting the attempt, or given up on past the ceiling, so a session that cannot be
    /// opened is not opened again at every pass. A session another process holds, a sub-agent's
    /// (its parent drives it), one let go meanwhile and a process that is leaving are not this:
    /// nothing of its items is written.
    async fn opened(
        &self,
        session: Uuid,
        fire: Option<QueuedFire>,
        answered: Result<SessionStatus>,
    ) {
        if answered.is_err()
            && let Some(fire) = fire
        {
            self.tell_arrived(session, fire).await;
        }
        let refused = match answered {
            Ok(_)
            | Err(
                MekaError::SessionLocked(_)
                | MekaError::SessionNotDrivable(_)
                | MekaError::SessionClosed
                | MekaError::Leaving,
            ) => return,
            Err(refused) => refused,
        };
        let now = self.store.clock().now();
        let due = match self
            .store
            .inbox_store()
            .take_pending(session, &[], now)
            .await
        {
            Ok(due) => due,
            Err(error) => {
                tracing::warn!("failed to read the inbox of session {session}: {error}");
                return;
            }
        };
        if due.is_empty() {
            tracing::debug!("session {session} could not be opened: {refused}");
            return;
        }
        let whose = match whose(&self.store, session).await {
            Ok(whose) => whose,
            Err(error) => {
                tracing::warn!("failed to read the row of session {session}: {error}");
                return;
            }
        };
        tracing::warn!(
            "the inbox items of session {session} are put off: it could not be opened: {refused}"
        );
        // Written without the session's lock, as every door that leaves an item writes it: only
        // an item still due and as it was read is touched.
        let stated = self.item_error_text.as_ref().map(|text| text(&refused));
        let changes =
            put_off_for_the_longest_wait(&self.store, &due, self.inbox_retry_ceiling, stated).await;
        tracing::debug!(
            "{count} inbox item(s) of session {session} put off or given up on",
            count = changes.len()
        );
        for change in changes {
            self.stream.publish(ProcessEvent::Inbox {
                session,
                whose,
                change: change.failed(&refused),
            });
        }
    }

    /// Tell `fire` of `session` as arrived, as its session tells it ([`InboxChange::untold_fire`]):
    /// for a fire handed to no session, so it is told once all the same. A read that fails leaves
    /// the fire's note: a session that takes the fire in this process later tells it then.
    async fn tell_arrived(&self, session: Uuid, fire: QueuedFire) {
        let whose = match whose(&self.store, session).await {
            Ok(whose) => whose,
            Err(error) => {
                tracing::warn!("failed to read the row of session {session}: {error}");
                return;
            }
        };
        let memory = self.store.scheduler_memory();
        match self.store.inbox_store().get(fire.item_id).await {
            Ok(Some(item)) => {
                if let Some(change) = InboxChange::untold_fire(memory, &item) {
                    self.stream.publish(ProcessEvent::Inbox {
                        session,
                        whose,
                        change,
                    });
                }
            }
            // Gone under that id, as when an occurrence that joined the fire gave it another,
            // which it is told under: nobody is to tell it under this one.
            Ok(None) => memory.forget_untold_fire(fire.item_id),
            Err(error) => tracing::warn!("failed to read inbox item {}: {error}", fire.item_id),
        }
    }
}

/// Whether no process holds session `id`'s lock, asked by taking it and letting it go, which an
/// opener refused in that instant steps past (`process::past_a_probe`). Asked only of a session
/// with no entry in the registry: this process's own lock refuses it as another's would.
fn lock_is_free(store: &Store, id: Uuid) -> bool {
    match store.lock_session(id) {
        Ok(lock) => {
            drop(lock);
            true
        }
        Err(MekaError::SessionLocked(_)) => false,
        // Not that another holds it but that this process could not ask, which it cannot serve
        // either; said loudly, since a process that serves only part of what it should looks like
        // one with nothing to do.
        Err(error) => {
            tracing::warn!(
                "failed to take the lock of session {id}: {error}; this process leaves it alone"
            );
            false
        }
    }
}

// The schedule sweep.

/// The sweep, over the schedules `serves` gives the process; each fire it queues told to the
/// watcher.
fn sweep(
    runtime: &Runtime,
    assembly: &Assembly,
    serves: Serves,
    told: mpsc::UnboundedSender<(Uuid, Waiting)>,
) -> JoinHandle<()> {
    let store = assembly.store.clone();
    let scope = SchedulerScope::Schedules(Arc::new({
        let runtime = runtime.downgrade();
        let store = store.clone();
        move |schedule: &Schedule| {
            runtime
                .upgrade()
                .is_some_and(|runtime| takes(&runtime, &store, serves, schedule.session_id))
        }
    }));
    crate::scheduler::spawn(
        Arc::new(store),
        assembly.config.schedule.clone(),
        assembly.gate_tools.clone(),
        Arc::new(LiveLevels(runtime.downgrade())),
        scope,
        move |schedule, fire| {
            if told
                .send((schedule.session_id, Waiting::Fire(fire)))
                .is_err()
            {
                tracing::debug!("a fire was queued after the watcher ended");
            }
            std::future::ready(())
        },
    )
}

/// Whether `session`, a root, is this process's to serve: what the sweep asks of a schedule's
/// session, since no schedule is a sub-agent's, again at every sweep, and the watcher of a session
/// it would hand work to. None once the process is leaving, since nothing would read its work; one
/// resident here that serves, asked of the registry first; and, when the process serves the
/// sessions no other holds, one with no entry here whose lock is free. A schedule this process
/// cannot serve has its gate run for nothing.
fn takes(runtime: &Runtime, store: &Store, serves: Serves, session: Uuid) -> bool {
    if runtime.is_leaving() {
        return false;
    }
    if runtime.lookup_in(session, Tree::Roots).is_some() {
        return true;
    }
    serves == Serves::Unheld && !runtime.is_registered(session) && lock_is_free(store, session)
}

/// The level a resident session runs at, as its task shows it, read without its mailbox: what a
/// turn reads. A root's, the only kind a schedule is; none for a session not resident here, whose
/// row answers.
struct LiveLevels(WeakRuntime);

#[async_trait::async_trait]
impl ResidentPermissions for LiveLevels {
    async fn live_permission_of(&self, session: Uuid) -> Option<Permission> {
        let (_, live) = self.0.upgrade()?.lookup_in(session, Tree::Roots)?;
        live.settings.map(|settings| settings.level)
    }
}

#[cfg(test)]
mod tests;
