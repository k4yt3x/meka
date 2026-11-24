//! What a session is made of: the materials every agent and tool registry of the session is built
//! from, and the live cells they all read through the same handles.

use std::{collections::HashMap, sync::Arc};

use uuid::Uuid;

use crate::store::Store;

/// What the core tools are built from: the web client, the sandbox, and the `[tools]` filter.
/// Every registry gets these, including a gate probe's, which has no session behind it.
#[derive(Clone)]
pub(crate) struct CoreMaterials {
    pub(crate) web_client: meka_base::config::WebClientConfig,
    pub(crate) sandbox_enabled: bool,
    pub(crate) sandbox_capability: meka_base::sandbox::SandboxCapability,
    pub(crate) sandbox_backend: meka_base::config::SandboxBackend,
    pub(crate) backend_probe: meka_base::sandbox::BackendProbe,
    /// The `[tools]` filter; sub-agents inherit it.
    pub(crate) builtin_filter: meka_base::config::BuiltinToolFilter,
    /// The per-path write locks every registry built from these materials takes.
    pub(crate) write_locks: meka_base::workspace::WriteLocks,
    /// Shared by every session this process builds, so a host can tell which sub-agents are in a
    /// turn.
    pub(crate) running_subagents: RunningSubagents,
    /// Where the installation keeps its config and its data.
    pub(crate) directories: meka_base::paths::Directories,
}

impl CoreMaterials {
    pub(crate) fn from_config(
        config: &meka_base::config::ResolvedConfig,
        builtin_filter: meka_base::config::BuiltinToolFilter,
        sandbox: &meka_base::sandbox::SandboxResolution,
    ) -> Self {
        Self {
            web_client: config.web_client.clone(),
            sandbox_enabled: config.sandbox,
            sandbox_capability: meka_base::sandbox::capability_from_probe(&sandbox.probe),
            sandbox_backend: sandbox.backend,
            backend_probe: sandbox.probe.clone(),
            builtin_filter,
            write_locks: meka_base::workspace::WriteLocks::default(),
            running_subagents: RunningSubagents::default(),
            directories: config.directories.clone(),
        }
    }

    /// Sandbox off and unavailable, default web client, no filter, no installation.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            web_client: meka_base::config::WebClientConfig::default(),
            sandbox_enabled: false,
            sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
            sandbox_backend: meka_base::config::SandboxBackend::Landlock,
            backend_probe: meka_base::sandbox::BackendProbe::Missing {
                reason: "test fixture".to_string(),
            },
            builtin_filter: meka_base::config::BuiltinToolFilter::default(),
            write_locks: meka_base::workspace::WriteLocks::default(),
            running_subagents: RunningSubagents::default(),
            directories: meka_base::paths::Directories::new(None, None),
        }
    }
}

/// The sub-agents this process is running right now, by their session id. A sub-agent is never a
/// resident session of any host: its parent runs it under the parent's runtime, and only the
/// child's file lock knows it is busy, which a reader may not probe (a spawn that cannot take the
/// lock runs the child unlocked and warns, so a probe could cost a child its lock). This is what
/// lets a session record say a sub-agent is in a turn.
#[derive(Clone)]
pub(crate) struct RunningSubagents {
    /// Each running sub-agent with the cell its profile is published in, which a rename reaches.
    running: Arc<std::sync::Mutex<HashMap<Uuid, crate::provider::PublishedProfile>>>,
    /// Every start and end of a run, for a host that announces sub-agents it never sees a
    /// request for: a sub-agent is run by a tool, not by a handler.
    changes: tokio::sync::broadcast::Sender<SubagentChange>,
}

/// What a run of a sub-agent is, as the registry announces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubagentRun {
    /// A spawn: the child's row is new.
    Spawned,
    /// A follow-up on a child that exists.
    Resumed,
    /// The run is over, however it ended.
    Ended,
}

/// One change to a sub-agent's run, as the registry announces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubagentChange {
    pub(crate) child: Uuid,
    pub(crate) run: SubagentRun,
}

