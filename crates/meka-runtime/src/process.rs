//! The process: opening it, the sessions resident in it, the turns they may run at once, and
//! shutting it down.
//!
//! A session is reached by its id, through the registry, which is asked before any lock is taken:
//! a session's file lock refuses a second request from this process exactly as it refuses another
//! process, so only the registry can tell a session resident here from one held elsewhere. The
//! registry hands out the one handle of a session resident here, opens a session that is not in a
//! task of its own behind a handle that exists at once, and hands out a successor for one that is
//! leaving, which opens once the one before it is gone.

use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use meka_agent::Agent;
use meka_base::{
    clock::Clock,
    config::ResolvedConfig,
    error::{MekaError, Result},
    permission::{Permission, SharedPermission},
    turn::{TurnEnding, TurnUsage},
    workspace::{SharedCwd, SharedRoots},
};
/// How long [`Runtime::shutdown`] gives the MCP client to close its servers, which a host's
/// own bound on its way out leaves room for.
pub use meka_mcp::SHUTDOWN_BUDGET;
use meka_provider::ResolvedProfile;
use meka_store::{SessionPatch, SessionSummary, Store, export::RecordedAnswers};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::AbortHandle,
    time::Instant,
};
use uuid::Uuid;

use super::{
    apply::EditQueue,
    arrivals::{SessionArrivals, read_for_turns_in_flight},
    assembly::{
        Assembly, HostServing, RetentionWindows, SessionSpec, SharedDeps, build_session_agent,
        claim_session, migration_context, prepare_mcp_client, refuse_a_spawned_session,
        resolve_profile_switch, resume_working_directory, shutdown_mcp_manager,
        spawn_expiry_sweeper, spawned_refusal, store_path, sweep_expired,
    },
    catalog::profile_fit,
    event::{HighWaterMark, ProfileFit, SessionRecord, SessionSettings},
    handle::{
        Answer, Command, Live, Pending, Released, SessionHandle, Undelivered, answer_later, reply,
    },
    login::LoginTable,
    observer::{Observer, Subscription},
    prompt::{Asking, ClientAnswers, Desk},
    schedules::SessionSchedules,
    session::{
        self, Profiles, Residency, SessionParts, Stays, TurnSlot, TurnSlots, WaitingObserver,
    },
    sink::{Intake, Report, Sink},
    stream::{Entering, ProcessStream, Sharing, Tee},
    tree::{ChildEngine, Children, SessionChildren, SessionRuns},
    watcher::{Waiting, Watcher},
};

// What the process is opened with.

/// What a process opens its runtime with.
pub struct RuntimeSetup {
    /// Built by `main` from the file, the flags and the environment; it holds the config and data
    /// directories.
    pub config: ResolvedConfig,
    /// `Clock::system()` outside tests.
    pub clock: Clock,
    pub serves: Serves,
    pub settings: RuntimeSettings,
    /// A host's own part of serving `config.toml`, which every edit of it asks and applies: none,
    /// what every host serves alone.
    pub serving: Option<Box<dyn HostServing>>,
    /// How the process states an error on an inbox item it puts off or gives up on, as the item's
    /// row keeps it: none, and a put-off records nothing while a give-up keeps what an earlier
    /// attempt recorded.
    pub item_error_text: Option<ItemErrorText>,
    /// How the process words an error inside a sentence of the runtime's own ([`worded`]): the
    /// reason an inbox item keeps once it is given up on for that error, after the account of the
    /// give-up, and what startup refuses a `config.toml` that cannot be served for. None, the
    /// error's own sentence ([`MekaError::sentence`]).
    pub item_reason_text: Option<ItemErrorText>,
    /// The process ends with one turn's answer: its sessions, and the sub-agents they spawn, tell
    /// their model that nothing is approved and nothing delivered later.
    pub one_shot: bool,
    /// Hold an MCP client when no server is configured, for one added while the process runs.
    /// Without a client, a session is offered none of MCP's tools.
    pub mcp_without_servers: bool,
    /// Scripted providers, one script a session.
    #[cfg(any(test, feature = "testing"))]
    pub providers: Option<meka_provider::ProviderFactory>,
    /// Tools every session's registry is given beside its own, for a test whose turns call one.
    #[cfg(any(test, feature = "testing"))]
    pub tools: Vec<Arc<dyn meka_tools::Tool>>,
}

impl RuntimeSetup {
    /// A setup of `config`, `clock`, `serves` and `settings` that serves nothing of a host's own,
    /// words an inbox item's error as the runtime does, is no one-shot and holds no MCP client
    /// while no server is configured; a host names what it does differently.
    pub fn new(
        config: ResolvedConfig,
        clock: Clock,
        serves: Serves,
        settings: RuntimeSettings,
    ) -> Self {
        Self {
            config,
            clock,
            serves,
            settings,
            serving: None,
            item_error_text: None,
            item_reason_text: None,
            one_shot: false,
            mcp_without_servers: false,
            #[cfg(any(test, feature = "testing"))]
            providers: None,
            #[cfg(any(test, feature = "testing"))]
            tools: Vec::new(),
        }
    }
}

/// How a process states an error on an inbox item, from the error to the text the item's row keeps,
/// which the store does not read.
pub type ItemErrorText = Arc<dyn Fn(&MekaError) -> String + Send + Sync>;

/// `error` as a process that words errors with `text` words it inside a sentence of the runtime's
/// own: its own sentence when the process words none. A refusal whose remedy is a command reads
/// in the surface's terms there, as it does where the surface answers the error itself.
pub(super) fn worded(text: Option<&ItemErrorText>, error: &MekaError) -> String {
    match text {
        Some(text) => text(error),
        None => error.sentence(),
    }
}

/// Which sessions the process opens turns for on its own, for the work that waits for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Serves {
    /// The sessions a host holds, and no other (the screen, ACP).
    Held,
    /// Every session no other process holds (`meka serve`).
    Unheld,
    /// None; a host may still start turns (the one-shot, the CLI).
    Nothing,
}

/// How the process runs its sessions, the same for every host.
#[derive(Debug, Clone)]
pub struct RuntimeSettings {
    /// How long an idle session stays resident: none, never let go for idleness.
    pub idle_release: Option<Duration>,
    /// A session let go for idleness is deleted, when nothing in its tree is pinned, scheduled or
    /// waiting in its inbox.
    pub delete_when_idle: bool,
    /// How many turns run at once: none, no limit.
    pub max_concurrent_turns: Option<usize>,
    /// How long an inbox item is tried again for after a turn on it failed, from its enqueue.
    pub inbox_retry_ceiling: Duration,
    /// How long a held turn runs on once no observer whose attachment holds it is attached, and a
    /// prompt stays open once nobody who could answer it is.
    pub reattach_grace: Duration,
    /// How long a shutdown waits for what runs.
    pub shutdown_grace: Duration,
    /// How many of a session's events are kept for an observer that comes back.
    pub replay_events: usize,
    /// Where a session whose row records no working directory opens, when its opening names no
    /// fallback of its own: none, and such a session is refused.
    pub default_directory: Option<PathBuf>,
}

/// How long a resident session may sit idle before its host releases it: `[serve].idle_timeout`
/// when unset, and how long `meka acp`, which has no such key, lets a session sit. A day is long
/// past the point where a client still means to use a session it left alone, and its next request
/// opens it again.
pub const DEFAULT_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// How long an item is retried for before it is given up on, from when it was enqueued:
/// `[serve].inbox_retry_ceiling` when unset, and how long the screen and `meka acp`, which have no
/// such key, retry one. Long enough to ride out a provider blip; short enough that an outage is
/// reported to whoever is waiting rather than left to look like silence.
pub const DEFAULT_INBOX_RETRY_CEILING: std::time::Duration =
    std::time::Duration::from_secs(60 * 60);

/// `[serve].inbox_retry_ceiling` as `serve` states it, [`DEFAULT_INBOX_RETRY_CEILING`] when it is
/// unset: how long a `meka serve` on these settings retries an item, from when it was enqueued.
pub fn inbox_retry_ceiling(serve: Option<&meka_base::config::ServeConfig>) -> Duration {
    serve
        .and_then(|serve| serve.inbox_retry_ceiling)
        .unwrap_or(DEFAULT_INBOX_RETRY_CEILING)
}

/// A session to create.
#[derive(Debug, Clone)]
pub struct NewSession {
    pub level: Permission,
    pub approvals: bool,
    /// The profile it runs on, by name: none, the configured default.
    pub profile: Option<String>,
    pub project: Option<String>,
    /// The working directory.
    pub directory: PathBuf,
    /// The workspace roots beyond the directory, asked of the session: written on its row, when
    /// the row is written now.
    pub roots: Vec<PathBuf>,
    /// The roots this run reaches beside `roots`, which no row records.
    pub run_roots: Vec<PathBuf>,
    /// What the session reads beyond its workspace.
    pub readable_roots: Vec<PathBuf>,
    /// Who answers its prompts: stored on its row, when the row is written now.
    pub answers: ClientAnswers,
    pub write_row: WriteRow,
    /// The id of the token that created the session, for a host that has tokens: written on its
    /// row, when the row is written now.
    pub token_id: Option<String>,
}

/// When a new session's row is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteRow {
    /// As it is created.
    Now,
    /// By its first turn, from what the session holds then.
    AtFirstTurn,
}

/// What one run asks of a session it opens. The level, the profile, the project and the workspace
/// are written to the session's row, as `-r --permission`, `-r --profile` and `-r --project`
/// write them: the profile and the project before the engine is built, the level and the
/// workspace after. With a workspace, its directory is the session's whatever the row records and
/// whatever `fallback_directory` says, and its roots are what the row then records; `roots`, when
/// given too, stands in for the recorded ones in this run alone, and `run_roots` are added to
/// whichever the session runs with. The rest is this run's alone. A session already resident here
/// is handed out as it is, and none of it is asked of it.
#[derive(Debug, Clone, Default)]
pub struct OpenOptions {
    /// None: the recorded level, as `[permissions].enabled` admits it.
    pub level: Option<Permission>,
    pub profile: Option<String>,
    pub project: Option<String>,
    /// The directory the session runs in and the roots it records, written to its row once
    /// nothing can refuse the opening, and only where the row differs. None: the row's.
    pub workspace: Option<Workspace>,
    /// Where a session given no workspace opens when its row records no directory, or one that is
    /// gone, which is warned about. None: the recorded one as it is, and for a row with none the
    /// process's default directory, a row with none refused without one.
    pub fallback_directory: Option<PathBuf>,
    /// The roots this run has in place of the recorded ones, which no row records. None: the
    /// recorded ones, a workspace's when one is given.
    pub roots: Option<Vec<PathBuf>>,
    /// The roots this run reaches beside the others, which no row records.
    pub run_roots: Vec<PathBuf>,
    /// None: nothing beyond the workspace.
    pub readable_roots: Option<Vec<PathBuf>>,
    /// Who answers the session's prompts in this run, never written to the row. None: what the
    /// row records.
    pub answers: Option<ClientAnswers>,
}

/// A directory a session runs in and the workspace roots beyond it, as its row records them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub directory: PathBuf,
    pub roots: Vec<PathBuf>,
}

/// What a shutdown did: what each session it released stopped, and the sessions that had not ended
/// when its wait ran out.
#[derive(Debug, Default)]
pub struct ShutdownReport {
    pub released: Vec<ShutDownSession>,
    /// Aborted where they stood: what they left open, their next holder retires.
    pub aborted: Vec<Option<Uuid>>,
}

/// A session a shutdown released, as its release answered.
#[derive(Debug)]
pub struct ShutDownSession {
    /// The turn that was running, which was stopped, did not end within the grace, and was
    /// settled as a dead one.
    pub abandoned: bool,
}

/// A runtime just opened, and what it has to tell a person at startup.
pub struct Opened {
    pub runtime: Runtime,
    /// The sandbox's warnings: a backend that holds less than the configuration asks.
    pub warnings: Vec<String>,
    /// What the sandbox resolved to, for a host that warns about it as its sessions start.
    pub sandbox: meka_base::sandbox::SandboxState,
}

/// What a process is made over, by each way of opening one.
struct Parts {
    assembly: Assembly,
    /// The preload of device ids wrote `config.toml`.
    wrote_device_ids: bool,
    serving: Option<Box<dyn HostServing>>,
    settings: RuntimeSettings,
    serves: Serves,
    item_error_text: Option<ItemErrorText>,
    item_reason_text: Option<ItemErrorText>,
    stream: Arc<ProcessStream>,
    registry: Arc<Registry>,
    sweeper: Option<tokio::task::JoinHandle<()>>,
    opened_store: Option<Store>,
    #[cfg(any(test, feature = "testing"))]
    providers: Option<meka_provider::ProviderFactory>,
    #[cfg(any(test, feature = "testing"))]
    tools: Vec<Arc<dyn meka_tools::Tool>>,
}

// The process.

/// The process: the store, what the sessions share, and the sessions resident in it. Every clone
/// is the same process. Dropping the last clone without shutting down aborts its sessions and their
/// turns where they stand, as a process that dies does: their locks go with them, and what they
/// leave open, the session's next holder retires.
#[derive(Clone)]
pub struct Runtime {
    process: Arc<Process>,
}

struct Process {
    /// The process held weakly, which what it builds for a session holds: a session's port for its
    /// children.
    itself: WeakRuntime,
    assembly: Assembly,
    /// The serving of the installation, over the same assembly: what every edit runs through.
    installation: SharedDeps,
    /// The edits of the installation waiting, and the task that runs them one at a time.
    edits: EditQueue,
    /// The browser logins, and the tasks that run them.
    logins: Arc<LoginTable>,
    doors: super::doors::Doors,
    settings: RuntimeSettings,
    serves: Serves,
    /// How the process states an error on an inbox item it puts off or gives up on.
    item_error_text: Option<ItemErrorText>,
    /// How the process words an error inside a sentence of the runtime's own.
    item_reason_text: Option<ItemErrorText>,
    /// The highest event id issued, which every session's publisher numbers on from.
    mark: HighWaterMark,
    /// What this process did, which each session's tee and each announcement publish on.
    stream: Arc<ProcessStream>,
    registry: Arc<Registry>,
    slots: Arc<Slots>,
    /// The hourly retention sweeper: none in a process opened for a command.
    sweeper: Option<tokio::task::JoinHandle<()>>,
    /// The store this process opened, which its shutdown checkpoints and closes: none for one it
    /// was handed, which whoever opened it closes.
    opened_store: Option<Store>,
    /// The runtime's own tasks, which hold it weakly.
    tasks: std::sync::Mutex<Vec<AbortHandle>>,
    /// What waits for the sessions, and the schedule sweep: none for a process that serves
    /// nothing.
    watcher: std::sync::OnceLock<Watcher>,
    #[cfg(any(test, feature = "testing"))]
    providers: Option<meka_provider::ProviderFactory>,
    #[cfg(any(test, feature = "testing"))]
    tools: Vec<Arc<dyn meka_tools::Tool>>,
    /// Where a test holds the children opened from now on.
    #[cfg(any(test, feature = "testing"))]
    child_holds: std::sync::Mutex<super::tree::ChildHolds>,
    /// The dormant edits a test holds once before their write.
    #[cfg(test)]
    dormant_holds: std::sync::Mutex<Vec<super::catalog::HeldDormant>>,
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(sweeper) = &self.sweeper {
            sweeper.abort();
        }
        for task in meka_base::sync::lock(&self.tasks).drain(..) {
            task.abort();
        }
        self.registry.abort_every_session();
        self.logins.abort_every_task();
    }
}

/// The process held without keeping it alive: what a task of the runtime holds (the watcher, a
/// child's port).
#[derive(Clone)]
pub struct WeakRuntime {
    process: Weak<Process>,
}

impl WeakRuntime {
    /// The process, while a [`Runtime`] still holds it.
    pub fn upgrade(&self) -> Option<Runtime> {
        self.process.upgrade().map(|process| Runtime { process })
    }

    /// A process that is gone: what a test's session holds when it is built without one.
    #[cfg(test)]
    pub(crate) fn gone_for_test() -> Self {
        Self {
            process: Weak::new(),
        }
    }
}

impl Runtime {
    /// Open the process: the store (migrating it), the provider catalog, the MCP client when a
    /// server is configured or the setup asks for one, and the hourly retention sweeper. Reads no
    /// environment variable, and no file but `config.toml` in the directories its config names, for
    /// the facts a migration needs. Prints nothing: what the sandbox has to tell a person comes
    /// back in [`Opened::warnings`].
    pub async fn open(setup: RuntimeSetup) -> Result<Opened> {
        let RuntimeSetup {
            config,
            clock,
            serves,
            settings,
            serving,
            item_error_text,
            item_reason_text,
            one_shot,
            mcp_without_servers,
            #[cfg(any(test, feature = "testing"))]
            providers,
            #[cfg(any(test, feature = "testing"))]
            tools,
        } = setup;
        // Before the store is opened or a credential resolved, so a misconfigured profile is
        // reported as such rather than as a credential error.
        config.validate()?;
        let context = migration_context(&config.directories)?;
        let stream = Arc::new(ProcessStream::new(&clock, settings.replay_events));
        let store = Store::open(&store_path(&config.directories)?, &context, clock).await?;
        // With no server only when asked: a server added to a running process joins the client,
        // which has to exist for that; without one, every reader takes it for none.
        let mcp = if mcp_without_servers || !config.mcp_servers.is_empty() {
            let mcp = prepare_mcp_client(&config, store.token_store()).await?;
            Some(mcp)
        } else {
            None
        };
        let mut warnings = Vec::new();
        let (mut assembly, wrote_device_ids) =
            Assembly::build(Arc::new(config), store, mcp, Some(&mut warnings)).await?;
        assembly.agent_options.one_shot = one_shot;
        let sandbox = meka_base::sandbox::SandboxState::new(
            assembly.config.sandbox,
            assembly.config.confine_reads,
            assembly.config.network,
            &assembly.sandbox,
        );
        let registry = Arc::new(Registry::default());
        let sweeper = spawn_expiry_sweeper(
            RetentionWindows::from_config(&assembly.config),
            assembly.store.clone(),
            assembly.mcp_manager.as_ref().map(Arc::downgrade),
            {
                let registry = Arc::downgrade(&registry);
                move |swept: &std::collections::BTreeSet<Uuid>| {
                    if let Some(registry) = registry.upgrade() {
                        registry.tell_the_swept(swept);
                    }
                }
            },
        );
        let opened_store = assembly.store.clone();
        let runtime = Self::over(Parts {
            assembly,
            wrote_device_ids,
            serving,
            settings,
            serves,
            item_error_text,
            item_reason_text,
            stream,
            registry,
            sweeper: Some(sweeper),
            opened_store: Some(opened_store),
            #[cfg(any(test, feature = "testing"))]
            providers,
            #[cfg(any(test, feature = "testing"))]
            tools,
        });
        runtime.start_watching();
        runtime.start_applying();
        Ok(Opened {
            runtime,
            warnings,
            sandbox,
        })
    }

    /// A process for one command over `store`, which the caller opened and closes, and the
    /// settings `config` resolves: the catalog on stored sessions, the doors, the installation's
    /// project edits, and none of what a host's process starts. Nothing is validated, connected,
    /// probed, swept, watched or read beyond `config` ([`Assembly::for_commands`]), and no session
    /// opens in it: every door that would make one resident is refused as
    /// [`MekaError::OpensNoSession`]. Its shutdown leaves the store as it was handed.
    pub fn for_commands(config: ResolvedConfig, store: Store) -> Self {
        let stream = Arc::new(ProcessStream::new(store.clock(), 0));
        let runtime = Self::over(Parts {
            assembly: Assembly::for_commands(Arc::new(config), store),
            wrote_device_ids: false,
            serving: None,
            settings: RuntimeSettings {
                idle_release: None,
                delete_when_idle: false,
                max_concurrent_turns: None,
                // Read by sessions alone, and none opens here; a catalog edit a command stopped
                // waiting for is given what a shutdown gives every one past the grace.
                inbox_retry_ceiling: Duration::ZERO,
                reattach_grace: Duration::ZERO,
                shutdown_grace: Duration::ZERO,
                replay_events: 0,
                default_directory: None,
            },
            serves: Serves::Nothing,
            item_error_text: None,
            item_reason_text: None,
            stream,
            registry: Arc::new(Registry::opening_no_session()),
            sweeper: None,
            opened_store: None,
            #[cfg(any(test, feature = "testing"))]
            providers: None,
            #[cfg(any(test, feature = "testing"))]
            tools: Vec::new(),
        });
        runtime.start_applying();
        runtime
    }

    /// The process over `parts`, its own tasks not yet started.
    fn over(parts: Parts) -> Self {
        let Parts {
            assembly,
            wrote_device_ids,
            serving,
            settings,
            serves,
            item_error_text,
            item_reason_text,
            stream,
            registry,
            sweeper,
            opened_store,
            #[cfg(any(test, feature = "testing"))]
            providers,
            #[cfg(any(test, feature = "testing"))]
            tools,
        } = parts;
        let slots = Arc::new(Slots::capped(settings.max_concurrent_turns));
        let installation = SharedDeps::over(assembly.clone(), wrote_device_ids, serving);
        Self {
            process: Arc::new_cyclic(|itself| Process {
                itself: WeakRuntime {
                    process: itself.clone(),
                },
                doors: super::doors::Doors::new(&installation),
                installation,
                edits: EditQueue::default(),
                logins: Arc::default(),
                assembly,
                settings,
                serves,
                item_error_text,
                item_reason_text,
                mark: HighWaterMark::default(),
                stream,
                registry,
                slots,
                sweeper,
                opened_store,
                tasks: std::sync::Mutex::default(),
                watcher: std::sync::OnceLock::new(),
                #[cfg(any(test, feature = "testing"))]
                providers,
                #[cfg(any(test, feature = "testing"))]
                tools,
                #[cfg(any(test, feature = "testing"))]
                child_holds: std::sync::Mutex::default(),
                #[cfg(test)]
                dormant_holds: std::sync::Mutex::default(),
            }),
        }
    }

    /// Start what waits for the sessions, and the schedule sweep, once the process exists to hold
    /// them weakly.
    fn start_watching(&self) {
        let process = &self.process;
        if let Some(watcher) = Watcher::start(
            self,
            &process.assembly,
            process.serves,
            process.settings.inbox_retry_ceiling,
            process.item_error_text.clone(),
        ) && process.watcher.set(watcher).is_err()
        {
            tracing::debug!("the process's watcher was started twice");
        }
        // Under every `Serves`: a turn the process runs is cut for an interrupt another process
        // left, whoever started it.
        let store = process.assembly.store.clone();
        let in_flight = process.slots.in_flight.subscribe();
        self.spawn_task(move |runtime| read_for_turns_in_flight(runtime, store, in_flight));
    }

    /// Something waits for session `id` that this process queued: the one call every producer
    /// makes, which wakes the session or opens it as the process serves it.
    pub(crate) fn tell(&self, id: Uuid, waiting: Waiting) {
        if let Some(watcher) = self.process.watcher.get() {
            watcher.tell(id, waiting);
        }
    }

    /// The process held weakly.
    pub fn downgrade(&self) -> WeakRuntime {
        WeakRuntime {
            process: Arc::downgrade(&self.process),
        }
    }

    /// Run `task` on the process held weakly: it does not keep the process alive, and it is
    /// aborted when the last [`Runtime`] is dropped, as the sessions are.
    pub(crate) fn spawn_task<Task>(&self, task: impl FnOnce(WeakRuntime) -> Task)
    where
        Task: Future<Output = ()> + Send + 'static,
    {
        let spawned = tokio::spawn(task(self.downgrade()));
        let mut tasks = meka_base::sync::lock(&self.process.tasks);
        tasks.retain(|task| !task.is_finished());
        tasks.push(spawned.abort_handle());
    }

    /// Refuse every turn, every edit of the installation and every login from now on as
    /// [`MekaError::Leaving`], and end each login waiting as shut down; what runs goes on, a
    /// login's commit that has begun included.
    pub fn begin_leaving(&self) {
        self.process.slots.leaving.store(true, Ordering::SeqCst);
        self.end_waiting_logins();
    }

    /// Whether the process is leaving: [`Self::begin_leaving`] or a shutdown was called.
    pub(crate) fn is_leaving(&self) -> bool {
        self.process.slots.is_leaving()
    }