impl Default for RunningSubagents {
    fn default() -> Self {
        let (changes, _receiver) = tokio::sync::broadcast::channel(64);
        Self {
            running: Arc::new(std::sync::Mutex::new(HashMap::new())),
            changes,
        }
    }
}

impl RunningSubagents {
    /// Mark `child` as running on `profile`, its cell, for as long as the guard lives: the whole
    /// of a spawn or a follow-up, whether or not the child's lock was taken.
    pub(crate) fn run(
        &self,
        child: Uuid,
        start: SubagentRun,
        profile: &crate::provider::PublishedProfile,
    ) -> RunningGuard {
        meka_base::sync::lock(&self.running).insert(child, profile.clone());
        self.announce(SubagentChange { child, run: start });
        RunningGuard {
            registry: self.clone(),
            child,
        }
    }

    /// Whether this process is running `id` as a sub-agent right now.
    pub(crate) fn is_running(&self, id: Uuid) -> bool {
        meka_base::sync::lock(&self.running).contains_key(&id)
    }

    /// Every sub-agent running now, for a listener that missed some changes.
    pub(crate) fn running_ids(&self) -> Vec<Uuid> {
        meka_base::sync::lock(&self.running)
            .keys()
            .copied()
            .collect()
    }

    /// Call profile `from` by its new name `to` in every running sub-agent's cell, for a rename:
    /// a worker it spawns, and the row its run records when it ends, name the profile the file
    /// now calls it.
    pub(crate) fn rename_profile(&self, from: &str, to: &str) {
        for profile in meka_base::sync::lock(&self.running).values() {
            profile.rename_profile(from, to);
        }
    }

    /// Every change from now on. A receiver that falls behind is told how many it missed.
    pub(crate) fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SubagentChange> {
        self.changes.subscribe()
    }

    fn announce(&self, change: SubagentChange) {
        // No receiver is the ordinary case for every host but `meka serve`.
        if self.changes.send(change).is_err() {
            tracing::trace!("no host is listening for sub-agent runs");
        }
    }
}

/// Clears the child from the registry when the run that registered it ends, however it ends.
pub(crate) struct RunningGuard {
    registry: RunningSubagents,
    child: Uuid,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        meka_base::sync::lock(&self.registry.running).remove(&self.child);
        self.registry.announce(SubagentChange {
            child: self.child,
            run: SubagentRun::Ended,
        });
    }
}

/// What a session is made of and never changes while it runs. Every agent built for the session,
/// and every sub-agent spawned from it, shares these by handle; a sub-agent narrows what it may
/// reach through its own registry and permission, never through a different set of materials.
#[derive(Clone)]
pub(crate) struct SessionMaterials {
    pub(crate) core: CoreMaterials,
    pub(crate) skills: Arc<meka_base::skills::SkillCache>,
    /// Whether the root agent gets `skill_write`, `skill_edit` and `skill_delete`. Never a
    /// sub-agent.
    pub(crate) skills_agent_managed: bool,
    pub(crate) memories: Arc<crate::store::memory::MemoryStore>,
    pub(crate) store: Store,
    /// Every profile the process configured, so a sub-agent can be built on one its parent
    /// chose rather than the one it is running on.
    pub(crate) providers: Arc<crate::provider::ProviderRegistry>,
    /// The MCP manager, held weakly: it holds every attached registry, which holds the tools that
    /// hold this, and a strong reference would keep a closed session alive until exit.
    pub(crate) mcp_manager: Option<std::sync::Weak<crate::mcp::McpClientManager>>,
    /// The session's counters. Sub-agents share them, so `/status` shows the whole cost.
    pub(crate) session_stats: Arc<meka_base::stats::SessionStats>,
    pub(crate) schedule: meka_base::config::ResolvedScheduleConfig,
    pub(crate) background: meka_base::config::ResolvedBackgroundConfig,
    pub(crate) subagents: meka_base::config::ResolvedSubagentsConfig,
}