    /// Stop every session and shut the process down, in this order: leaving begins, which ends
    /// each login waiting; the watcher,
    /// its schedule sweep and the runtime's own tasks ([`Self::spawn_task`]) end; every session is
    /// released, its turn stopped and waited for up to `shutdown_grace`, then given up on and
    /// settled as a dead one, the outcomes left for its next turn; each answer and each session's
    /// end is waited for, and what had not ended is aborted where it stands; the catalog's edits in
    /// flight are waited for and aborted alike; the leases of the gates the sweep was running are
    /// handed back; the task of every login not committing, each ended as leaving began, is
    /// waited out, though an MCP server's probe may live on to its connector's own bound; the edit
    /// of the installation running is waited for to its end, none starting once leaving began, and
    /// the logins whose commit it answered end; the process stream closes; the hourly sweeper
    /// stops; the MCP client is shut down; what the sandbox granted is released; the store, when
    /// this process opened it, is checkpointed, closed and waited for. No session opens here once
    /// its sessions are released.
    pub async fn shutdown(self) -> ShutdownReport {
        self.begin_leaving();
        // The watcher and its schedule sweep end here, ahead of the sessions' release, so neither
        // opens one meanwhile.
        if let Some(watcher) = self.process.watcher.get() {
            watcher.stop();
        }
        // So does every task the runtime holds from `spawn_task`, ahead of the release for the same
        // reason; there is one, the reads for the turns in flight.
        for task in meka_base::sync::lock(&self.process.tasks).drain(..) {
            task.abort();
        }
        let grace = self.process.settings.shutdown_grace;
        let leaving: Vec<_> = self
            .process
            .registry
            .released_at_shutdown()
            .into_iter()
            .map(|(handle, task)| {
                let released = handle.release_within(grace, Undelivered::Stay);
                (handle, task, released)
            })
            .collect();
        let mut report = ShutdownReport::default();
        let until = Instant::now() + grace + SETTLING;
        for (handle, task, released) in leaving {
            let ended = async {
                let released = released.await;
                handle.closed().await;
                released
            };
            match tokio::time::timeout_at(until, ended).await {
                Ok(released) => {
                    let Released { abandoned, .. } =
                        released.unwrap_or_else(|_| Released::nothing());
                    report.released.push(ShutDownSession { abandoned });
                }
                Err(_) => {
                    task.abort();
                    tracing::warn!(
                        "session {} had not ended within the shutdown's grace; it was aborted",
                        handle
                            .id()
                            .map_or_else(|| "not yet written".to_string(), |id| id.to_string())
                    );
                    report.aborted.push(handle.id());
                }
            }
        }
        // A child is its parent's to release: one still here had its root aborted above, and is
        // aborted where it stands too.
        for (id, task) in self.process.registry.children() {
            task.abort();
            report.aborted.push(id);
        }
        // An edit in flight holds a claim and a session's lock: waited for as the sessions were,
        // and aborted where it stands once the wait has run out, which gives both up.
        for (claim, task) in self.process.registry.claims() {
            if tokio::time::timeout_at(until, claim.closed())
                .await
                .is_err()
            {
                task.abort();
                tracing::warn!(
                    "an edit of session {} had not ended within the shutdown's grace; it was \
                     aborted",
                    claim
                        .id()
                        .map_or_else(|| "not yet written".to_string(), |id| id.to_string())
                );
            }
        }
        if let Some(watcher) = self.process.watcher.get() {
            watcher.give_back_leases().await;
        }
        self.end_logins_at_shutdown().await;
        self.drain_edits().await;
        // A login whose commit the drain answered ends with that answer.
        self.wait_out_logins().await;
        self.process.stream.close();
        if let Some(sweeper) = &self.process.sweeper {
            sweeper.abort();
        }
        if let Some(manager) = self.process.assembly.mcp_manager.clone() {
            shutdown_mcp_manager(manager).await;
        }
        // What the sandbox granted is the process's, not this runtime's: a second runtime in this
        // process would lose its grants here too.
        meka_base::sandbox::release_process_grants();
        // So the process that starts next does not replay a long log.
        if let Some(store) = &self.process.opened_store {
            if let Err(error) = store.checkpoint().await {
                tracing::warn!("failed to checkpoint the store's write-ahead log: {error}");
            }
            store.close().await;
        }
        report
    }

    /// The doors made as the process was opened, which `doors.rs` hands out.
    pub(super) fn doors(&self) -> &super::doors::Doors {
        &self.process.doors
    }

    /// The process stream, which `stream.rs` serves.
    pub(super) fn stream(&self) -> &Arc<ProcessStream> {
        &self.process.stream
    }

    /// The serving of the installation and the queue of its edits, which `apply.rs` runs.
    pub(super) fn installation_edits(&self) -> (&SharedDeps, &EditQueue) {
        (&self.process.installation, &self.process.edits)
    }

    /// Why a write of the installation, or a door that begins one, did not end with the file
    /// served, as one error: what startup refuses the file for reads in the process's words.
    pub(super) fn installation_refusal(
        &self,
        failure: super::assembly::InstallationFailure<MekaError>,
    ) -> MekaError {
        failure.worded(|error| worded(self.process.item_reason_text.as_ref(), error))
    }

    /// The browser logins, which `login.rs` runs.
    pub(super) fn login_table(&self) -> &Arc<LoginTable> {
        &self.process.logins
    }

    /// Every session resident here, leaving ones included, but a claim: what an edit asks of
    /// what runs.
    pub(super) fn residents(&self) -> Vec<SessionHandle> {
        self.process.registry.residents()
    }

    /// The retention sweep, once. Not part of [`Self::open`]: a session is spared by its lock
    /// alone, so a host that resumes one session at startup sweeps once it holds it.
    pub fn sweep_expired(&self) -> Pending<()> {
        let (answer, pending) = answer_later();
        let windows = RetentionWindows::from_config(&self.process.assembly.config);
        let store = self.process.assembly.store.clone();
        let manager = self.process.assembly.mcp_manager.clone();
        let registry = Arc::clone(&self.process.registry);
        tokio::spawn(async move {
            let told = |swept: &std::collections::BTreeSet<Uuid>| registry.tell_the_swept(swept);
            reply(
                answer,
                sweep_expired(windows, &store, manager.as_deref(), told).await,
            );
        });
        pending
    }

    /// Create a session, answered with its handle once it is open, its row written when `new`
    /// asks for it now; with the refusal otherwise, nothing then written and nothing resident.
    pub fn create(&self, new: NewSession) -> Pending<SessionHandle> {
        let (answer, pending) = answer_later();
        let mut residents = self.process.registry.lock();
        if let Err(refused) = residents.admit_a_session() {
            reply(answer, Err(refused));
            return pending;
        }
        let (hand, handed) = oneshot::channel();
        let opening = self.process.opening().created(new, handed, answer);
        let key = residents.key();
        let (handle, task) = session::open(None, opening);
        residents.unwritten.push(Resident::new(key, &handle, &task));
        drop(residents);
        let residence = Residence {
            registry: Arc::clone(&self.process.registry),
            key,
        };
        // After the guard: a task dropped as it was spawned fails this, and its place is given up
        // here.
        if hand.send((handle, residence)).is_err() {
            tracing::debug!("a session's opening ended before it was handed its place");
        }
        pending
    }

    /// The session `id`, as [`Self::session_with`] opens it with nothing asked of it.
    pub fn session(&self, id: Uuid) -> SessionHandle {
        self.session_with(id, OpenOptions::default())
    }

    /// The handle of session `id`, at once: the one resident here, or a session opened in a task of
    /// its own with what `options` asks, served once it has opened, every command sent meanwhile
    /// answered by its refusal if it cannot be. A session that is leaving is succeeded by one that
    /// opens once it is gone, its release given the process's grace when it named none
    /// ([`behind`]). One already resident is handed out as it is, and `options` asks nothing of
    /// it.
    pub fn session_with(&self, id: Uuid, options: OpenOptions) -> SessionHandle {
        let mut residents = self.process.registry.lock();
        residents.index_written();
        let predecessor = match residents.by_id.get_mut(&id) {
            // Only its parent drives a sub-agent.
            Some(resident) if resident.parent.is_some() && !resident.handle.is_gone() => {
                let refused = spawned_refusal(
                    meka_store::SpawnTerms {
                        parent: resident.parent,
                    },
                    id,
                );
                return session::open(Some(id), async { Err(refused) }).0;
            }
            Some(resident) if resident.serves() => return resident.handed_out(),
            Some(resident) if !resident.handle.is_gone() => {
                Some((resident.handle.clone(), resident.lock_left.clone()))
            }
            _ => None,
        };
        // None opens in a process that opens none, nor once a shutdown has released its sessions:
        // whatever it would hold, the store goes from under it.
        if let Err(refused) = residents.admit_a_session() {
            return session::open(Some(id), async { Err(refused) }).0;
        }
        let (predecessor, lock_left) = predecessor.unzip();
        let key = residents.key();
        let (hand, handed) = oneshot::channel();
        let opening =
            self.process
                .opening()
                .stored(id, options, predecessor, lock_left.flatten(), handed);
        let (handle, task) = session::open(Some(id), opening);
        let resident = Resident::new(key, &handle, &task);
        if let Some(superseded) = residents.by_id.insert(id, resident)
            && !superseded.handle.is_gone()
        {
            residents.superseded.push(superseded);
        }
        drop(residents);
        let residence = Residence {
            registry: Arc::clone(&self.process.registry),
            key,
        };
        // After the guard: a task dropped as it was spawned fails this, and its place is given up
        // here.
        if hand.send(residence).is_err() {
            tracing::debug!("a session's opening ended before it was handed its place");
        }
        handle
    }

    /// The handle of session `id` when it is resident here and not leaving; never opens one, and
    /// never hands out a sub-agent's, which only its parent drives.
    pub fn resident(&self, id: Uuid) -> Option<SessionHandle> {
        let mut residents = self.process.registry.lock();
        residents.index_written();
        residents
            .by_id
            .get_mut(&id)
            .filter(|resident| resident.serves() && resident.parent.is_none())
            .map(Resident::handed_out)
    }

    /// The handle of session `id` and what its task shows, read in one step under the registry's
    /// lock, when it is resident here and not leaving: a read, which is not activity, so a reader
    /// that polls does not keep it loaded. Never opens one, and never hands out a sub-agent's,
    /// which only its parent drives.
    pub fn lookup(&self, id: Uuid) -> Option<(SessionHandle, Live)> {
        self.lookup_in(id, Tree::Roots)
    }

    /// [`Self::lookup`] of a session of `tree`: what the runtime reads of a session for itself, a
    /// sub-agent's included when `tree` holds the sub-agents' sessions too, as a listing, the
    /// gauge, the turn in flight and the watcher read it.
    pub(crate) fn lookup_in(&self, id: Uuid, tree: Tree) -> Option<(SessionHandle, Live)> {
        let mut residents = self.process.registry.lock();
        residents.index_written();
        residents
            .by_id
            .get(&id)
            .filter(|resident| resident.serves())
            .filter(|resident| tree == Tree::WithChildren || resident.parent.is_none())
            .map(|resident| (resident.handle.clone(), resident.handle.live()))
    }

    /// Whether the registry has an entry for session `id`, in whatever phase: a session this
    /// process may hold the lock of, which a probe of its lock would take for another process's.
    /// Never opens one, and is not activity.
    pub(crate) fn is_registered(&self, id: Uuid) -> bool {
        let mut residents = self.process.registry.lock();
        residents.index_written();
        residents.by_id.contains_key(&id)
            || residents
                .superseded
                .iter()
                .any(|resident| resident.handle.id() == Some(id))
    }

    /// The sessions resident here that serve whoever asks for them, of `tree`, read in one step
    /// under the registry's lock: what the runtime walks for itself, which is not activity.
    pub(crate) fn serving(&self, tree: Tree) -> Vec<SessionHandle> {
        self.process.registry.serving(tree)
    }

    /// Watch session `id` while it is resident here; never opens one, and refused otherwise, by its
    /// row, as [`MekaError::SubagentNotRunning`] for a sub-agent's and
    /// [`MekaError::SessionNotLoaded`] for any other, or as [`MekaError::Leaving`] once the process
    /// is. The attach is sent under the registry's lock, so the session is not let go for idleness
    /// between being found and being asked. One that closes for another reason with the attach
    /// unread, a sub-agent whose turn has ended or a session its holder lets go, is resident no
    /// longer and is refused by its row too, as is one whose opening fails: why it could not open
    /// is its opener's answer.
    pub fn observe(&self, id: Uuid, observer: Observer) -> Pending<Subscription> {
        let mut residents = self.process.registry.lock();
        residents.index_written();
        let leaving = residents.closed;
        let attached = residents.attach(id, observer).ok();
        drop(residents);
        let (answer, pending) = answer_later();
        if attached.is_none() && leaving {
            reply(answer, Err(MekaError::Leaving));
            return pending;
        }
        let store = self.process.assembly.store.clone();
        tokio::spawn(async move {
            let answered = match attached {
                Some(attached) => attached.answered(&store, id).await,
                None => Err(not_resident(&store, id).await),
            };
            reply(answer, answered);
        });
        pending
    }