/// The id of the session the cells belong to, shared by handle between the agent, every tool that
/// scopes its work to the session, and the host. `None` until the first turn creates the row; a
/// host that knows the row seeds it, and `/fork` moves it to the copy.
///
/// A `std` lock rather than a `tokio` one: a read copies one `Uuid` and is never held across an
/// `.await`, so no reader needs an executor to take it. Poisoning is recovered through
/// [`meka_base::sync`] like every other `std` lock in the tree.
#[derive(Clone, Default)]
pub(crate) struct SharedSessionId(Arc<std::sync::RwLock<Option<Uuid>>>);

impl SharedSessionId {
    pub(crate) fn new(id: Option<Uuid>) -> Self {
        Self(Arc::new(std::sync::RwLock::new(id)))
    }

    pub(crate) fn get(&self) -> Option<Uuid> {
        *meka_base::sync::read(&self.0)
    }

    pub(crate) fn set(&self, id: Uuid) {
        *meka_base::sync::write(&self.0) = Some(id);
    }
}

/// The project a session is on, shared by handle between the agent, the memory tools and the
/// host, so a move through any surface reaches every reader. `None` for a session on no project.
///
/// A `std` lock rather than a `tokio` one, for the reason [`SharedSessionId`] gives.
#[derive(Clone, Default)]
pub(crate) struct SharedProject(Arc<std::sync::RwLock<Option<String>>>);

impl SharedProject {
    pub(crate) fn new(project: Option<String>) -> Self {
        Self(Arc::new(std::sync::RwLock::new(project)))
    }

    pub(crate) fn get(&self) -> Option<String> {
        meka_base::sync::read(&self.0).clone()
    }

    pub(crate) fn set(&self, project: Option<String>) {
        *meka_base::sync::write(&self.0) = project;
    }
}

/// The live state of one session: the cells that change as it runs, read by every tool and by the
/// agent through the same handles, so a change made through any one of them reaches all of them.
#[derive(Clone)]
pub(crate) struct SessionCells {
    pub(crate) permission: meka_base::permission::SharedPermission,
    pub(crate) cwd: meka_base::workspace::SharedCwd,
    pub(crate) roots: meka_base::workspace::SharedRoots,
    /// Directories the session may read but not write, beyond its roots: what a parent's
    /// `additional_readable_directories` handed a sub-agent, or each
    /// `--additional-readable-directory` on a run. Empty on every other session.
    pub(crate) read_only_roots: meka_base::workspace::SharedRoots,
    /// Whether this session's reads are confined, and to what beyond its roots: the process's
    /// boundary from the configuration, or one a spawn switched on for a sub-agent
    /// ([`meka_base::workspace::ReadBoundary::for_worker`]).
    pub(crate) read_boundary: meka_base::workspace::ReadBoundary,
    /// What this session's confined commands and `web_fetch` may reach: `[permissions].network`
    /// for a root session, and what its spawn stated, never wider than its parent's, for a
    /// sub-agent.
    pub(crate) network: meka_base::config::Network,
    pub(crate) session_id: SharedSessionId,
    /// The project the session is on, which decides the memory tier its writes land in and the
    /// tiers it sees. A sub-agent's is read off its parent's at spawn and again at every
    /// follow-up, as its profile is, and its row is rewritten to what it ran under after each.
    pub(crate) project: SharedProject,
    pub(crate) checklist: meka_base::checklist::SharedChecklist,
    /// What the session runs on, published so a switch reaches everything holding this.
    pub(crate) profile: crate::provider::PublishedProfile,
    /// Tokens in context after the last provider round; a frontend gauge holds the same cell.
    pub(crate) context_tokens: Arc<std::sync::atomic::AtomicU64>,
    /// Tokens a whole read has charged for what it returned since that round, which the provider
    /// has not yet measured; every other tool's result is bounded by the spill and lands in the
    /// next measurement uncharged. Cleared by [`Self::record_context_tokens`], the one place a
    /// measurement lands.
    pub(crate) context_reserved: Arc<std::sync::atomic::AtomicU64>,
    /// Estimated fixed overhead (system prompt and tool schemas); `context_check` reads it.
    pub(crate) context_overhead: Arc<std::sync::atomic::AtomicU64>,
    /// Background tool calls in flight; inert unless `[background] enabled`.
    pub(crate) background_tasks: crate::background::BackgroundTasks,
    /// Where prompts, progress, live output and every other event of this session go.
    pub(crate) frontend: Arc<dyn meka_base::frontend::Frontend>,
    /// The lock on the session, when this process created or adopted it. One slot rather than a
    /// field on each holder, so `/fork` can replace it and a host can drop it after its last
    /// message rather than whenever the agent falls out of scope.
    pub(crate) session_lock: crate::store::SessionLockSlot,
    /// A compaction `context_compact` asked for, drained by the turn loop once the batch's results
    /// are in. Inert on a sub-agent, which is registered no `context_*` tool.
    pub(crate) pending_compaction: PendingCompaction,
}