    /// Watch session `id` as [`Self::observe`] does while it is resident here, and otherwise, a
    /// sub-agent's, from its next run: attached as that run's session opens, ahead of the turn its
    /// parent's call sends it, so the subscription's first event is the session with no turn in
    /// flight and the run is told to it whole. With nothing resident it is refused first as a
    /// session's place here is ([`MekaError::OpensNoSession`], [`MekaError::Leaving`]), then, any
    /// id but a sub-agent's, by its row as [`Self::observe`] refuses it: it has no run to wait
    /// for. A wait let go of unattached is refused as leaving at a shutdown, and by the row
    /// otherwise; dropping the answer ends the wait.
    pub fn observe_next_run(&self, id: Uuid, observer: Observer) -> Pending<Subscription> {
        let (mut answer, pending) = answer_later();
        let store = self.process.assembly.store.clone();
        let mut residents = self.process.registry.lock();
        residents.index_written();
        let observer = match residents.attach(id, observer) {
            Ok(attached) => {
                drop(residents);
                tokio::spawn(async move { reply(answer, attached.answered(&store, id).await) });
                return pending;
            }
            Err(observer) => observer,
        };
        if let Err(refused) = residents.admit_a_session() {
            drop(residents);
            reply(answer, Err(refused));
            return pending;
        }
        // Kept in the step that found nothing serving, ahead of the row's read: a run that
        // opened during the read would open without it.
        let (attach, attached) = oneshot::channel();
        residents.keep_for_next_run(id, WaitingObserver {
            observer,
            answer: attach,
        });
        drop(residents);
        let registry = Arc::clone(&self.process.registry);
        tokio::spawn(async move {
            let answered = match not_resident(&store, id).await {
                MekaError::SubagentNotRunning(_) => tokio::select! {
                    attached = attached => match attached {
                        Ok(answered) => answered,
                        // Let go of unattached: by a shutdown, or with the parts of a session
                        // that never took them.
                        Err(_) if registry.lock().closed => Err(MekaError::Leaving),
                        Err(_) => Err(not_resident(&store, id).await),
                    },
                    // Dropped with this task, it is waited for no longer.
                    () = answer.closed() => return,
                },
                refused => Err(refused),
            };
            reply(answer, answered);
        });
        pending
    }

    /// How many observers wait for sub-agent `id`'s next run, for a test that sends it once one
    /// does.
    #[cfg(any(test, feature = "testing"))]
    pub fn waiting_for_test(&self, id: Uuid) -> usize {
        self.process
            .registry
            .lock()
            .waiting
            .get(&id)
            .map_or(0, Vec::len)
    }

    /// How many sessions the registry holds, in every phase.
    #[cfg(test)]
    pub(crate) fn registered_for_test(&self) -> usize {
        let residents = self.process.registry.lock();
        residents.by_id.len() + residents.unwritten.len() + residents.superseded.len()
    }

    /// Abort the task of session `id`, resident here, as a process's task dies where it stands.
    #[cfg(test)]
    pub(crate) fn abort_for_test(&self, id: Uuid) {
        if let Some(resident) = self.process.registry.lock().by_id.get(&id) {
            resident.task.abort();
        }
    }

    /// The store, for a test that reads what the runtime wrote.
    #[cfg(any(test, feature = "testing"))]
    pub fn store_for_test(&self) -> Store {
        self.process.assembly.store.clone()
    }

    /// The id of the one session `prefix` begins, as every door takes a session's id.
    pub fn resolve(&self, prefix: &str) -> Pending<Uuid> {
        let (answer, pending) = answer_later();
        let store = self.process.assembly.store.clone();
        let prefix = prefix.to_string();
        tokio::spawn(async move { reply(answer, store.resolve_session_id(&prefix).await) });
        pending
    }
}

impl Process {
    /// What a session's opening is made of.
    fn opening(&self) -> Opening {
        Opening {
            runtime: self.itself.clone(),
            assembly: self.assembly.clone(),
            settings: self.settings.clone(),
            item_error_text: self.item_error_text.clone(),
            item_reason_text: self.item_reason_text.clone(),
            opens_turns: self.serves != Serves::Nothing,
            mark: self.mark.clone(),
            stream: Arc::clone(&self.stream),
            slots: Arc::clone(&self.slots),
            #[cfg(any(test, feature = "testing"))]
            providers: self.providers.clone(),
            #[cfg(any(test, feature = "testing"))]
            tools: self.tools.clone(),
        }
    }
}

// The registry.

/// The sessions resident in this process. Its one lock guards which they are and in what phase:
/// a handle is handed out, a session marked leaving and a session's entry removed under it, each
/// in one step that never waits.
#[derive(Default)]
struct Registry {
    residents: std::sync::Mutex<Residents>,
}

impl Registry {
    /// A registry that admits the catalog's claims and no session: a process's made for a command.
    fn opening_no_session() -> Self {
        Self {
            residents: std::sync::Mutex::new(Residents {
                opens_none: true,
                ..Residents::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Residents> {
        meka_base::sync::lock(&self.residents)
    }

    /// Close the registry to new sessions, and answer the sessions a shutdown releases, with
    /// their tasks: every one resident, leaving or opening, but those left to whoever releases
    /// them.
    fn released_at_shutdown(&self) -> Vec<(SessionHandle, AbortHandle)> {
        let mut residents = self.lock();
        residents.closed = true;
        residents.waiting.clear();
        residents
            .by_id
            .values()
            .chain(&residents.unwritten)
            .chain(&residents.superseded)
            .filter(|resident| shutdown_releases(resident))
            .map(|resident| (resident.handle.clone(), resident.task.clone()))
            .collect()
    }

    /// The sessions of `tree` that serve whoever asks for them, those whose row is not written yet
    /// among them: the one walk of every serving session.
    fn serving(&self, tree: Tree) -> Vec<SessionHandle> {
        let mut residents = self.lock();
        residents.index_written();
        residents
            .by_id
            .values()
            .chain(&residents.unwritten)
            .filter(|resident| resident.serves())
            .filter(|resident| tree == Tree::WithChildren || resident.parent.is_none())
            .map(|resident| resident.handle.clone())
            .collect()
    }

    /// The sub-agents' sessions still here, each with its task.
    fn children(&self) -> Vec<(Option<Uuid>, AbortHandle)> {
        let residents = self.lock();
        residents
            .by_id
            .values()
            .chain(&residents.unwritten)
            .chain(&residents.superseded)
            .filter(|resident| resident.parent.is_some() && !resident.handle.is_gone())
            .map(|resident| (resident.handle.id(), resident.task.clone()))
            .collect()
    }

    /// Every session resident, leaving ones and ones a successor replaced included, but a claim.
    fn residents(&self) -> Vec<SessionHandle> {
        let mut residents = self.lock();
        residents.index_written();
        residents
            .by_id
            .values()
            .chain(&residents.unwritten)
            .chain(&residents.superseded)
            .filter(|resident| resident.phase != Phase::Editing && !resident.handle.is_gone())
            .map(|resident| resident.handle.clone())
            .collect()
    }

    /// Tell each session resident here whose history a retention sweep took rows from, of those
    /// `swept` names: it tells its observers, as its own sweep at a turn's start does.
    fn tell_the_swept(&self, swept: &std::collections::BTreeSet<Uuid>) {
        if swept.is_empty() {
            return;
        }
        for handle in self.residents() {
            if handle.id().is_some_and(|id| swept.contains(&id)) {
                handle.swept();
            }
        }
    }

    /// The catalog's claims, each with the task of the edit that holds it.
    fn claims(&self) -> Vec<(SessionHandle, AbortHandle)> {
        let residents = self.lock();
        residents
            .by_id
            .values()
            .chain(&residents.superseded)
            .filter(|resident| resident.phase == Phase::Editing)
            .map(|resident| (resident.handle.clone(), resident.task.clone()))
            .collect()
    }

    /// Abort every session's task, which takes its turn with it.
    fn abort_every_session(&self) {
        let residents = self.lock();
        for resident in residents
            .by_id
            .values()
            .chain(&residents.unwritten)
            .chain(&residents.superseded)
        {
            resident.task.abort();
        }
    }
}

/// Whether a shutdown releases `resident` itself: every session that is not gone, but one it leaves
/// to whoever releases it. A child is left to its parent, whose release ends it by the same
/// deadline. A claim is no session: the shutdown waits for it after the sessions.
fn shutdown_releases(resident: &Resident) -> bool {
    !resident.handle.is_gone() && resident.phase != Phase::Editing && resident.parent.is_none()
}

/// Which of the sessions resident here a walk of them reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tree {
    /// The roots alone: what only a root has, as outcomes and background runs.
    Roots,
    /// The sub-agents' sessions too: what a turn in flight is, wherever it runs.
    WithChildren,
}

#[derive(Default)]
struct Residents {
    /// The sessions with a row, by its id.
    by_id: HashMap<Uuid, Resident>,
    /// The sessions whose row is not written yet, indexed by its id once it is.
    unwritten: Vec<Resident>,
    /// Sessions leaving that a successor has replaced under their id, until they are gone.
    superseded: Vec<Resident>,
    /// The key the next session is registered under.
    next: u64,
    /// A shutdown has released the sessions: none opens from now on.
    closed: bool,
    /// The process opens no session at all, as one made for a command: the catalog's claims on
    /// stored sessions are all it admits.
    opens_none: bool,
    /// The observers that wait for a sub-agent's next run, by its id, until its session is handed
    /// them with its parts ([`Runtime::child_parts`]).
    waiting: HashMap<Uuid, Vec<WaitingObserver>>,
}

/// An attach sent to a session resident here, under the registry's lock.
struct SentAttach {
    answer: Pending<Subscription>,
    /// The session it was sent to, which [`never_served`] asks of its answer.
    to: SessionHandle,
}

impl SentAttach {
    /// What the session answers; one that never served it is resident no longer, and session
    /// `id` is refused by its row.
    async fn answered(self, store: &Store, id: Uuid) -> Result<Subscription> {
        match self.answer.await {
            answered if never_served(&self.to, &answered) => Err(not_resident(store, id).await),
            answered => answered,
        }
    }
}

/// A session resident here.
struct Resident {
    /// Which session this is: an id can name a session leaving and its successor at once.
    key: u64,
    handle: SessionHandle,
    task: AbortHandle,
    phase: Phase,
    /// When the registry last handed the session out, which its idle clock counts as activity.
    handed_out: Instant,
    /// The session whose sub-agent this one is: none for a root.
    parent: Option<Uuid>,
    /// Where a claim on a fork's copy leaves the copy's lock as it ends, for the opening that
    /// waits behind it: none for a session, and for any other claim.
    lock_left: Option<LockLeft>,
}

/// Where a claim on a fork's copy leaves the copy's lock as it ends, for the opening that waits
/// behind the claim to take over once it is open, and where an opening refused before then leaves
/// it for the fork that takes the copy back: let go in between, the copy could be taken by another
/// process, or opened here without the options its fork asked for.
pub(super) type LockLeft = Arc<std::sync::Mutex<Option<meka_base::fs::FileLock>>>;

/// Where a resident session is in its life, as whoever asks for it is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// It serves whoever asks for it.
    Serving,
    /// A release was asked: whoever asks for the session from now on is handed a successor.
    Leaving,
    /// No session: the catalog's claim on a stored one nothing here holds, for the length of an
    /// edit of its rows. An opening waits behind it as a successor waits for the one leaving, and
    /// another edit waits for it to end.
    Editing,
}

impl Resident {
    /// A session registered as it is asked for: handed out as it is.
    fn new(key: u64, handle: &SessionHandle, task: &tokio::task::JoinHandle<()>) -> Self {
        Self {
            key,
            handle: handle.clone(),
            task: task.abort_handle(),
            phase: Phase::Serving,
            handed_out: Instant::now(),
            parent: None,
            lock_left: None,
        }
    }

    /// Whether the session serves whoever asks for it now: it is not leaving, and not gone.
    fn serves(&self) -> bool {
        self.phase == Phase::Serving && !self.handle.is_gone()
    }

    /// The session's handle, handed out now: activity for its idle clock.
    fn handed_out(&mut self) -> SessionHandle {
        self.handed_out = Instant::now();
        self.handle.clone()
    }
}

impl Residents {
    /// Whether a session may take a place here now: refused as [`MekaError::OpensNoSession`] in a
    /// process that opens none, and as [`MekaError::Leaving`] once a shutdown has released the
    /// sessions. What every door that makes a session resident asks, before anything is taken.
    fn admit_a_session(&self) -> Result<()> {
        if self.opens_none {
            return Err(MekaError::OpensNoSession);
        }
        if self.closed {
            return Err(MekaError::Leaving);
        }
        Ok(())
    }

    fn key(&mut self) -> u64 {
        let key = self.next;
        self.next = self.next.wrapping_add(1);
        key
    }

    /// Send session `id` the attach of `observer`, when it serves whoever asks for it; the
    /// observer is handed back otherwise.
    fn attach(&self, id: Uuid, observer: Observer) -> std::result::Result<SentAttach, Observer> {
        match self.by_id.get(&id).filter(|resident| resident.serves()) {
            Some(resident) => Ok(SentAttach {
                answer: resident.handle.attach_quietly(observer),
                to: resident.handle.clone(),
            }),
            None => Err(observer),
        }
    }

    /// Keep `observer` for the session sub-agent `id` runs in next. Every observer whose wait has
    /// ended meanwhile is let go of here, whichever sub-agent it waited for.
    fn keep_for_next_run(&mut self, id: Uuid, observer: WaitingObserver) {
        self.waiting.retain(|_, waiting| {
            waiting.retain(|waiting| !waiting.answer.is_closed());
            !waiting.is_empty()
        });
        self.waiting.entry(id).or_default().push(observer);
    }

    /// Index by id the sessions told their ids since they were registered.
    fn index_written(&mut self) {
        let (written, unwritten) = std::mem::take(&mut self.unwritten)
            .into_iter()
            .partition::<Vec<_>, _>(|resident| resident.handle.id().is_some());
        self.unwritten = unwritten;
        for resident in written {
            if let Some(id) = resident.handle.id()
                && let Some(superseded) = self.by_id.insert(id, resident)
                && !superseded.handle.is_gone()
            {
                self.superseded.push(superseded);
            }
        }
    }

    fn resident_mut(&mut self, key: u64) -> Option<&mut Resident> {
        self.by_id
            .values_mut()
            .chain(&mut self.unwritten)
            .chain(&mut self.superseded)
            .find(|resident| resident.key == key)
    }

    /// Take the session registered under `key` out, wherever it is: its own entry, never a
    /// successor's.
    fn remove(&mut self, key: u64) {
        self.by_id.retain(|_, resident| resident.key != key);
        self.unwritten.retain(|resident| resident.key != key);
        self.superseded.retain(|resident| resident.key != key);
    }
}

/// A session's place in the registry: marked leaving when a release is asked, and removed when
/// this is dropped, as the session's task drops it once the session has given up its lock and
/// closed, or its opening failed.
pub(super) struct Residence {
    registry: Arc<Registry>,
    key: u64,
}

impl Residence {
    /// Refused as [`MekaError::Leaving`] once a shutdown has released the sessions: an opening
    /// that has not taken its lock by then, a successor that waited out the grace for the session
    /// before it say, does not open, and its commands are answered with the refusal.
    fn unless_shut_down(&self) -> Result<()> {
        if self.registry.lock().closed {
            return Err(MekaError::Leaving);
        }
        Ok(())
    }
}

impl Residency for Residence {
    fn leaving(&self) {
        if let Some(resident) = self.registry.lock().resident_mut(self.key) {
            resident.phase = Phase::Leaving;
        }
    }

    fn leave_if_idle(
        &self,
        idle_for: Duration,
        unasked: &dyn Fn() -> bool,
    ) -> std::result::Result<(), Stays> {
        match self.registry.lock().resident_mut(self.key) {
            Some(resident) if resident.handed_out + idle_for > Instant::now() => {
                Err(Stays::HandedOut(resident.handed_out))
            }
            // Asked in the step `observe` sends its attach under, so the two exclude each other.
            Some(_) if !unasked() => Err(Stays::Asked),
            Some(resident) => {
                resident.phase = Phase::Leaving;
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn reach(&self, session: Uuid) -> Option<SessionHandle> {
        let mut residents = self.registry.lock();
        residents.index_written();
        residents
            .by_id
            .get(&session)
            .filter(|resident| resident.serves())
            .map(|resident| resident.handle.clone())
    }

    fn claimant(&self) -> Option<Claimant> {
        let task = self.registry.lock().resident_mut(self.key)?.task.clone();
        Some(Claimant {
            registry: Arc::clone(&self.registry),
            task,
        })
    }
}

impl Drop for Residence {
    fn drop(&mut self) {
        self.registry.lock().remove(self.key);
    }
}

// A child's place.

/// A child's place in the registry, taken before its lock: its handle, the session of its id it
/// waits behind, and where its parts are handed to its session once its parent's call has built
/// them.
pub(super) struct ChildPlace {
    pub(super) handle: SessionHandle,
    /// The child's session before it, leaving, or an edit's claim on its rows.
    pub(super) before: Option<SessionHandle>,
    pub(super) residence: Residence,
    pub(super) parts: oneshot::Sender<SessionParts>,
}

impl Runtime {
    /// A place for a child of `parent`, asked before any lock is taken: for the stored child
    /// `child` a follow-up runs again, or for a new one. Refused as [`MekaError::Leaving`] once a
    /// shutdown has released the sessions, and a stored child at work here as a follow-up is
    /// refused; a session of its id leaving, or opening only to be refused as a sub-agent's,
    /// or an edit's claim on it, is waited behind. Its session opens on the parts handed to the
    /// place; one never handed them closed without serving, so an edit routed into it meanwhile
    /// is routed again, to the rows.
    pub(super) fn open_child(&self, parent: Uuid, child: Option<Uuid>) -> Result<ChildPlace> {
        let mut residents = self.process.registry.lock();
        residents.index_written();
        residents.admit_a_session()?;
        let before = match child.and_then(|id| residents.by_id.get(&id).map(|found| (id, found))) {
            Some((id, resident)) if resident.serves() && resident.parent.is_some() => {
                return Err(super::children::still_running(id));
            }
            Some((_, resident)) if !resident.handle.is_gone() => Some(resident.handle.clone()),
            _ => None,
        };
        let key = residents.key();
        let (parts, handed) = oneshot::channel();
        let (handle, task) = session::open(child, async move {
            handed.await.map_err(|_| MekaError::SessionClosed)
        });
        let mut resident = Resident::new(key, &handle, &task);
        resident.parent = Some(parent);
        match child {
            Some(id) => {
                if let Some(superseded) = residents.by_id.insert(id, resident)
                    && !superseded.handle.is_gone()
                {
                    residents.superseded.push(superseded);
                }
            }
            None => residents.unwritten.push(resident),
        }
        drop(residents);
        Ok(ChildPlace {
            handle,
            before,
            residence: Residence {
                registry: Arc::clone(&self.process.registry),
                key,
            },
            parts,
        })
    }

    /// What a child's session opens on, `engine` built by its parent's call over its row `row`:
    /// on its parent's place under the cap, opening no turn of its own and never let go for
    /// idleness, its registry its parent's listing, which it does not follow. Told on the process
    /// stream as a sub-agent's, a spawn's as created, the tee built last and told open at once: the
    /// call has opened it whole, nothing of its record waits on its own task, and its residency is
    /// told ahead of the start its parent tells. With the observers that waited for it to run
    /// ([`Self::observe_next_run`]), which it attaches as it opens.
    pub(super) fn child_parts(
        &self,
        engine: ChildEngine,
        row: SessionSummary,
        spawned: bool,
        residency: Box<dyn Residency>,
        parent_call: session::ParentCall,
    ) -> SessionParts {
        let opening = self.process.opening();
        let waiting = self
            .process
            .registry
            .lock()
            .waiting
            .remove(&row.id)
            .unwrap_or_default();
        let ChildEngine {
            agent,
            conversation,
            intake,
            wiring,
        } = engine;
        // A sub-agent's roots are what its spawn handed it, all of which its cell holds: with
        // its parent's scope, what a run added beside the parent's too.
        let mut settings = settings_held(&agent, &agent.cells().roots.get());
        let labels = settings_of(&row, &opening.assembly.config);
        settings.title = labels.title;
        settings.pinned = labels.pinned;
        let profiles = opening.profiles_for(Some(row.id));
        let entering = if spawned {
            Entering::Created(Box::new(SessionRecord {
                profile: profiles.fit(&settings.profile),
                settings: settings.clone(),
                row: Some(row),
            }))
        } else {
            Entering::Stored(row.id)
        };
        let slots: Arc<dyn TurnSlots> = Arc::new(ChildSlots(Arc::clone(&opening.slots)));
        let mut tee = Tee::new(
            &opening.stream,
            Sharing::Child,
            Arc::clone(&slots),
            entering,
        );
        tee.opened();
        SessionParts {
            agent,
            store: opening.assembly.store.clone(),
            conversation,
            settings,
            profiles: Arc::new(profiles),
            reattach_grace: opening.settings.reattach_grace,
            inbox_retry_ceiling: opening.settings.inbox_retry_ceiling,
            item_error_text: opening.item_error_text.clone(),
            item_reason_text: opening.item_reason_text.clone(),
            opens_turns: false,
            intake,
            reports: wiring.reports,
            shows_reasoning: wiring.shows_reasoning,
            slots,
            mark: opening.mark.clone(),
            replay_events: opening.settings.replay_events,
            answers: ClientAnswers::default(),
            desk: Arc::new(Desk::default()),
            residency,
            idle_release: None,
            delete_when_idle: false,
            run_grace: opening.settings.shutdown_grace,
            follows_the_client: false,
            interrupts: wiring.interrupts,
            config: Arc::clone(&opening.assembly.config),
            arrivals: wiring.arrivals,
            write_order: wiring.write_order,
            children: Children::new(wiring.heard),
            parent_call: Some(parent_call),
            waiting,
            tee,
        }
    }

    /// `binding` on the script the test gave the child `id`, in a test that scripts each session
    /// apart.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn child_script_for_test(
        &self,
        id: Uuid,
        binding: ResolvedProfile,
    ) -> ResolvedProfile {
        match &self.process.providers {
            Some(factory) => ResolvedProfile {
                provider: factory(Some(id)),
                ..binding
            },
            None => binding,
        }
    }

    /// Hold the children this runtime opens from now on where `holds` says.
    #[cfg(any(test, feature = "testing"))]
    pub fn hold_children_for_test(&self, holds: super::tree::ChildHolds) {
        *meka_base::sync::lock(&self.process.child_holds) = holds;
    }

    /// Where a test holds the children opened now.
    #[cfg(any(test, feature = "testing"))]
    pub(super) fn child_holds_for_test(&self) -> super::tree::ChildHolds {
        meka_base::sync::lock(&self.process.child_holds).clone()
    }

    /// The dormant edits a test holds, which the catalog keeps and takes.
    #[cfg(test)]
    pub(super) fn dormant_holds_for_test(
        &self,
    ) -> std::sync::MutexGuard<'_, Vec<super::catalog::HeldDormant>> {
        meka_base::sync::lock(&self.process.dormant_holds)
    }
}

// What the catalog asks of the registry.

/// Where an edit of a stored session goes, as the registry decides it in one step.
pub(super) enum Route<T> {
    /// The session is resident here: the edit was sent to its task under the registry's lock, so
    /// it is served in the order it came, behind an opening too, and an idle release that would
    /// leave it unanswered is ruled out in that step. With the session it was sent to, which
    /// [`never_served`] asks of its answer.
    Sent(Pending<T>, SessionHandle),
    /// Nothing here holds the session: the edit holds this claim on it until it ends.
    Claimed(Claim),
    /// The session is leaving, or another edit holds a claim on it: asked again once it is gone.
    After(SessionHandle),
}

/// Whether `answered`, what `handle`'s session answered a command sent to it, says the session
/// never served it: it closed first, or its opening failed, every command then answered with why.
/// Such an answer is the opening's, never the command's, so a caller that sent it to whatever is
/// resident here asks again where nothing here holds the session.
pub(super) fn never_served<T>(handle: &SessionHandle, answered: &Result<T>) -> bool {
    match answered {
        Ok(_) => false,
        Err(MekaError::SessionClosed) => true,
        Err(_) => handle.failed().get().is_some(),
    }
}

/// Wait for `before`, a session leaving here or an edit's claim, to be gone, as whatever asks for
/// its session next does: a release that named no grace is given `grace`, the process's, so a
/// turn that ignores its stop is given up on once it has passed rather than holding what waits
/// behind it for good. A release that named one keeps its own.
pub(super) async fn behind(before: &SessionHandle, grace: Duration) {
    // Its answer is the first release's caller's; a claim never reads it.
    drop(before.release_within(grace, Undelivered::Stay));
    before.closed().await;
}

/// How long the opener of a session nothing here holds waits to ask for its lock once more when it
/// is refused as held. The schedule sweep and the watcher ask whether another process holds a
/// dormant session by taking its lock and letting it go at once, two system calls with nothing
/// awaited between, so an opener refused in that instant was refused for nobody; a holder holds
/// it far longer than this.
pub(super) const PROBE_GRACE: Duration = Duration::from_millis(50);

/// What `take`, a door that takes the lock of a session nothing here holds, answers: asked once
/// more after [`PROBE_GRACE`] when it is refused as [`MekaError::SessionLocked`], since what held
/// the lock may have been a probe of it. How every opener of a dormant session and every edit of
/// its rows under its lock takes it.
pub(super) async fn past_a_probe<T, Taken>(take: impl Fn() -> Taken) -> Result<T>
where
    Taken: Future<Output = Result<T>>,
{
    match take().await {
        Err(MekaError::SessionLocked(_)) => {
            tokio::time::sleep(PROBE_GRACE).await;
            take().await
        }
        taken => taken,
    }
}

impl Runtime {
    /// What the sessions share.
    pub(super) fn assembly(&self) -> &Assembly {
        &self.process.assembly
    }

    /// How long a shutdown waits for what runs, which [`behind`] gives a release that named no
    /// grace.
    pub(super) fn shutdown_grace(&self) -> Duration {
        self.process.settings.shutdown_grace
    }

    /// The profiles session `id` moves to by name, as its opening resolves them.
    pub(super) fn profiles_for(&self, id: Uuid) -> impl Profiles + use<> {
        self.process.opening().profiles_for(Some(id))
    }

    /// What `send` sends session `id`, sent under the registry's lock when the session is resident
    /// here, leaving or not; nothing otherwise. Sending is no activity: the task serving what was
    /// sent decides that.
    pub(super) fn send_if_resident<Sent>(
        &self,
        id: Uuid,
        send: impl FnOnce(&SessionHandle) -> Sent,
    ) -> Option<Sent> {
        self.send_if_resident_in(id, Tree::WithChildren, send)
    }

    /// [`Self::send_if_resident`] to a session of `tree`: a sub-agent's is sent nothing when `tree`
    /// holds the roots alone.
    pub(super) fn send_if_resident_in<Sent>(
        &self,
        id: Uuid,
        tree: Tree,
        send: impl FnOnce(&SessionHandle) -> Sent,
    ) -> Option<Sent> {
        let mut residents = self.process.registry.lock();
        residents.index_written();
        residents
            .by_id
            .get(&id)
            .filter(|resident| {
                resident.phase != Phase::Editing
                    && !resident.handle.is_gone()
                    && (tree == Tree::WithChildren || resident.parent.is_none())
            })
            .map(|resident| send(&resident.handle))
    }

    /// Route an edit of session `id`, in one step under the registry's lock: sent to the session
    /// when it is resident here and serves, after the one leaving or the claim held, and otherwise
    /// claimed for `task`, the edit's, which the claim's entry holds as a session's holds its own.
    /// A claim is refused as [`MekaError::Leaving`] once a shutdown has released the sessions.
    pub(super) fn route<T>(
        &self,
        id: Uuid,
        task: &AbortHandle,
        send: impl FnOnce(&SessionHandle) -> Pending<T>,
    ) -> Result<Route<T>> {
        let mut residents = self.process.registry.lock();
        residents.index_written();
        match residents.by_id.get(&id) {
            Some(resident) if resident.serves() => {
                return Ok(Route::Sent(send(&resident.handle), resident.handle.clone()));
            }
            Some(resident) if !resident.handle.is_gone() => {
                return Ok(Route::After(resident.handle.clone()));
            }
            _ => {}
        }
        if residents.closed {
            return Err(MekaError::Leaving);
        }
        let claim = claim_in(&mut residents, &self.process.registry, id, task, None);
        drop(residents);
        Ok(Route::Claimed(claim))
    }
}

/// Claim `id` in `residents`, `registry`'s, for `task`, the edit's: an entry the claim's holds as a
/// session's holds its own, superseding whatever was there, with `lock_left` where it leaves its
/// lock as it ends.
fn claim_in(
    residents: &mut Residents,
    registry: &Arc<Registry>,
    id: Uuid,
    task: &AbortHandle,
    lock_left: Option<LockLeft>,
) -> Claim {
    let key = residents.key();
    // A mailbox nothing reads, closed as the claim ends: what an opening behind the claim waits
    // for, as a successor waits for the session before it.
    let (mailbox, held) = mpsc::unbounded_channel();
    let (_shown, live) = watch::channel(Live::OPENING);
    let claimed = Resident {
        key,
        handle: SessionHandle::new(mailbox, Arc::new(OnceLock::from(id)), live),
        task: task.clone(),
        phase: Phase::Editing,
        handed_out: Instant::now(),
        parent: None,
        lock_left: lock_left.clone(),
    };
    if let Some(superseded) = residents.by_id.insert(id, claimed)
        && !superseded.handle.is_gone()
    {
        residents.superseded.push(superseded);
    }
    Claim {
        registry: Arc::clone(registry),
        key,
        task: task.clone(),
        lock: None,
        lock_left,
        _held: held,
    }
}

/// An edit's claim on a stored session nothing here holds: its entry in the registry, and the
/// session's lock once the edit takes it. Dropped as the edit ends, in this order: the lock given
/// up, or left for the opening that waits behind a claim on a fork's copy, the entry taken out,
/// and then what waits behind the claim goes on.
pub(super) struct Claim {
    registry: Arc<Registry>,
    key: u64,
    /// The edit's task, which a claim it makes on a fork's copy holds too.
    task: AbortHandle,
    lock: Option<meka_base::fs::FileLock>,
    /// Where the lock is left as the claim ends, for a claim on a fork's copy.
    lock_left: Option<LockLeft>,
    /// The claim's mailbox, which what waits behind the claim waits on: let go last.
    _held: mpsc::UnboundedReceiver<Command>,
}

impl Claim {
    /// Hold the session's lock, `lock`, until the edit ends.
    pub(super) fn hold(&mut self, lock: meka_base::fs::FileLock) {
        self.lock = Some(lock);
    }

    /// Where the claim leaves its lock as it ends, for a claim on a fork's copy: what the copy's
    /// failed opening leaves it in again.
    pub(super) fn lock_left(&self) -> Option<LockLeft> {
        self.lock_left.clone()
    }

    /// What claims a fork's copy for the edit that holds this claim.
    pub(super) fn claimant(&self) -> Claimant {
        Claimant {
            registry: Arc::clone(&self.registry),
            task: self.task.clone(),
        }
    }

    /// End the claim with its lock given up, never left for an opening behind it: what a copy
    /// that is taken back ends with, so the delete that takes it back can lock it.
    pub(super) fn let_go(mut self) {
        drop(self.lock.take());
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let lock = self.lock.take();
        match &self.lock_left {
            // Left for the opening that waits behind the claim, which took a share of the slot as
            // it was asked for; with none, the slot goes with the claim, and the lock with it.
            Some(left) => *meka_base::sync::lock(left) = lock,
            None => drop(lock),
        }
        self.registry.lock().remove(self.key);
    }
}

/// What claims a fork's copy, for the task of the edit that makes it: the registry, and the task
/// the claim's entry holds, which a shutdown aborts when the claim outlives its grace.
#[derive(Clone)]
pub(super) struct Claimant {
    registry: Arc<Registry>,
    task: AbortHandle,
}

impl Claimant {
    /// Claim `id`, a fork's copy whose id was just minted, as an edit claims a stored session
    /// nothing here holds: an opening or an edit of it here waits behind the claim, and an opening
    /// that waits takes over the lock the claim leaves as it ends. None once a shutdown has
    /// released the sessions, the copy then let go as its fork ends.
    pub(super) fn claim_copy(&self, id: Uuid) -> Option<Claim> {
        let mut residents = self.registry.lock();
        if residents.closed {
            return None;
        }
        let left = Some(LockLeft::default());
        let claim = claim_in(&mut residents, &self.registry, id, &self.task, left);
        drop(residents);
        Some(claim)
    }
}

// The turns.

/// How long a turn refused at the cap is told to wait before it is asked for again: the value
/// every host answers with.
const TURN_RETRY_AFTER: Duration = Duration::from_secs(1);

/// How long a shutdown waits, beyond the grace, for a session that gave up on its turn at the grace
/// to settle it and close, before it is aborted where it stands.
const SETTLING: Duration = Duration::from_secs(5);

/// The turns the process runs at once: one count against the cap for every session, the flag that
/// the process is leaving, and the sessions whose own work met the cap, which a slot given back
/// wakes.
struct Slots {
    /// None: no limit.
    cap: Option<usize>,
    leaving: AtomicBool,
    taken: Arc<std::sync::Mutex<Taken>>,
    /// How many turns are in flight, told as it changes: what the process's reads for them wait
    /// on.
    in_flight: watch::Sender<usize>,
}

#[derive(Default)]
struct Taken {
    count: usize,
    /// The children's turns, in flight beside the cap.
    beside: usize,
    waiting: Vec<SessionHandle>,
}

impl Slots {
    fn capped(cap: Option<usize>) -> Self {
        Self {
            cap,
            leaving: AtomicBool::new(false),
            taken: Arc::default(),
            in_flight: watch::channel(0).0,
        }
    }
}

impl TurnSlots for Slots {
    fn take(&self, waiter: Option<&SessionHandle>) -> Result<TurnSlot> {
        if self.leaving.load(Ordering::SeqCst) {
            return Err(MekaError::Leaving);
        }
        let mut taken = meka_base::sync::lock(&self.taken);
        if self.cap.is_some_and(|cap| taken.count >= cap) {
            // Recorded in the step that refused it, so a slot given back meanwhile cannot miss it.
            if let Some(waiter) = waiter
                && !taken
                    .waiting
                    .iter()
                    .any(|waiting| waiting.is_same_session_as(waiter))
            {
                taken.waiting.push(waiter.clone());
            }
            return Err(MekaError::TooManyTurns {
                retry_after: TURN_RETRY_AFTER,
            });
        }
        taken.count += 1;
        self.in_flight.send_replace(taken.count + taken.beside);
        drop(taken);
        let taken = Arc::clone(&self.taken);
        let in_flight = self.in_flight.clone();
        Ok(TurnSlot::new(move || {
            let waiting = {
                let mut taken = meka_base::sync::lock(&taken);
                taken.count = taken.count.saturating_sub(1);
                in_flight.send_replace(taken.count + taken.beside);
                std::mem::take(&mut taken.waiting)
            };
            // Every one: each reads its inbox, one takes the slot, and the rest wait again.
            for waiter in waiting {
                waiter.wake();
            }
        }))
    }

    fn is_leaving(&self) -> bool {
        self.leaving.load(Ordering::SeqCst)
    }
}

impl Slots {
    /// A slot for a child's turn, which runs inside its parent's call on its parent's slot: never
    /// refused nor counted against the cap, so a full process cannot deadlock on its own children,
    /// and counted in flight, which the reads for interrupts left elsewhere wait on.
    fn beside_the_cap(&self) -> TurnSlot {
        let mut taken = meka_base::sync::lock(&self.taken);
        taken.beside += 1;
        self.in_flight.send_replace(taken.count + taken.beside);
        drop(taken);
        let taken = Arc::clone(&self.taken);
        let in_flight = self.in_flight.clone();
        TurnSlot::new(move || {
            let mut taken = meka_base::sync::lock(&taken);
            taken.beside = taken.beside.saturating_sub(1);
            in_flight.send_replace(taken.count + taken.beside);
        })
    }
}

/// The turns of a child's session: each on its parent's place under the cap.
struct ChildSlots(Arc<Slots>);

impl TurnSlots for ChildSlots {
    fn take(&self, _waiter: Option<&SessionHandle>) -> Result<TurnSlot> {
        Ok(self.0.beside_the_cap())
    }

    fn is_leaving(&self) -> bool {
        self.0.is_leaving()
    }
}

// Opening a session.

/// What a session's opening is made of, taken from the process as the session is asked for.
struct Opening {
    /// The process, held weakly by what the opening builds.
    runtime: WeakRuntime,
    assembly: Assembly,
    settings: RuntimeSettings,
    item_error_text: Option<ItemErrorText>,
    item_reason_text: Option<ItemErrorText>,
    opens_turns: bool,
    mark: HighWaterMark,
    stream: Arc<ProcessStream>,
    slots: Arc<Slots>,
    #[cfg(any(test, feature = "testing"))]
    providers: Option<meka_provider::ProviderFactory>,
    #[cfg(any(test, feature = "testing"))]
    tools: Vec<Arc<dyn meka_tools::Tool>>,
}

/// A session's engine and what was built with it.
struct Engine {
    agent: Arc<Agent>,
    reports: mpsc::Receiver<Report>,
    shows_reasoning: Arc<AtomicBool>,
    desk: Arc<Desk>,
    /// The cell of the interrupts the session knows wait, which its engine's arrivals read.
    interrupts: watch::Sender<Vec<Uuid>>,
    /// The engine's arrivals, which the session keeps too: a turn's opening asks it for the
    /// outcomes it carries.
    arrivals: Arc<SessionArrivals>,
    /// The write order its sink holds across a write that answers inbox items and its report.
    write_order: Arc<tokio::sync::Mutex<()>>,
    /// What the children its engine starts tell it.
    children: Children,
}

/// What a session's engine is built for.
struct Built {
    session_id: Option<Uuid>,
    level: Permission,
    approvals: bool,
    directory: PathBuf,
    roots: Vec<PathBuf>,
    readable_roots: Vec<PathBuf>,
    /// The project of a session with no row; the row's otherwise.
    project: Option<String>,
    resolved: ResolvedProfile,
    answers: ClientAnswers,
}

impl Opening {
    /// Open the stored session `id`, once it is handed its place in the registry and the session
    /// before it is gone, in this order: what `options` asks for that the installation does not
    /// have is refused, a workspace directory that is not one, and a sub-agent's session; the lock
    /// is taken and the row read; the directory is decided, a row that records none refused when
    /// there is no workspace and no fallback; what the previous holder left is retired; the
    /// conversation is read; the profile and the project `options` name are written to the row;
    /// the session's settings are read from the row as they left it, and from what this run
    /// decided; the engine is built, with the lock in its slot; and the level and the workspace
    /// `options` asks for are written to the row, last, once nothing can refuse the opening. Every
    /// refusal drops what was taken with it, and nothing before the lock writes.
    async fn stored(
        self,
        id: Uuid,
        options: OpenOptions,
        predecessor: Option<SessionHandle>,
        lock_left: Option<LockLeft>,
        handed: oneshot::Receiver<Residence>,
    ) -> Result<SessionParts> {
        let residence = handed.await.map_err(|_| unplaced())?;
        if let Some(predecessor) = predecessor {
            behind(&predecessor, self.settings.shutdown_grace).await;
        }
        // What a claim on a fork's copy left as it ended stays there until the session holds it:
        // an opening refused before then leaves it for the fork, which takes the copy back under
        // it.
        let lock_left = lock_left.filter(|left| meka_base::sync::lock(left).is_some());
        // Only a fork's copy is opened on a lock its fork left, and its fork tells it created once
        // it is open.
        let entering = match lock_left {
            Some(_) => Entering::Copy(id),
            None => Entering::Stored(id),
        };
        let store = &self.assembly.store;
        let config = &self.assembly.config;
        if let Some(level) = options.level {
            refuse_a_disabled_level(config, level)?;
        }
        if let Some(profile) = &options.profile {
            self.assembly.providers.require_profile(profile)?;
        }
        if let Some(project) = &options.project {
            store.require_project(project).await?;
        }
        // Its roots are taken as a new session's are.
        let workspace = match &options.workspace {
            Some(workspace) => Some(Workspace {
                directory: meka_base::workspace::accept_cwd(&workspace.directory)?,
                roots: workspace.roots.clone(),
            }),
            None => None,
        };
        // Before the lock is taken: a parent holds its sub-agent's lock while it drives it, so the
        // refusal that is true arrives ahead of `SessionLocked`.
        refuse_a_spawned_session(store, Some(id)).await?;
        residence.unless_shut_down()?;
        let (lock, row) = match &lock_left {
            Some(_) => (None, session_row(store, id).await?),
            None => {
                let (lock, row) = past_a_probe(|| store.open_session_row(id)).await?;
                (Some(lock), row)
            }
        };
        // Needs only the row, and refuses before anything is written.
        let directory = match &workspace {
            Some(workspace) => workspace.directory.clone(),
            None => opening_directory(
                id,
                row.cwd.clone(),
                options.fallback_directory.as_deref(),
                self.settings.default_directory.as_deref(),
            )?,
        };
        retire_what_was_left(store, id).await;
        // Read before the repins, so a conversation that cannot be read refuses the opening with
        // the row as it was; the repair the read made is written once nothing can refuse it.
        let loaded = store.load_conversation(id).await?;
        let profiles = self.profiles_for(Some(id));
        let resolved =
            repin_profile(store, &profiles, id, &row, options.profile.as_deref()).await?;
        repin_project(store, id, &row, options.project.as_deref()).await?;
        let mut settings = settings_of(&session_row(store, id).await?, config);
        match options.level {
            Some(level) => settings.level = level,
            // Said once, and only here, where the session runs at the stand-in for a recorded level
            // the configuration excludes: the level is the one `settings_of` read.
            None => {
                let _said = config
                    .enabled_permissions
                    .admit_recorded(row.permission, &format!("session {id}"));
            }
        }
        settings.directory = directory;
        if let Some(workspace) = &workspace {
            settings.roots.clone_from(&workspace.roots);
        }
        if let Some(roots) = &options.roots {
            settings.roots.clone_from(roots);
        }
        let answers = options
            .answers
            .unwrap_or_else(|| stored_answers(row.capabilities_json.as_deref(), id));
        let engine = self
            .engine(Built {
                session_id: Some(id),
                level: settings.level,
                approvals: settings.approvals,
                directory: settings.directory.clone(),
                roots: reached(&settings.roots, &options.run_roots),
                readable_roots: options.readable_roots.clone().unwrap_or_default(),
                project: None,
                resolved,
                answers,
            })
            .await?;
        engine.agent.hydrate_checklist(&loaded.conversation).await;
        let intake = Intake::open(store.clone(), Some(id)).await?;
        // Taken over past the last step that can refuse the opening.
        let lock = match lock {
            Some(lock) => lock,
            None => lock_left
                .and_then(|left| meka_base::sync::lock(&left).take())
                .ok_or_else(|| MekaError::Internal("the copy's lock left its slot".to_string()))?,
        };
        *meka_base::sync::lock(&engine.agent.cells().session_lock) = Some(lock);
        if let Some(repair) = &loaded.repair
            && let Err(error) = engine.agent.save_load_repair(id, repair).await
        {
            tracing::warn!("failed to save the repair of session {id}'s conversation: {error}");
        }
        let conversation = loaded.conversation;
        // Last: an opening refused at any step before leaves the row at the level and in the
        // workspace it had. What the row already says is not written again, so an opening that
        // changes nothing does not move the session in a listing.
        let recorded = SessionPatch {
            permission: options.level.filter(|level| row.permission != Some(*level)),
            cwd: workspace
                .as_ref()
                .map(|workspace| workspace.directory.clone())
                .filter(|directory| row.cwd.as_ref() != Some(directory)),
            roots: workspace
                .map(|workspace| workspace.roots)
                .filter(|roots| row.additional_roots != *roots),
            ..SessionPatch::default()
        };
        if !recorded.is_empty()
            && let Err(error) = store.update_session(id, recorded).await
        {
            tracing::warn!(
                "failed to record the level and the workspace asked for session {id}: {error}"
            );
        }
        Ok(self.parts(
            engine,
            conversation,
            settings,
            intake,
            profiles,
            answers,
            residence,
            entering,
        ))
    }

    /// Open a new session, once it is handed its handle and its place in the registry: `create` is
    /// answered with the handle once the session is open, or with the refusal.
    async fn created(
        self,
        new: NewSession,
        handed: oneshot::Receiver<(SessionHandle, Residence)>,
        answer: Answer<SessionHandle>,
    ) -> Result<SessionParts> {
        let Ok((handle, residence)) = handed.await else {
            let unplaced = unplaced();
            reply(answer, Err(unplaced.clone()));
            return Err(unplaced);
        };
        match self.create(new, &handle, residence).await {
            Ok(parts) => {
                reply(answer, Ok(handle));
                Ok(parts)
            }
            Err(refused) => {
                reply(answer, Err(refused.clone()));
                Err(refused)
            }
        }
    }

    /// What `new` asks is checked before anything is written. Its row, when it asks for one now,
    /// is written locked, and `handle` told its id ahead of the write, so the session is found by
    /// it from the moment the row can be read. Then its engine is built; a refusal after the row
    /// was written gives the lock up and then deletes the row.
    async fn create(
        self,
        new: NewSession,
        handle: &SessionHandle,
        residence: Residence,
    ) -> Result<SessionParts> {
        let store = &self.assembly.store;
        let config = &self.assembly.config;
        refuse_a_disabled_level(config, new.level)?;
        let directory = meka_base::workspace::accept_cwd(&new.directory)?;
        let profiles = self.profiles_for(None);
        // The catalog's default as the process serves it now, which follows an edit of the
        // installation, not the configuration it started on.
        let name = match &new.profile {
            Some(name) => name.clone(),
            None => self
                .assembly
                .providers
                .catalog()
                .default_profile
                .clone()
                .map_err(MekaError::ProfileUnselected)?,
        };
        let resolved = profiles.resolve(&name).await?;
        if let Some(project) = &new.project {
            store.require_project(project).await?;
        }
        residence.unless_shut_down()?;
        let written = match new.write_row {
            WriteRow::Now => {
                let told = |id| handle.written(id);
                Some(write_row(store, &new, &directory, &resolved.profile, told).await?)
            }
            WriteRow::AtFirstTurn => None,
        };
        let session_id = written.as_ref().map(|(id, _)| *id);
        let built = async {
            let engine = self
                .engine(Built {
                    session_id,
                    level: new.level,
                    approvals: new.approvals,
                    directory,
                    roots: reached(&new.roots, &new.run_roots),
                    readable_roots: new.readable_roots.clone(),
                    project: new.project.clone(),
                    resolved,
                    answers: new.answers,
                })
                .await?;
            let intake = Intake::open(store.clone(), session_id).await?;
            let row = match session_id {
                Some(id) => Some(session_row(store, id).await?),
                None => None,
            };
            Ok::<_, MekaError>((engine, intake, row))
        }
        .await;
        let (engine, intake, row) = match built {
            Ok(built) => built,
            Err(refused) => {
                // The lock first: the door that removes the row takes it itself.
                if let Some((id, lock)) = written {
                    drop(lock);
                    discard(store, id).await;
                }
                return Err(refused);
            }
        };
        if let Some((_, lock)) = written {
            *meka_base::sync::lock(&engine.agent.cells().session_lock) = Some(lock);
        }
        let settings = settings_held(&engine.agent, &new.roots);
        let entering = match row {
            Some(row) => Entering::Created(Box::new(SessionRecord {
                profile: profiles.fit(&settings.profile),
                settings: settings.clone(),
                row: Some(row),
            })),
            None => Entering::Unwritten,
        };
        Ok(self.parts(
            engine,
            Default::default(),
            settings,
            intake,
            profiles,
            new.answers,
            residence,
            entering,
        ))
    }

    /// The profiles the session `session` resolves through: the installation's, on its script in a
    /// test that scripts each session apart.
    #[cfg_attr(
        not(test),
        allow(unused_variables, reason = "only a test scripts a session")
    )]
    fn profiles_for(&self, session: Option<Uuid>) -> SessionProfiles {
        SessionProfiles {
            assembly: self.assembly.clone(),
            #[cfg(any(test, feature = "testing"))]
            script: self.providers.as_ref().map(|factory| factory(session)),
        }
    }

    /// A session's engine: the sink and the asker on one channel, and the agent built on the
    /// sink, which it emits to and writes through.
    async fn engine(&self, built: Built) -> Result<Engine> {
        let Built {
            session_id,
            level,
            approvals,
            directory,
            roots,
            readable_roots,
            project,
            resolved,
            answers,
        } = built;
        let store = &self.assembly.store;
        let shows_reasoning = Arc::new(AtomicBool::new(false));
        let (sender, reports) = Sink::channel();
        let (interrupts, waiting) = watch::channel(Vec::new());
        let arrivals = Arc::new(SessionArrivals::new(waiting, sender.clone()));
        let desk = Arc::new(Desk::default());
        let asking = Arc::new(Asking::new(sender.clone(), answers, Arc::clone(&desk)));
        let (news, heard) = mpsc::unbounded_channel();
        let children = Arc::new(SessionChildren::new(
            self.runtime.clone(),
            Arc::clone(&asking),
            news,
        ));
        let runs = Arc::new(SessionRuns::new(
            sender.clone(),
            store.clone(),
            self.runtime.clone(),
        ));
        let sink = Sink::on(store.clone(), sender, Arc::clone(&shows_reasoning));
        let write_order = sink.write_order();
        let ports = meka_tools::Ports {
            children,
            tasks: Arc::clone(&runs) as Arc<dyn meka_tools::task_tools::Tasks>,
            schedules: Arc::new(SessionSchedules::new(Arc::clone(&sink), store.clone())),
        };
        let agent_ports = meka_agent::AgentPorts {
            journal: sink.clone(),
            arrivals: Arc::clone(&arrivals) as Arc<dyn meka_agent::Arrivals>,
            runs,
        };
        let agent = build_session_agent(&self.assembly, ports, agent_ports, SessionSpec {
            session_id,
            permission: SharedPermission::new(level, self.assembly.config.enabled_permissions)
                .with_approvals(approvals),
            events: sink.clone(),
            asks: Arc::clone(&asking) as Arc<dyn meka_base::ports::Asks>,
            files: asking,
            cwd: SharedCwd::new(directory),
            roots: SharedRoots::new(roots),
            read_only_roots: SharedRoots::new(readable_roots),
            context_tokens: Arc::new(AtomicU64::new(0)),
            context_overhead: Arc::new(AtomicU64::new(0)),
            context_window: Arc::new(AtomicU64::new(0)),
            project,
            resolved,
        })
        .await?;
        #[cfg(any(test, feature = "testing"))]
        for tool in &self.tools {
            agent.tool_registry().register_for_test(Arc::clone(tool))?;
        }
        Ok(Engine {
            agent: Arc::new(agent),
            reports,
            shows_reasoning,
            desk,
            interrupts,
            arrivals,
            write_order,
            children: Children::new(heard),
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "one argument per part an opening makes, which the session takes whole"
    )]
    fn parts(
        self,
        engine: Engine,
        conversation: meka_base::conversation::Conversation,
        settings: SessionSettings,
        intake: Intake,
        profiles: SessionProfiles,
        answers: ClientAnswers,
        residence: Residence,
        entering: Entering,
    ) -> SessionParts {
        let Engine {
            agent,
            reports,
            shows_reasoning,
            desk,
            interrupts,
            arrivals,
            write_order,
            children,
        } = engine;
        let slots: Arc<dyn TurnSlots> = self.slots;
        let tee = Tee::new(&self.stream, Sharing::Root, Arc::clone(&slots), entering);
        SessionParts {
            agent,
            store: self.assembly.store.clone(),
            conversation,
            settings,
            profiles: Arc::new(profiles),
            reattach_grace: self.settings.reattach_grace,
            inbox_retry_ceiling: self.settings.inbox_retry_ceiling,
            item_error_text: self.item_error_text,
            item_reason_text: self.item_reason_text,
            opens_turns: self.opens_turns,
            intake,
            reports,
            shows_reasoning,
            slots,
            mark: self.mark,
            replay_events: self.settings.replay_events,
            answers,
            desk,
            residency: Box::new(residence),
            idle_release: self.settings.idle_release,
            delete_when_idle: self.settings.delete_when_idle,
            run_grace: self.settings.shutdown_grace,
            // Every session opened here is a root's, whose registry its build attached.
            follows_the_client: true,
            interrupts,
            write_order,
            tee,
            config: Arc::clone(&self.assembly.config),
            arrivals,
            children,
            parent_call: None,
            waiting: Vec::new(),
        }
    }
}

/// The profiles a session moves to by name, as the installation configures them now; in a test
/// that scripts each session apart, on the session's script.
struct SessionProfiles {
    assembly: Assembly,
    #[cfg(any(test, feature = "testing"))]
    script: Option<Arc<dyn meka_provider::Provider>>,
}

#[async_trait]
impl Profiles for SessionProfiles {
    async fn resolve(&self, name: &str) -> Result<ResolvedProfile> {
        #[cfg(any(test, feature = "testing"))]
        if let Some(script) = &self.script {
            self.assembly.providers.require_profile(name)?;
            return meka_provider::resolved_profile_on(
                &self.assembly.providers,
                name.to_string(),
                Arc::clone(script),
            );
        }
        resolve_profile_switch(&self.assembly, name).await
    }

    fn fit(&self, name: &str) -> ProfileFit {
        profile_fit(&self.assembly.providers, name)
    }
}

/// What an opening answers whose caller never handed it its place in the registry.
fn unplaced() -> MekaError {
    MekaError::Internal("the session's opening was not handed its place".to_string())
}

/// What a level the configuration does not enable is refused as, by the rule
/// `session::check_change` holds a session's own change of level to.
pub(super) fn refuse_a_disabled_level(config: &ResolvedConfig, level: Permission) -> Result<()> {
    let enabled = config.enabled_permissions;
    if enabled.is_enabled(level) {
        Ok(())
    } else {
        Err(enabled.disabled_level(level))
    }
}

/// What a session runs as, by its row: the level the row records as `[permissions].enabled` still
/// admits it, else the configured one; the title a person set, not the one its first words give
/// it; and the directory it records, empty for none. What the opening of a stored session and a
/// reader of a dormant one both read. Says nothing of a recorded level the configuration excludes:
/// whoever runs the session at the stand-in for it does.
pub(crate) fn settings_of(row: &SessionSummary, config: &ResolvedConfig) -> SessionSettings {
    let level = config
        .enabled_permissions
        .admitted(row.permission)
        .unwrap_or(config.permission);
    SessionSettings {
        level,
        approvals: row.approvals,
        profile: row.profile.clone(),
        // The row's spelling of no project is the empty name.
        project: (!row.project.is_empty()).then(|| row.project.clone()),
        directory: row.cwd.clone().unwrap_or_default(),
        roots: row.additional_roots.clone(),
        title: row.title_set.then(|| row.title.clone()),
        pinned: row.pinned_at.is_some(),
    }
}

/// Session `id`'s row, refused as [`MekaError::SessionNotFound`] when the store has none.
pub(super) async fn session_row(store: &Store, id: Uuid) -> Result<SessionSummary> {
    store
        .session_info(id)
        .await?
        .ok_or(MekaError::SessionNotFound(id))
}

/// What a new session's engine holds, as its settings, with the roots asked of it: its cell
/// reaches the run's too. It has no title and no pin yet.
fn settings_held(agent: &Agent, roots: &[PathBuf]) -> SessionSettings {
    let cells = agent.cells();
    SessionSettings {
        level: cells.permission.get(),
        approvals: cells.permission.approvals(),
        profile: agent.profile(),
        project: agent.project(),
        directory: cells.cwd.get(),
        roots: roots.to_vec(),
        title: None,
        pinned: false,
    }
}

/// The roots a session reaches in this run: those asked of it, then the run's own.
fn reached(asked: &[PathBuf], run: &[PathBuf]) -> Vec<PathBuf> {
    asked.iter().chain(run).cloned().collect()
}

/// The directory a session opens in: the one its row records, or `fallback` when the row records
/// none or one that is gone; with no fallback, the recorded one as it is, whether or not it is
/// still there, and for a row that records none the process's `default`, or a refusal without one.
fn opening_directory(
    id: Uuid,
    recorded: Option<PathBuf>,
    fallback: Option<&Path>,
    default: Option<&Path>,
) -> Result<PathBuf> {
    match (recorded, fallback, default) {
        (recorded, Some(fallback), _) => Ok(resume_working_directory(recorded, fallback, Some(id))),
        (Some(recorded), None, _) => Ok(recorded),
        (None, None, Some(default)) => Ok(default.to_path_buf()),
        (None, None, None) => Err(MekaError::Usage(format!(
            "session {id} records no working directory"
        ))),
    }
}

/// The profile a session opens on: the one `asked` names, written to the row once it is known to
/// serve, or the one the row names.
async fn repin_profile(
    store: &Store,
    profiles: &SessionProfiles,
    id: Uuid,
    row: &SessionSummary,
    asked: Option<&str>,
) -> Result<ResolvedProfile> {
    let resolved = profiles.resolve(asked.unwrap_or(&row.profile)).await?;
    if asked.is_some() && row.profile != resolved.profile {
        store
            .update_session(id, SessionPatch {
                profile: Some(resolved.profile.clone()),
                ..SessionPatch::default()
            })
            .await?;
        tracing::info!(
            "moved session {id} onto profile '{profile}'",
            profile = resolved.profile
        );
    }
    Ok(resolved)
}

/// Move the session onto the project `asked` names, refused when the store has none by that name.
async fn repin_project(
    store: &Store,
    id: Uuid,
    row: &SessionSummary,
    asked: Option<&str>,
) -> Result<()> {
    let Some(project) = asked else {
        return Ok(());
    };
    store.require_project(project).await?;
    if row.project != project {
        store
            .update_session(id, SessionPatch {
                project: Some(project.to_string()),
                ..SessionPatch::default()
            })
            .await?;
        tracing::info!("moved session {id} onto project '{project}'");
    }
    Ok(())
}

/// What a turn left open by the session's previous holder ended on, as its row records it: the
/// process that ran it is gone, which is not that its task died.
fn holder_gone() -> MekaError {
    MekaError::Internal("the process that ran the turn ended before the turn did".to_string())
}

/// Retire what the session's previous holder left, which holding its lock now says is gone: each
/// turn row left open is closed as failed, and each task row left running is recorded as
/// interrupted. Nothing else of such a turn is touched: its prompt stays, and its items stay as
/// their rows say. Neither refuses the opening.
pub(super) async fn retire_what_was_left(store: &Store, id: Uuid) {
    let ending = TurnEnding::failed(&holder_gone(), TurnUsage::default());
    match store.turn_store().close_turns_left_open(id, &ending).await {
        Ok(closed) if closed.is_empty() => {}
        Ok(closed) => tracing::info!(
            "{count} turn(s) of session {id} did not survive the last run; recording them as failed",
            count = closed.len()
        ),
        Err(error) => tracing::warn!("failed to retire the turns left open: {error}"),
    }
    claim_session(store, id).await;
}

/// What an observer of session `id` is refused with when it is not resident here, by its row: a
/// sub-agent's runs only inside its parent's call, and any other is one nobody has loaded.
async fn not_resident(store: &Store, id: Uuid) -> MekaError {
    match store.spawn_terms(id).await {
        Ok(Some(_)) => MekaError::SubagentNotRunning(id),
        Ok(None) => MekaError::SessionNotLoaded(id),
        Err(error) => error,
    }
}

/// Write a new session's row, locked: refused, and deleted again, when the lock cannot be taken
/// or its roots written, since a session that cannot be held alone is one this process must not
/// open. `claimed` is told its id ahead of the write.
async fn write_row(
    store: &Store,
    new: &NewSession,
    directory: &Path,
    profile: &str,
    claimed: impl FnOnce(Uuid),
) -> Result<(Uuid, meka_base::fs::FileLock)> {
    let (id, lock) = store
        .create_session_locked(
            Some(directory.to_path_buf()),
            new.level.to_string(),
            new.approvals,
            Some(stored_answers_json(&new.answers)),
            new.token_id.clone(),
            profile,
            new.project.clone().unwrap_or_default(),
            claimed,
        )
        .await?;
    let held = match lock {
        Ok(lock) if new.roots.is_empty() => Ok(lock),
        Ok(lock) => store
            .update_session(id, SessionPatch {
                roots: Some(new.roots.clone()),
                ..SessionPatch::default()
            })
            .await
            .map(|()| lock),
        Err(error) => Err(error),
    };
    match held {
        Ok(lock) => Ok((id, lock)),
        Err(refused) => {
            discard(store, id).await;
            Err(refused)
        }
    }
}

/// Delete the row of a session that could not be opened, unless another process holds it: its
/// lock has gone by now, and a process that resumes the newest session may have taken the row in
/// between, which the plain door would delete under it.
async fn discard(store: &Store, id: Uuid) {
    if let Err(error) = store.delete_session_unless_attached(id).await {
        tracing::warn!("failed to remove session {id}, which could not be opened: {error}");
    }
}

// What a session's row says of its answers.

/// The answers of a client that declared nothing: it answers approvals and nothing else. What a
/// session whose row records none runs with, and one whose record cannot be read.
fn declared_nothing() -> ClientAnswers {
    ClientAnswers {
        approvals: true,
        ..ClientAnswers::default()
    }
}

/// The answers a row records, as the session runs with them.
fn answers_of(recorded: RecordedAnswers) -> ClientAnswers {
    ClientAnswers {
        approvals: recorded.supports_permission_prompts,
        elicitations: recorded.supports_elicitation,
        on_return: recorded.answers_prompts_on_return,
        shows_reasoning: recorded.supports_reasoning_stream,
    }
}

/// Who answers the prompts of the session `row` is, as its row records them: the answers of a
/// client that declared nothing where there is no row, or it records none or what cannot be read.
/// The one read of the record a host makes; only the opening of a session on a record that cannot
/// be read warns of it (`stored_answers`), so a record shown again and again is not warned of each
/// time.
pub fn recorded_answers(row: Option<&SessionSummary>) -> ClientAnswers {
    read_answers(row.and_then(|row| row.capabilities_json.as_deref()))
        .unwrap_or_else(|_| declared_nothing())
}

/// The answers a session's row records, or those of a client that declared nothing for one that
/// records none or what cannot be read, which is warned about.
fn stored_answers(stored: Option<&str>, session: Uuid) -> ClientAnswers {
    read_answers(stored).unwrap_or_else(|error| {
        tracing::warn!(
            "failed to parse the capabilities of session {session}; using the defaults: {error}"
        );
        declared_nothing()
    })
}

/// The answers `stored` holds, those of a client that declared nothing for none, or why it cannot
/// be read: a record that lacks a flag is one this build never wrote, and is not read in part.
fn read_answers(stored: Option<&str>) -> serde_json::Result<ClientAnswers> {
    match stored {
        Some(stored) => RecordedAnswers::read(stored).map(answers_of),
        None => Ok(declared_nothing()),
    }
}

/// `answers` as a session's row records them.
fn stored_answers_json(answers: &ClientAnswers) -> String {
    let recorded = RecordedAnswers {
        supports_reasoning_stream: answers.shows_reasoning,
        supports_permission_prompts: answers.approvals,
        answers_prompts_on_return: answers.on_return,
        supports_elicitation: answers.elicitations,
    };
    serde_json::to_string(&recorded).unwrap_or_else(|error| {
        tracing::warn!("failed to encode a session's capabilities; storing none: {error}");
        "{}".to_string()
    })
}

#[cfg(test)]
pub(super) mod tests;