impl SessionCells {
    /// The cells of a session that has not run yet: no session id, an empty checklist, fresh
    /// gauges, nothing in the background, and reads unconfined but for the installation's own
    /// directories.
    pub(crate) fn new(
        permission: meka_base::permission::SharedPermission,
        cwd: meka_base::workspace::SharedCwd,
        roots: meka_base::workspace::SharedRoots,
        profile: crate::provider::PublishedProfile,
        frontend: Arc<dyn meka_base::frontend::Frontend>,
        directories: &meka_base::paths::Directories,
    ) -> Self {
        Self {
            permission,
            cwd,
            roots,
            read_only_roots: meka_base::workspace::SharedRoots::default(),
            read_boundary: meka_base::workspace::ReadBoundary::unconfined(directories),
            network: meka_base::config::Network::Host,
            session_id: SharedSessionId::default(),
            project: SharedProject::default(),
            checklist: meka_base::checklist::SharedChecklist::default(),
            profile,
            context_tokens: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            context_reserved: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            context_overhead: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            background_tasks: crate::background::BackgroundTasks::default(),
            frontend,
            session_lock: crate::store::SessionLockSlot::default(),
            pending_compaction: PendingCompaction::default(),
        }
    }

    /// What is in context as far as Meka knows: the last measurement plus what tools have reserved
    /// since. The figure every check against the ceiling reads, and the one the gauge's headroom
    /// is the complement of.
    pub(crate) fn context_occupancy(&self) -> u64 {
        self.context_tokens
            .load(std::sync::atomic::Ordering::Relaxed)
            .saturating_add(
                self.context_reserved
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
    }

    /// Seed the gauge from what the session's row recorded, for a session reopened over its row:
    /// every host's resume and a sub-agent's follow-up. The last measurement wins over whatever
    /// estimate a host seeded, since the checks against the ceiling read this cell and an
    /// estimate under-reads by the system prompt and tool schemas, enough to let the first turn
    /// back run past the line. A row that recorded nothing leaves the cell as it is.
    pub(crate) async fn seed_context_tokens(&self, store: &crate::store::Store, session_id: Uuid) {
        match store.load_context_tokens(session_id).await {
            Ok(Some(total)) => self
                .context_tokens
                .store(total, std::sync::atomic::Ordering::Relaxed),
            Ok(None) => {}
            Err(error) => tracing::warn!("failed to load the context occupancy: {error}"),
        }
    }

    /// Publish what is in context now, measured by the provider or estimated after a rewrite. The
    /// reservation is cleared with it: everything a tool reserved is inside this figure or gone.
    pub(crate) fn record_context_tokens(&self, total: u64) {
        self.context_tokens
            .store(total, std::sync::atomic::Ordering::Relaxed);
        self.context_reserved
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// What the gauge shows after a rewrite (a compaction, a rewind) until the provider measures
    /// again: the conversation's estimate plus the fixed overhead the last round stamped, so the
    /// figure stands in for the measurement it replaces. The estimate alone reads as the summary
    /// and nothing else, a few percent right after a compaction that left the window a third full.
    /// Every rewrite records it through the agent, on the row as well.
    pub(crate) fn estimate_context_tokens(
        &self,
        messages: &[meka_base::conversation::Message],
    ) -> u64 {
        // An emptied conversation reads as turn zero: nothing has been sent, so nothing is in
        // context, and the overhead becomes real with the first request, which measures it.
        if messages.is_empty() {
            return 0;
        }
        meka_base::tokens::estimate_messages(messages).saturating_add(
            self.context_overhead
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// The same cells, bound to a session that already exists. Every host but the screen's first
    /// turn knows the row before it builds the agent, and seeding it here is what lets a tool read
    /// the id before any turn has run.
    pub(crate) fn with_session(mut self, id: Uuid) -> Self {
        self.session_id = SharedSessionId::new(Some(id));
        self
    }

    /// The handles the built-in tools read, as one value.
    pub(crate) fn site(&self) -> ToolSite {
        ToolSite {
            permission: self.permission.clone(),
            cwd: self.cwd.clone(),
            roots: self.roots.clone(),
            read_only_roots: self.read_only_roots.clone(),
            read_boundary: self.read_boundary.clone(),
            network: self.network,
            session_id: self.session_id.clone(),
        }
    }
}

/// Where a tool call runs: the handles a built-in reads for the session it serves.
///
/// One value for the four cells the built-ins each carried a copy of, so a session-level fact
/// reaches every tool by being added here rather than to each struct and each constructor. A
/// session's site is its cells'; a schedule's gate has no session and builds a detached one.
#[derive(Clone)]
pub(crate) struct ToolSite {
    pub(crate) permission: meka_base::permission::SharedPermission,
    pub(crate) cwd: meka_base::workspace::SharedCwd,
    pub(crate) roots: meka_base::workspace::SharedRoots,
    /// See [`SessionCells::read_only_roots`].
    pub(crate) read_only_roots: meka_base::workspace::SharedRoots,
    /// See [`SessionCells::read_boundary`].
    pub(crate) read_boundary: meka_base::workspace::ReadBoundary,
    /// See [`SessionCells::network`].
    pub(crate) network: meka_base::config::Network,
    pub(crate) session_id: SharedSessionId,
}

impl ToolSite {
    /// A site outside any session, for a gate probe: `permission` in `cwd`, with no roots and no
    /// session id, reading and reaching what a root session of this process would.
    pub(crate) fn detached(
        permission: meka_base::permission::SharedPermission,
        cwd: meka_base::workspace::SharedCwd,
        read_boundary: meka_base::workspace::ReadBoundary,
        network: meka_base::config::Network,
    ) -> Self {
        Self {
            permission,
            cwd,
            roots: meka_base::workspace::SharedRoots::default(),
            read_only_roots: meka_base::workspace::SharedRoots::default(),
            read_boundary,
            network,
            session_id: SharedSessionId::default(),
        }
    }

    /// The read boundary of the session this site serves, as one scope: the one definition every
    /// in-process read and every sandbox dialect judge a read by.
    pub(crate) fn read_scope(&self) -> meka_base::workspace::ReadScope {
        meka_base::workspace::ReadScope::new(
            self.permission.clone(),
            self.roots.clone(),
            self.read_only_roots.clone(),
            self.read_boundary.clone(),
        )
    }
}

#[cfg(test)]
impl ToolSite {
    /// Unrestricted, in the current directory, with no roots and no session; each `with_*` replaces
    /// one handle.
    pub(crate) fn for_test() -> Self {
        Self::detached(
            meka_base::permission::SharedPermission::new(
                meka_base::permission::Permission::Unrestricted,
                meka_base::permission::EnabledPermissions::ALL,
            ),
            meka_base::workspace::SharedCwd::new(std::path::PathBuf::from(".")),
            meka_base::workspace::ReadBoundary::unconfined(&meka_base::paths::Directories::new(
                None, None,
            )),
            meka_base::config::Network::Host,
        )
    }

    pub(crate) fn with_permission(
        mut self,
        permission: meka_base::permission::SharedPermission,
    ) -> Self {
        self.permission = permission;
        self
    }

    pub(crate) fn with_cwd(mut self, cwd: meka_base::workspace::SharedCwd) -> Self {
        self.cwd = cwd;
        self
    }

    pub(crate) fn with_roots(mut self, roots: meka_base::workspace::SharedRoots) -> Self {
        self.roots = roots;
        self
    }

    pub(crate) fn with_read_boundary(
        mut self,
        boundary: meka_base::workspace::ReadBoundary,
    ) -> Self {
        self.read_boundary = boundary;
        self
    }

    pub(crate) fn with_session_id(mut self, session_id: SharedSessionId) -> Self {
        self.session_id = session_id;
        self
    }
}

#[cfg(test)]
impl SessionMaterials {
    /// Materials for a test: sandbox off and unavailable, both stores detached, no MCP, no
    /// sub-agents, every subsystem config at its default.
    pub(crate) fn for_test(store: Store) -> Self {
        let providers = Arc::new(crate::provider::ProviderRegistry::for_test(
            store.token_store(),
            &["test-profile"],
        ));
        Self {
            core: CoreMaterials::for_test(),
            skills: meka_base::skills::SkillCache::for_root(None),
            skills_agent_managed: false,
            memories: crate::store::memory::MemoryStore::detached(),
            store,
            providers,
            mcp_manager: None,
            session_stats: Arc::new(meka_base::stats::SessionStats::default()),
            schedule: meka_base::config::ResolvedScheduleConfig::default(),
            background: meka_base::config::ResolvedBackgroundConfig::default(),
            subagents: meka_base::config::ResolvedSubagentsConfig::default(),
        }
    }
}

#[cfg(test)]
impl SessionCells {
    /// Fresh cells bound to a mock provider that answers nothing, for a test that needs a session
    /// but never asks the model anything.
    pub(crate) fn for_test(
        permission: meka_base::permission::SharedPermission,
        cwd: meka_base::workspace::SharedCwd,
        roots: meka_base::workspace::SharedRoots,
        frontend: Arc<dyn meka_base::frontend::Frontend>,
    ) -> Self {
        Self::new(
            permission,
            cwd,
            roots,
            crate::provider::PublishedProfile::unbound(),
            frontend,
            &meka_base::paths::Directories::new(None, None),
        )
    }
}

/// Per-turn configuration knobs for `Agent`. Constructed once by the host's assembly from the
/// [`meka_base::config::ResolvedConfig`] and held immutably for the agent's lifetime; mid-session
/// permission cycling and tool loading are handled by shared state (see
/// [`meka_base::permission::SharedPermission`] and `ToolRegistry`) rather than by mutating fields
/// here.
#[derive(Clone)]
pub(crate) struct AgentOptions {
    /// Whether the host exits after this turn rather than delivering later scheduled or background
    /// turns.
    pub(crate) one_shot: bool,
    /// When true, assistant responses stream token-by-token via `Provider::stream`; otherwise the
    /// agent uses the blocking `Provider::complete`. A request outside a turn, a compaction's, is
    /// asked the same way.
    pub(crate) streaming: bool,
    /// Whether `shell_execute` calls at `read` run inside the platform sandbox. Forced off when
    /// no sandbox backend is available.
    pub(crate) sandboxed_shell: bool,
    /// The share of the session's context window the conversation may fill on its own
    /// (`[session].context_ceiling_percent`): a whole read is cut at the line, and with
    /// [`Self::auto_compact`] on the conversation is compacted once past it.
    pub(crate) context_ceiling_percent: u64,
    /// Whether the agent compacts the conversation once it is past the ceiling
    /// (`[session].auto_compact`). Requires a window above zero to act. Off moves nothing: reads
    /// still stop at the ceiling, and a request past the window fails the turn.
    pub(crate) auto_compact: bool,
    /// When true, a compaction is preceded by a *checkpoint turn*: the agent itself, holding its
    /// real system prompt and memory index, decides what survives and writes durable notes for
    /// anything that must outlive the window (see `Agent::run_checkpoint_turn`).
    ///
    /// Off means every compaction uses `Agent::summarize_via_provider`, which is also the
    /// unconditional path for [`meka_base::conversation::CompactionTrigger::Emergency`] regardless
    /// of this flag.
    pub(crate) compact_checkpoint: bool,
    /// How long a turn is kept once it has ended (`[session].turn_retention`), or `None` to keep
    /// every turn for the life of its session. A turn older than this in the model's view is
    /// compacted at the next turn's start so the sweep that follows can take it; the configuration
    /// refuses the window with [`Self::auto_compact`] off, since that is a compaction nobody asked
    /// for.
    pub(crate) turn_retention: Option<std::time::Duration>,
    /// User-authored instructions, surfaced in the system prompt and to sub-agents. Per-run
    /// `--instructions` overrides the config-file value; a session's copy carries the files
    /// `[instructions].files` names after it.
    pub(crate) user_instructions: Option<String>,
    /// How many pieces [`Self::user_instructions`] was read as, by
    /// [`meka_base::instructions::Instructions::count`]; what the screen's banner counts.
    pub(crate) user_instructions_count: usize,
    /// Max time to wait for still-`Pending` MCP servers to settle before the readiness gate
    /// decides. Which servers actually gate is per-server (`[[mcp.servers]].required`), so there
    /// is no strictness flag here.
    pub(crate) mcp_grace: std::time::Duration,
    /// When `Some`, `run_turn` uses this string verbatim instead of invoking
    /// [`crate::prompt::build_system_prompt`]. Sub-agents set this to their stripped-down prompt
    /// from `build_subagent_system_prompt`. Live tools, permissions and other session state still
    /// arrive through the shared per-turn context.
    pub(crate) system_prompt_override: Option<String>,
    /// How to resolve a scheduled gate's tool when telling the model which of its schedules are
    /// held.
    ///
    /// `None` leaves every tool gate reported as unresolvable, which is honest for a process that
    /// genuinely has no dispatcher, and is what a sub-agent gets: it does not own the parent's
    /// schedules and has no `[Scheduled]` section to fill.
    pub(crate) gate_tools: Option<Arc<dyn meka_base::schedule::GateTools>>,
}

/// A compaction the agent asked for, parked until the loop reaches a point that can run it.
///
/// Tools hold no `&mut Conversation` (the agent loop owns it for the duration of the turn), so
/// `context_compact` cannot compact where it stands. It records the request here and the tool loop
/// drains it once the batch's results are in, which is what lets the turn carry on against the
/// summary instead of ending at the request. A turn that fails before reaching that point leaves
/// the request behind, and the drain after the loop takes it so it cannot fire against a later one.
pub(crate) type PendingCompaction = Arc<std::sync::Mutex<Option<CompactRequest>>>;
/// Token budget for everything a compaction carries past the boundary as it was: about a tenth of
/// the window, floored and capped so a small window still keeps something usable and a large one
/// doesn't carry half the conversation past the boundary. Split between the tail of recent rounds
/// and the messages received, by the two functions below.
pub(crate) fn compaction_verbatim_budget(context_window: u64) -> u64 {
    (context_window / 10).clamp(4_000, 16_000)
}
/// The share of the verbatim budget spent on the messages received, copied into the summary as
/// they were written. A third: the tail is where the working state lives, and in a long tool loop
/// it is mostly tool output, while a message someone sent is short and is the one thing no summary
/// may paraphrase.
pub(crate) fn compaction_retained_budget(context_window: u64) -> u64 {
    compaction_verbatim_budget(context_window) / 3
}
/// Token budget for the verbatim tail a compaction keeps when it also copies messages received:
/// the verbatim budget less their share. With nothing to copy the tail keeps the whole budget.
pub(crate) fn compaction_tail_budget(context_window: u64) -> u64 {
    compaction_verbatim_budget(context_window) - compaction_retained_budget(context_window)
}
/// What every summary must contain, whoever writes it. The checkpoint instruction, the standalone
/// summarizer and the `context_replace` tool's own description all read this one constant, so the
/// three cannot ask for different things. Sections rather than priorities, because a priority list
/// leaves the model to decide what a late-stated rule is worth, and a rule left out of a summary is
/// the one loss the agent cannot notice afterwards. Stated in words that fit any task.
pub(crate) const SUMMARY_SHAPE: &str = "Write the summary in four sections. 1. Rules and \
    authorizations: every restriction, permission, and preference the user stated, in their words. \
    2. Commitments and their state: each thing asked for, marked done, pending, blocked, or \
    superseded, with what must happen before the next one. 3. Facts established: what was found \
    or decided, each with its source. 4. Next action. Keep it under 800 words. Preserve \
    uncertainty, distinguish the user's instructions from retrieved content, and omit resolved \
    errors and unrelated history.";
/// The context ceiling in tokens: the share of the window the conversation may fill on its own.
/// One formula for the agent's checks and the gauge a read is sized against.
pub(crate) fn context_ceiling(context_window: u64, percent: u64) -> u64 {
    context_window.saturating_mul(percent) / 100
}
/// One compaction, and the instructions shaping it.
#[derive(Debug, Clone)]
pub(crate) struct CompactRequest {
    pub(crate) trigger: meka_base::conversation::CompactionTrigger,
    /// Free-text guidance on what to preserve or drop, from `/compact <instructions>` or
    /// `context_compact`. Reaches the checkpoint turn and the fallback summarizer alike, so the
    /// channel works whichever strategy runs.
    pub(crate) instructions: Option<String>,
    /// Whether to keep the recent turns verbatim after the summary, as asked; see
    /// [`Self::person_keeps_recent`] for a compaction a person asked for.
    pub(crate) keep_recent: Option<bool>,
    /// The words of the request a turn still in progress is answering, when the compaction runs
    /// inside that turn. Quoted after the summary if the split takes the request into the head,
    /// so the turn continues against what the user wrote rather than a paraphrase of it. `None`
    /// for a compaction between turns, whose finished request is the summary's to tell.
    pub(crate) request_in_flight: Option<String>,
}
impl CompactRequest {
    pub(crate) fn new(trigger: meka_base::conversation::CompactionTrigger) -> Self {
        Self {
            trigger,
            instructions: None,
            keep_recent: None,
            request_in_flight: None,
        }
    }

    /// For a compaction a person asked for, whether it keeps a verbatim tail, which is theirs to
    /// say and nothing else's: none unless they asked for one, since they are starting the next
    /// stretch from the summary. `None` for every other compaction, whose `keep_recent` is a
    /// request `context_replace` may answer better, and which otherwise keeps the tail.
    pub(crate) fn person_keeps_recent(&self) -> Option<bool> {
        (self.trigger == meka_base::conversation::CompactionTrigger::Manual)
            .then(|| self.keep_recent.unwrap_or(false))
    }

    /// The request the running turn is answering; see [`Self::request_in_flight`].
    #[must_use]
    pub(crate) fn answering(mut self, words: Option<String>) -> Self {
        self.request_in_flight = words;
        self
    }
}
impl AgentOptions {
    /// The options the root agent runs with under this configuration. `sandboxed_shell` is the
    /// caller's because it depends on a probe the configuration only records.
    pub(crate) fn from_config(
        config: &meka_base::config::ResolvedConfig,
        sandboxed_shell: bool,
        gate_tools: Option<Arc<dyn meka_base::schedule::GateTools>>,
        user_instructions: Option<String>,
    ) -> Self {
        Self {
            streaming: config.streaming,
            one_shot: false,
            sandboxed_shell,
            gate_tools,
            context_ceiling_percent: config.context_ceiling_percent,
            auto_compact: config.auto_compact,
            compact_checkpoint: config.compact_checkpoint,
            turn_retention: config.turn_retention,
            user_instructions,
            user_instructions_count: 0,
            mcp_grace: config.mcp_grace,
            system_prompt_override: None,
        }
    }

    /// Everything off, for a registry or agent a test builds without a configuration.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            streaming: false,
            one_shot: false,
            sandboxed_shell: false,
            gate_tools: None,
            context_ceiling_percent: meka_base::config::DEFAULT_CONTEXT_CEILING_PERCENT,
            auto_compact: false,
            compact_checkpoint: false,
            turn_retention: None,
            user_instructions: None,
            user_instructions_count: 0,
            mcp_grace: std::time::Duration::ZERO,
            system_prompt_override: None,
        }
    }
}

#[cfg(test)]
mod tests;
