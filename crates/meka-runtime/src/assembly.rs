//! What every session the process builds is made of, and how one is built: the dependencies the
//! sessions share, a session's agent, retiring what the last holder of a session left, the
//! retention sweeps, the store's path and the facts its migration needs, and the MCP client.

use std::sync::Arc;

use meka_agent::Agent;
use meka_base::{
    config::ResolvedConfig,
    error::{MekaError, Result},
    permission::SharedPermission,
};
use meka_store::Store;
use meka_tools::{
    ToolRegistry,
    session::{AgentOptions, CoreMaterials, SessionCells, SessionMaterials},
};

/// What every session this process builds is made of: the dependencies the sessions share, built
/// once by [`Assembly::build`]. Cheap to clone, every field being an `Arc`, a small value or a
/// clonable handle.
#[derive(Clone)]
pub(crate) struct Assembly {
    pub(crate) config: Arc<ResolvedConfig>,
    pub(crate) store: Store,
    /// Providers by profile, built on demand.
    ///
    /// A registry rather than one `Arc<dyn Provider>` because a session records the profile it
    /// runs with, and one `meka serve` may host sessions naming different ones.
    pub(crate) providers: Arc<meka_provider::ProviderRegistry>,
    pub(crate) mcp_manager: Option<Arc<meka_mcp::McpClientManager>>,
    pub(crate) skills: Arc<meka_base::skills::SkillCache>,
    pub(crate) memories: Arc<meka_store::memory::MemoryStore>,
    pub(crate) builtin_filter: meka_base::config::BuiltinToolFilter,
    pub(crate) agent_options: AgentOptions,
    /// What the sandbox probe found at startup; every session's materials are built from it.
    pub(crate) sandbox: meka_base::sandbox::SandboxResolution,
    /// What `[permissions].confine_reads` and `[shell].additional_readable_directories` resolve
    /// to, once: every session this host builds reads within it.
    pub(crate) read_boundary: meka_base::workspace::ReadBoundary,
    /// The dispatcher a scheduled gate's tool probe resolves against.
    pub(crate) gate_tools: Option<Arc<dyn meka_base::schedule::GateTools>>,
    /// The standing instructions and where they came from, resolved at startup and again when
    /// `PUT /v1/instructions` writes them, so a session that opens after the write runs under
    /// it; the text alone, since a session appends the files `[instructions].files` names when
    /// it opens, through [`session_agent_options`]. A session already open keeps what it opened
    /// under, as it keeps its provider.
    pub(crate) instructions: Arc<std::sync::RwLock<Option<meka_base::instructions::Instructions>>>,
    /// Shared by every session this host builds, so two of them writing one file serialize.
    pub(crate) write_locks: meka_base::workspace::WriteLocks,
    /// Shared by every session this host builds, so the host can say which sub-agents are in a
    /// turn.
    pub(crate) running_subagents: meka_tools::session::RunningSubagents,
}

/// Warn once about `[tools]` and `[subagents]` entries that match nothing.
///
/// Called from [`Assembly::build`], which every process that runs sessions builds through, so
/// without a call there a typo in either block denies nothing, silently, at every verbosity.
pub(crate) fn warn_on_stale_tool_config(
    config: &ResolvedConfig,
    builtin_filter: &meka_base::config::BuiltinToolFilter,
) {
    meka_tools::warn_on_stale_builtin_tool_config(builtin_filter);
    meka_tools::warn_on_stale_subagent_config(
        &meka_tools::ToolScope::new(
            config.subagents.disabled_servers.clone(),
            config.subagents.disabled_tools.clone(),
        ),
        &config
            .mcp_servers
            .iter()
            .map(|server| server.name.clone())
            .collect::<Vec<_>>(),
    );
}
/// Refuse to build a plain agent for a session another one spawned.
///
/// A sub-agent's authority is not its host's. The `[subagents]` denials it was spawned under, its
/// memory and instruction grants, and the permission ceiling its spawn call set all live in
/// `sessions.subagent_spec_json`, and the builder below assembles from `config` alone. A sub-agent
/// built by it would run the conversation it was *given narrow tools for* with the full built-in
/// set at the host's level, which is the escalation `[subagents]` exists to prevent.
///
/// Called at the doors *and* kept in the builder. The doors are where a refusal has to land to
/// come before the side effects each one performs -- a lock taken, a `cwd` rewritten, background
/// work retired, a row repinned -- and the builder is the backstop that catches a door nobody
/// thought of. A rule placed only in the builder arrives too late to prevent a write; a rule
/// placed only at the doors is one the next door forgets, which is how this came to be enforced
/// for schedules alone.
///
/// Nothing about a previous release is encoded here: a sub-agent session must not be driven this
/// way on a store Meka created a minute ago, and the check reads the same column either way.
///
/// [`meka_tools::subagent`]'s `agent_followup` is unaffected. It goes through `build_worker`,
/// which reads the spec and clamps the level against the parent's live one, and is the only thing
/// that can reconstruct what the sub-agent was spawned with.
///
/// Reading the session is the whole check, so an id with no row is not this function's business:
/// `None` means there is nothing to refuse, and whatever follows answers for a session that is not
/// there.
pub(crate) async fn refuse_a_spawned_session(
    store: &Store,
    session_id: Option<uuid::Uuid>,
) -> Result<()> {
    let Some(session_id) = session_id else {
        return Ok(());
    };
    // Refused here rather than at the import, because import restoring a whole tree is a case it
    // has to keep: a child whose parent *is* in the archive keeps its link and is caught by the
    // parent check. What no legitimate door produces is spawn terms with no parent.
    let Some(terms) = store.spawn_terms(session_id).await? else {
        return Ok(());
    };
    Err(spawned_refusal(terms, session_id))
}

/// What a door that would drive session `session_id`, spawned on `terms`, is refused with.
pub fn spawned_refusal(
    terms: meka_store::SpawnTerms,
    session_id: uuid::Uuid,
) -> meka_base::error::MekaError {
    let remedy = match terms.parent {
        Some(_) => "; continue it with `agent_followup` there",
        // An imported sub-agent whose parent did not come with it. There is no session to point at,
        // so say what it is rather than naming a door that is not there.
        None => ", so it cannot be driven",
    };
    meka_base::error::MekaError::SessionNotDrivable(format!(
        "{}{remedy}",
        terms.describe(session_id)
    ))
}

/// Refuse `[web]` settings no client can be built from. Built here and dropped, because what it
/// produces is a refusal rather than a client: every registry builds its own from the same
/// settings, and the one thing no session can do is fail the *process* before it exists. Otherwise
/// a `ca_cert_file` that is not there or a proxy URL that is not one surfaces on the first turn,
/// per session, as whatever that host reports a registry failure as, which on `serve` hands the
/// operator's path to a remote caller. Asked at startup and of every file served.
pub(crate) fn refuse_an_unbuildable_web_client(
    config: &ResolvedConfig,
) -> meka_base::error::Result<()> {
    meka_tools::build_web_client(
        &config.web_client,
        meka_tools::web::web_fetch_refuses_own_addresses(config.network),
    )
    .map(|_| ())
}

impl Assembly {
    /// Build what every session of this process shares, from `config`, `store` and the MCP client
    /// when there is one: the provider catalog, the sandbox's probe, the skill and memory stores,
    /// the tool filter, the gate's dispatcher, the standing instructions and the agent options;
    /// and start the MCP client's connector. Answered with whether the preload of device ids
    /// wrote `config.toml`, which a host that serves the file counts as read.
    ///
    /// What the sandbox has to tell a person at startup is logged where it is found, as a host's
    /// startup says it, unless `told` takes it: a caller that tells it itself, and prints nothing.
    pub(crate) async fn build(
        config: Arc<ResolvedConfig>,
        store: Store,
        mcp_manager: Option<Arc<meka_mcp::McpClientManager>>,
        told: Option<&mut Vec<String>>,
    ) -> Result<(Self, bool)> {
        config.validate()?;

        // Nothing is built here. The registry resolves a profile and loads its credential when a
        // session first asks, because which profiles this process will need is a property of the
        // sessions it ends up serving rather than of its configuration.
        let providers = Arc::new(meka_provider::ProviderRegistry::new(
            &config,
            store.token_store(),
        ));
        // Once, off the worker threads: a first ask would otherwise resolve a subscription
        // profile's device id inline, writing `config.toml` under the config lock on whatever
        // thread asked.
        let wrote_device_ids = providers.preload_device_ids().await;
        // Test-only: hand the registry a scripted provider to return for every profile, whichever
        // host this process is. Installed rather than swapped into a rebuilt registry, so a harness
        // driving sessions on different profiles gets the script for all of them.
        #[cfg(any(debug_assertions, feature = "mock-provider"))]
        if let Some(request) = &config.mock_provider {
            let rounds = match &request.script {
                Some(path) => meka_provider::mock::load_script(path).map_err(|error| {
                    MekaError::Installation(format!(
                        "failed to load the mock provider script: {error}"
                    ))
                })?,
                None => Vec::new(),
            };
            tracing::info!("MEKA_MOCK_PROVIDER=1: using scripted mock provider");
            providers.install_scripted(Arc::new(meka_provider::mock::MockProvider::from_rounds(
                rounds,
            )));
        }

        refuse_an_unbuildable_web_client(&config)?;

        // Detection, not configuration: which backend this machine can run is probed once here, and
        // the startup warning about an unusable or improvable sandbox is given from the same
        // answer.
        let sandbox = meka_base::sandbox::resolve_backend(config.sandbox_backend, config.sandbox);
        let state = meka_base::sandbox::SandboxState::new(
            config.sandbox,
            config.confine_reads,
            config.network,
            &sandbox,
        );
        match told {
            Some(told) => told.extend(meka_base::sandbox::sandbox_warnings(
                &state,
                meka_base::sandbox::WarnContext::Startup,
            )),
            None => meka_base::sandbox::warn_if_sandbox_issues(
                &state,
                meka_base::sandbox::WarnContext::Startup,
            ),
        }
        let sandbox_capability = meka_base::sandbox::capability_from_probe(&sandbox.probe);
        // Resolved once: the base paths are canonicalized here, and an extra that does not resolve
        // is warned about once rather than per session.
        let read_boundary = meka_base::workspace::ReadBoundary::from_config(&config);
        let sandboxed_shell = config.sandbox
            && !matches!(
                sandbox_capability,
                meka_base::sandbox::SandboxCapability::Unavailable
            );

        // Both stores are instance-scoped, so one cache each serves every session this process
        // runs. `disabled()` is distinct from an empty store: it keeps the subsystem's tools out of
        // the registry entirely, which is the point of the config switch.
        let skills = if config.skills_enabled {
            meka_base::skills::SkillCache::discover(
                &config.directories,
                config.skills_additional_directories.clone(),
            )
        } else {
            meka_base::skills::SkillCache::disabled()
        };
        // Always connected, `enabled` carrying the config switch: it gates the agent's tools, not
        // the operator's access to a store that already exists.
        let memories = store.memory_store(config.memory_enabled, config.memory_inline_max_bytes);
        let builtin_filter = meka_base::config::BuiltinToolFilter::from_config(
            config.builtin_allowed_tools.clone(),
            config.builtin_disabled_tools.clone(),
            config.builtin_tool_permissions.clone(),
        );
        warn_on_stale_tool_config(&config, &builtin_filter);

        // One dispatcher for the whole process, for the same reason the MCP manager is
        // process-wide: a gate's tool probe is answered by the process that picks the schedule up,
        // not by the session that wrote it.
        let gate_tools: Option<Arc<dyn meka_base::schedule::GateTools>> =
            Some(Arc::new(meka_tools::GateToolset::new(
                mcp_manager.clone(),
                CoreMaterials::from_config(&config, builtin_filter.clone(), &sandbox),
                read_boundary.clone(),
                config.network,
            )));

        // Read here rather than during configuration: the tier is config's choice, the text is a
        // file's, and a run that cannot load the guidance the user named must not start.
        let instructions =
            meka_base::instructions::resolve(&config.standing_instructions, &config.directories)?;
        if let Some(found) = &instructions {
            tracing::info!("instructions loaded from {source}", source = found.source);
        }
        let user_instructions_count = instructions.as_ref().map_or(0, |found| found.count());
        let user_instructions = instructions.as_ref().map(|found| found.text.clone());

        let mut agent_options = AgentOptions::from_config(
            &config,
            sandboxed_shell,
            gate_tools.clone(),
            user_instructions,
        );
        agent_options.user_instructions_count = user_instructions_count;

        // Kick off the MCP background connector once for the whole process. The connector writes
        // tool discoveries through `update_server_tools`, which fans them out to every attached
        // registry, so per-session registries built later via `build_session_agent` see the
        // tools as servers come online. Idempotent on second call.
        if let Some(manager) = &mcp_manager {
            manager.start_connector(meka_mcp::McpRuntimeConfig::from_config(&config));
        }

        Ok((
            Self {
                config,
                sandbox,
                read_boundary,
                gate_tools,
                instructions: Arc::new(std::sync::RwLock::new(instructions)),
                store,
                providers,
                mcp_manager,
                skills,
                memories,
                builtin_filter,
                agent_options,
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: meka_tools::session::RunningSubagents::default(),
            },
            wrote_device_ids,
        ))
    }

    /// What a process that opens no session is made of, over `config` and `store`, which its
    /// caller opened: the provider catalog, the memory store, the tool filter and the agent
    /// options. Unlike [`Self::build`] it starts, probes, reads and writes nothing, and warns of
    /// nothing: `config` is not validated, no MCP client is built, no device id is resolved, the
    /// sandbox is not probed, the read boundary resolves no path, no skill root is walked and no
    /// standing instructions are read. The parts only a session reads stand empty or
    /// unconfined.
    pub(crate) fn for_commands(config: Arc<ResolvedConfig>, store: Store) -> Self {
        let providers = Arc::new(meka_provider::ProviderRegistry::new(
            &config,
            store.token_store(),
        ));
        let memories = store.memory_store(config.memory_enabled, config.memory_inline_max_bytes);
        let builtin_filter = meka_base::config::BuiltinToolFilter::from_config(
            config.builtin_allowed_tools.clone(),
            config.builtin_disabled_tools.clone(),
            config.builtin_tool_permissions.clone(),
        );
        let agent_options = AgentOptions::from_config(&config, false, None, None);
        Self {
            // With sandboxing off the backend is named and not probed.
            sandbox: meka_base::sandbox::resolve_backend(config.sandbox_backend, false),
            read_boundary: meka_base::workspace::ReadBoundary::unconfined(&config.directories),
            gate_tools: None,
            instructions: Arc::new(std::sync::RwLock::new(None)),
            // No cache of the sessions': the skills door builds its own at its first read.
            skills: meka_base::skills::SkillCache::disabled(),
            mcp_manager: None,
            write_locks: meka_base::workspace::WriteLocks::default(),
            running_subagents: meka_tools::session::RunningSubagents::default(),
            config,
            store,
            providers,
            memories,
            builtin_filter,
            agent_options,
        }
    }
}
/// Per-session agent assembly behind [`build_session_agent`]. Builds the tool registry (with the
/// session's cwd / permission baked into the builtins, and `agent_spawn` and the `context_*` tools
/// registered by the builder itself, its tools reaching what sits above them through `ports`), adds
/// the MCP resource meta-tools, attaches the registry to the MCP manager, and finally constructs
/// the `Agent` itself, on `agent_ports`.
///
/// The order this runs in relative to `start_connector` does not matter. [`Assembly::build`] runs
/// the connector once for the process, before any session exists, and every attached registry
/// converges on the same tool set either way, because
/// [`meka_mcp::McpClientManager::update_server_tools`] writes the snapshot before fanning out and
/// [`meka_mcp::McpClientManager::subscribe`] replays the whole of it. What a late attach
/// costs is latency, not state: a session created while a slow server is still connecting sees that
/// server's tools when it lands.
pub(crate) async fn assemble_agent_with(
    materials: SessionMaterials,
    cells: SessionCells,
    agent_options: AgentOptions,
    ports: meka_tools::Ports,
    agent_ports: meka_agent::AgentPorts,
) -> Result<Agent> {
    let tool_registry = ToolRegistry::build_default(&materials, &cells, &agent_options, ports)?;
    attached(materials, cells, agent_options, tool_registry, agent_ports).await
}

/// The agent over `tool_registry` and `agent_ports`, the registry attached to the MCP client first.
async fn attached(
    materials: SessionMaterials,
    cells: SessionCells,
    agent_options: AgentOptions,
    tool_registry: ToolRegistry,
    agent_ports: meka_agent::AgentPorts,
) -> Result<Agent> {
    // Attached so the MCP connector and tools/list_changed handler propagate updates into this
    // session's registry, and so it picks up whatever has already been discovered.
    let subscription = match materials
        .mcp_manager
        .as_ref()
        .and_then(std::sync::Weak::upgrade)
    {
        Some(manager) => Some(
            meka_tools::mcp_adapter::attach_session_registry(&manager, tool_registry.clone()).await,
        ),
        None => None,
    };
    let mut agent = Agent::new(
        &materials,
        cells,
        tool_registry,
        agent_options,
        meka_agent::AgentRole::Root,
        agent_ports,
    );
    if let Some(subscription) = subscription {
        agent.hold_mcp_subscription(subscription);
    }
    Ok(agent)
}
/// What one session is built around: its row, if it exists yet, and the handles the host holds
/// before the agent exists. The gauges are the host's because whatever a host draws a gauge with
/// before the agent exists (the screen prompt, ACP's `usage_update`) has to hold the cell the agent
/// publishes into rather than a copy something re-stores beside every provider switch; `serve`
/// keeps them so `GET /v1/sessions/{id}/context` never waits on a turn.
pub(crate) struct SessionSpec {
    /// Which session this agent serves, or `None` for one that does not exist yet.
    pub(crate) session_id: Option<uuid::Uuid>,
    pub(crate) permission: SharedPermission,
    pub(crate) events: Arc<dyn meka_base::ports::Events>,
    pub(crate) asks: Arc<dyn meka_base::ports::Asks>,
    pub(crate) files: Arc<dyn meka_base::ports::Files>,
    pub(crate) cwd: meka_base::workspace::SharedCwd,
    pub(crate) roots: meka_base::workspace::SharedRoots,
    /// What the session reads beyond its workspace: each `--additional-readable-directory` on a
    /// run, under the screen, a one-shot run or ACP; nothing for a served session.
    pub(crate) read_only_roots: meka_base::workspace::SharedRoots,
    pub(crate) context_tokens: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) context_overhead: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) context_window: Arc<std::sync::atomic::AtomicU64>,
    /// The project the session is on: what a session that does not exist yet opens on and records
    /// at creation. Beside a `session_id` the row is read instead, since the row is the carrier,
    /// so a value here is at most the row's own repeated.
    pub(crate) project: Option<String>,
    /// The profile the session runs on, resolved by the caller: the one the row names, or for a
    /// session with no row the default of the catalog the process serves now, which follows an
    /// edit of the installation where the configuration it started on does not.
    pub(crate) resolved: meka_provider::ResolvedProfile,
}
/// A session's lifetime counters, its turn position and the tools it called: the row's, when it
/// has one, so a resumed session continues them wherever it is resumed; fresh for a session with
/// no row yet. A row that cannot be read refuses the session, as the screen's `/resume` does:
/// starting fresh would save the fresh counters over the row at the turn's end.
pub(crate) async fn session_stats_for(
    store: &Store,
    session_id: Option<uuid::Uuid>,
) -> meka_base::error::Result<Arc<meka_base::stats::SessionStats>> {
    let Some(id) = session_id else {
        return Ok(Arc::new(meka_base::stats::SessionStats::default()));
    };
    let snapshot = store.load_session_stats(id).await?;
    Ok(Arc::new(meka_base::stats::SessionStats::from_snapshot(
        &snapshot,
    )))
}
/// Build one session's `Agent` from the already-prepared [`Assembly`], the one door every session a
/// host opens is created or reopened through (a sub-agent's is built by `build_worker`), its tools
/// reaching what sits above them through `ports`: the runtime's sessions run their workers as
/// sessions of their own, and stop their runs and cancel their schedules themselves. The agent
/// writes the session's rows, hears what arrives and hands over its detached calls through
/// `agent_ports`, the session's own. The registry it dispatches through and the cells it drives are
/// reachable from the agent; the registry is already attached to the MCP manager.
pub(crate) async fn build_session_agent(
    shared: &Assembly,
    ports: meka_tools::Ports,
    agent_ports: meka_agent::AgentPorts,
    spec: SessionSpec,
) -> Result<Agent> {
    let SessionSpec {
        session_id,
        permission: shared_permission,
        events,
        asks,
        files,
        cwd,
        roots,
        read_only_roots,
        context_tokens,
        context_overhead,
        context_window,
        project,
        resolved,
    } = spec;
    refuse_a_spawned_session(&shared.store, session_id).await?;
    // The row's project where there is a row, refused by name when the store no longer has it,
    // as the profile is: a session cannot be opened on a tier that does not exist.
    let project = match session_id {
        Some(id) => shared
            .store
            .recorded_project(id)
            .await?
            .filter(|project| !project.is_empty()),
        None => project,
    };
    if let Some(name) = &project {
        shared.store.require_project(name).await?;
    }
    let agent_options = session_agent_options(shared, &cwd.get(), &resolved);
    let mut cells = SessionCells::new(
        shared_permission,
        cwd,
        roots,
        // Published before the tools that read it are registered, and handed to the agent, which
        // is its only writer. This is what makes `/profile` and its two siblings reach
        // `agent_spawn` and the `context_*` gauge instead of moving the agent alone. The window
        // cell comes from the caller, so the host's own gauge *is* this one rather than a copy.
        meka_provider::PublishedProfile::new(&resolved, context_window),
        events,
        asks,
        files,
        &shared.config.directories,
    );
    cells.context_tokens = context_tokens;
    cells.context_overhead = context_overhead;
    cells.project = meka_tools::session::SharedProject::new(project);
    // The process's read boundary, before the tools that judge by it are registered.
    cells.read_boundary = shared.read_boundary.clone();
    cells.read_only_roots = read_only_roots;
    cells.network = shared.config.network;
    if let Some(id) = session_id {
        cells.seed_context_tokens(&shared.store, id).await;
    }
    let cells = match session_id {
        Some(id) => cells.with_session(id),
        None => cells,
    };
    let session_stats = session_stats_for(&shared.store, session_id).await?;
    let materials = shared.materials(session_stats);
    assemble_agent_with(materials, cells, agent_options, ports, agent_ports).await
}
/// This session's copy of the process-wide options: the standing text, with the files
/// `[instructions].files` names read against `directory` and appended, the whole of it measured
/// against the window of `profile`, which the session runs on.
///
/// Read here rather than beside the standing text at startup because a relative entry means the
/// session's directory, which `serve` and ACP take from the client per session and a resume from
/// the row, so the process has no one answer to give; and a set is large or not by the window it
/// rides in, which is the session's.
fn session_agent_options(
    shared: &Assembly,
    directory: &std::path::Path,
    profile: &meka_provider::ResolvedProfile,
) -> AgentOptions {
    let mut options = shared.agent_options.clone();
    // The standing text as it stands now, not as the process started: a `PUT /v1/instructions`
    // between the two is for the sessions that open after it.
    let standing = meka_base::sync::read(&shared.instructions).clone();
    let listed = if shared.config.instruction_files.is_empty() {
        None
    } else {
        meka_base::instructions::read_files(&shared.config.instruction_files, directory)
    };
    if let Some(found) = &listed {
        tracing::info!("instructions loaded from {source}", source = found.source);
    }
    meka_base::instructions::warn_if_large(
        &standing.iter().chain(listed.iter()).collect::<Vec<_>>(),
        &profile.profile,
        profile.context_window,
    );
    options.user_instructions_count = standing.as_ref().map_or(0, |found| found.count());
    options.user_instructions = standing.map(|found| found.text);
    options.user_instructions_count += listed.as_ref().map_or(0, |found| found.count());
    options.user_instructions =
        meka_base::instructions::join(options.user_instructions.take(), listed);
    options
}
/// The profile a live session is asked to move to, as configured: refused by name when the
/// configuration has no such profile, and resolved through the registry otherwise so a missing
/// credential is refused here rather than on the next turn. The three mid-session switches ask
/// this: `/profile`, a resident `PATCH /v1/sessions/{id}` and ACP's `session/set_config_option`.
/// `--profile` on a resume and a dormant `PATCH` repin the row before any agent exists, so they
/// ask [`meka_base::config::require_profile`] directly and resolve at build.
pub(crate) async fn resolve_profile_switch(
    shared: &Assembly,
    name: &str,
) -> Result<meka_provider::ResolvedProfile> {
    shared.providers.require_profile(name)?;
    meka_provider::resolved_profile(&shared.providers, name.to_string()).await
}
/// Close the MCP servers on the way out.
///
/// [`meka_mcp::McpClientManager::shutdown`] takes `&self`, so this runs regardless of how many
/// owners the `Arc` still has. A `try_unwrap` here fails while a session lives, since its registry
/// holds six tools that each hold the manager, so the graceful path would be unreachable and every
/// run would end by leaving its stdio children to rmcp's drop guard.
pub(crate) async fn shutdown_mcp_manager(manager: Arc<meka_mcp::McpClientManager>) {
    manager.shutdown_within(meka_mcp::SHUTDOWN_BUDGET).await;
}
/// The directory a run opens in: the one its session recorded, or where Meka was launched.
///
/// A session's directory is its own, so a resume reopens it rather than adopting whatever shell
/// started the process. At `workspace` that directory is also the writable boundary, and taking the
/// shell's instead would silently widen it: resume a project session from `$HOME` and the whole
/// home directory becomes writable, with a schedule able to fire before the user can react.
/// `meka serve` reads the column the same way (`crate::process`).
///
/// The launch directory is the fallback for two cases, both of which have to keep the run going:
/// a row that carries no directory (`meka session import` records none where the archive's is not
/// a directory here, and an archive may omit it) and one naming a directory that has since been
/// removed.
pub(crate) fn resume_working_directory(
    recorded: Option<std::path::PathBuf>,
    launch_cwd: &std::path::Path,
    session_id: Option<uuid::Uuid>,
) -> std::path::PathBuf {
    let Some(recorded) = recorded else {
        return launch_cwd.to_path_buf();
    };
    if recorded.is_dir() {
        return recorded;
    }
    // Warn rather than fail: the conversation is still worth resuming, and the alternative is
    // refusing to open a session because a directory moved. Matches how a scheduled gate reports
    // the same loss (`meka_base::schedule`'s `run_shell_probe`).
    let session = session_id.map_or_else(|| "?".to_string(), |id| id.to_string());
    let recorded = recorded.display();
    let launch = launch_cwd.display();
    tracing::warn!(
        "session {session} records working directory '{recorded}', which no longer exists; \
         opening in '{launch}' instead"
    );
    launch_cwd.to_path_buf()
}
impl Assembly {
    /// Read the standing instructions again from the tier this process resolves them from, after
    /// a write this process made to the conventional file, for the sessions that open after it.
    pub(crate) fn reload_instructions(&self) -> meka_base::error::Result<()> {
        let found = meka_base::instructions::resolve(
            &self.config.standing_instructions,
            &self.config.directories,
        )?;
        *meka_base::sync::write(&self.instructions) = found;
        Ok(())
    }
}
impl Assembly {
    /// What every session this host builds is made of, around the one session's own counters.
    pub(crate) fn materials(
        &self,
        session_stats: Arc<meka_base::stats::SessionStats>,
    ) -> SessionMaterials {
        SessionMaterials {
            core: CoreMaterials {
                write_locks: self.write_locks.clone(),
                running_subagents: self.running_subagents.clone(),
                ..CoreMaterials::from_config(
                    &self.config,
                    self.builtin_filter.clone(),
                    &self.sandbox,
                )
            },
            skills: self.skills.clone(),
            skills_agent_managed: self.config.skills_agent_managed,
            memories: self.memories.clone(),
            store: self.store.clone(),
            providers: Arc::clone(&self.providers),
            mcp_manager: self.mcp_manager.as_ref().map(Arc::downgrade),
            session_stats,
            schedule: self.config.schedule.clone(),
            background: self.config.background.clone(),
            subagents: self.config.subagents.clone(),
        }
    }
}
/// Retire whatever the previous owner left running, for a process that has just taken this session.
///
/// Every path that hydrates a conversation has to call this: the CLI resume, `meka serve`
/// reattaching an evicted session, and ACP's `session/load`, `session/resume` and `session/fork`
/// all take the same lease and inherit the same wreckage. Missing one does not merely skip a
/// report, it strands the row:
/// `list_undelivered_background_tasks` ignores `running`, so the outcome is never delivered, while
/// `list_running_background_tasks` keeps injecting the dead task into `[Background]` on every later
/// turn, telling the model not to restart work that died days ago.
///
/// Non-fatal: a session that cannot sweep must still open.
pub(crate) async fn claim_session(store: &Store, session_id: uuid::Uuid) {
    match store
        .background_store()
        .sweep_interrupted_background_tasks(session_id)
        .await
    {
        Ok(0) => {}
        Ok(swept) => tracing::info!(
            "{swept} background task(s) did not survive the last run; reporting them as interrupted"
        ),
        Err(error) => tracing::warn!("failed to retire interrupted background tasks: {error}"),
    }
}

/// Let go of the MCP resource subscriptions every session the store no longer has held, so a
/// server stops watching what only a deleted session asked for. Asked after each deletion this
/// process makes, whichever door it came through, and every [`EXPIRY_SWEEP_INTERVAL`] for the
/// deletions another process makes, which nothing tells this one of; asked of the store rather
/// than told the ids, since a sweep deletes sessions it does not name. A session let go for
/// idleness keeps its row, and with it its subscriptions, for its next opening.
pub(crate) async fn release_what_the_deleted_held(
    store: &Store,
    manager: Option<&meka_mcp::McpClientManager>,
) {
    let Some(manager) = manager else {
        return;
    };
    for session in manager.subscription_holders() {
        match store.session_exists(session).await {
            Ok(true) => {}
            Ok(false) => manager.release_subscriptions_of(session),
            Err(error) => tracing::warn!(
                "failed to read whether session {session} still exists; its MCP subscriptions \
                 stay: {error}"
            ),
        }
    }
}

/// Delete the sessions `[session].retention` has expired, sparing any another process holds.
///
/// Opt-in only, and never by size. Conversation history is not reproducible, and a byte budget is
/// unpredictable in a way a time window is not: which sessions it takes depends on the total
/// corpus, so one long conversation today can silently destroy an unrelated one from months ago.
/// `warn!` rather than `info!` because a deletion the user configured is still a deletion they
/// should see at the default log level.
///
/// A session is spared by its file lock and by nothing else, which is why a host that resumes a
/// named session sweeps only once it holds that session (`Runtime::sweep_expired`): run before, the
/// sweep would delete the very session `meka -r <id>` is about to open.
pub(crate) async fn sweep_expired_sessions(
    retention: Option<std::time::Duration>,
    store: &Store,
) -> Result<()> {
    let Some(retention) = retention else {
        return Ok(());
    };
    let sweep = store.delete_expired_sessions(retention).await?;
    if sweep.deleted > 0 {
        let line = sweep.describe(retention);
        tracing::warn!("{line}");
    }
    // Only turns bump `updated_at`, so a screen idle past the window looks expired while a human is
    // sitting in front of it. Saying nothing here would leave an operator wondering why their
    // retention setting never takes: the answer is that it did, and spared the one session that
    // was in use.
    if sweep.attached_elsewhere > 0 {
        let spared = sweep.attached_elsewhere;
        tracing::info!("spared {spared} session(s) another Meka process has open");
    }
    Ok(())
}

/// Delete, in every session, the turns `[session].turn_retention` has expired and a compaction
/// has summarized, answering the sessions whose history lost rows. No session is spared for being
/// open: the sweep takes nothing from the view a process works from. Reported at `warn` for the
/// reason the session sweep is.
async fn sweep_expired_turns(
    turn_retention: Option<std::time::Duration>,
    store: &Store,
) -> Result<std::collections::BTreeSet<uuid::Uuid>> {
    let Some(window) = turn_retention else {
        return Ok(std::collections::BTreeSet::new());
    };
    let cutoff = meka_base::text::horizon_before(store.clock().now(), window);
    let sweep = store.delete_expired_turns(cutoff, None).await?;
    if !sweep.is_empty() {
        let line = sweep.describe(window);
        tracing::warn!("{line}");
    }
    Ok(sweep.sessions().clone())
}

/// The two retention windows of `[session]`, read off the configuration once so the sweeps and
/// the task that repeats them take values rather than the configuration.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RetentionWindows {
    /// `[session].retention`: how long an untouched session is kept.
    pub(crate) sessions: Option<std::time::Duration>,
    /// `[session].turn_retention`: how long an ended turn is kept.
    pub(crate) turns: Option<std::time::Duration>,
}

impl RetentionWindows {
    pub(crate) fn from_config(config: &ResolvedConfig) -> Self {
        Self {
            sessions: config.retention,
            turns: config.turn_retention,
        }
    }

    fn is_unset(self) -> bool {
        self.sessions.is_none() && self.turns.is_none()
    }
}

/// What a crash left half copied, then both retention sweeps, in the order that leaves the second
/// the least to read: a session gone whole has no turns to date. What the sessions deleted held on
/// `manager`'s servers goes with them, whether or not the sweep finished, and `told` is handed the
/// sessions whose history the turn sweep took rows from as soon as it has, for the process to tell
/// the ones resident in it, whose observers hold that history.
pub(crate) async fn sweep_expired(
    windows: RetentionWindows,
    store: &Store,
    manager: Option<&meka_mcp::McpClientManager>,
    told: impl Fn(&std::collections::BTreeSet<uuid::Uuid>),
) -> Result<()> {
    sweep_unfinished_copies(store).await;
    let swept = sweep_expired_sessions(windows.sessions, store).await;
    release_what_the_deleted_held(store, manager).await;
    swept?;
    told(&sweep_expired_turns(windows.turns, store).await?);
    sweep_expired_recall(windows, store).await
}

/// Delete the sessions a fork or an import left half copied when its process died, sparing any
/// another process is still writing. Reported at `warn`, as a retention deletion is: the copy
/// someone asked for is gone, and asking again is the remedy. Housekeeping a busy store keeps
/// from running is said and left for the next start, rather than refusing this one.
async fn sweep_unfinished_copies(store: &Store) {
    match store.delete_unfinished_copies().await {
        Ok(sweep) if sweep.deleted > 0 => tracing::warn!(
            "deleted {copies} a fork or an import left unfinished",
            copies = meka_base::text::counted(sweep.deleted, "session copy", "session copies")
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!("failed to remove unfinished session copies: {error}"),
    }
}

/// Delete the screen's recall entries older than the shorter of the two windows: what a person
/// typed is in a turn and a session, and must not outlive either where the store keeps it apart.
async fn sweep_expired_recall(windows: RetentionWindows, store: &Store) -> Result<()> {
    let Some(window) = [windows.sessions, windows.turns]
        .into_iter()
        .flatten()
        .min()
    else {
        return Ok(());
    };
    let cutoff = meka_base::text::horizon_before(store.clock().now(), window);
    let deleted = store.delete_recall_entries_before(cutoff).await?;
    if deleted > 0 {
        tracing::info!(
            "deleted {entries} older than the retention window",
            entries = meka_base::text::counted(deleted as u64, "recall entry", "recall entries")
        );
    }
    Ok(())
}

/// How often a host that stays up re-runs the retention sweeps. A window is written in days or
/// hours, so an hour bounds how long anything outlives it while a process runs.
pub(crate) const EXPIRY_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

/// Re-run [`sweep_expired`] every [`EXPIRY_SWEEP_INTERVAL`] for as long as the task lives, which
/// is the caller's to end. A host that stays up for months would otherwise apply a retention
/// window once, at startup, and never again. With neither window set, each round lets go of what
/// the sessions the store no longer has held on `manager`'s servers and nothing else: a session
/// another process deletes is told to nobody here. Finished at once with neither a window nor a
/// manager. `told` is [`sweep_expired`]'s, at every round.
pub(crate) fn spawn_expiry_sweeper(
    windows: RetentionWindows,
    store: Store,
    manager: Option<std::sync::Weak<meka_mcp::McpClientManager>>,
    told: impl Fn(&std::collections::BTreeSet<uuid::Uuid>) + Send + Sync + 'static,
) -> tokio::task::JoinHandle<()> {
    if windows.is_unset() && manager.is_none() {
        return tokio::spawn(async {});
    }
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(EXPIRY_SWEEP_INTERVAL);
        // A machine back from sleep owes one sweep, not one per hour missed.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick fires immediately, and the sweep at startup is the host's to ask for
        // ([`Runtime::sweep_expired`]): one that names a session sweeps only once it holds it.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            // Unguarded, one panicking sweep ends retention for the life of the process, silently.
            let manager = manager.as_ref().and_then(std::sync::Weak::upgrade);
            let sweep = std::panic::AssertUnwindSafe(async {
                if windows.is_unset() {
                    release_what_the_deleted_held(&store, manager.as_deref()).await;
                    return Ok(());
                }
                sweep_expired(windows, &store, manager.as_deref(), &told).await
            });
            match futures::FutureExt::catch_unwind(sweep).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!("retention sweep failed: {error}"),
                Err(panic) => {
                    let panic = meka_base::error::panic_message(&*panic);
                    tracing::warn!("retention sweep panicked ({panic}); continuing");
                }
            }
        }
    })
}

/// Where the store lives: `meka.db` in the installation's data directory, or the refusal when the
/// platform names none and `MEKA_DATA_DIR` is unset. Beside the two opens that use it rather than
/// on [`meka_base::paths::Directories`], because the refusal is a
/// [`meka_base::error::MekaError::Config`], which the leaf `paths` cannot name.
pub fn store_path(
    directories: &meka_base::paths::Directories,
) -> meka_base::error::Result<std::path::PathBuf> {
    // Joined from the same directories the sandbox masks are computed from: two answers to "where
    // is the store" would leave one of them unmasked.
    let directory = directories.data_dir().ok_or_else(|| {
        meka_base::error::MekaError::Config(
            "failed to determine a data directory for the store; set `MEKA_DATA_DIR` to an \
             absolute path"
                .into(),
        )
    })?;
    Ok(directory.join("meka.db"))
}

/// The process's MCP client over the servers `config` names, with its credentials in
/// `token_store`: prepared, and set as the client its own context reaches it through.
pub(crate) async fn prepare_mcp_client(
    config: &ResolvedConfig,
    token_store: meka_store::TokenStore,
) -> Result<Arc<meka_mcp::McpClientManager>> {
    let mcp_context = meka_mcp::McpClientContext::new();
    let manager = meka_mcp::McpClientManager::prepare_with_overlay(
        &config.mcp_servers,
        config.mcp_overlay.clone(),
        config.mcp_default_permission,
        Some(token_store),
        Arc::clone(&mcp_context),
        config.mcp_tool_timeout,
        &config.directories,
    )
    .await?;
    mcp_context.set_manager(Arc::downgrade(&manager));
    Ok(manager)
}

/// Why the facts a migration needs could not be gathered from `config.toml`, by which of the two
/// ways: what a caller does then is its own.
#[derive(Debug)]
pub enum FactsUnread {
    /// The file cannot be read, or does not parse.
    File(MekaError),
    /// `[permissions]` names no level a session can start at.
    StartLevel(MekaError),
}

impl From<FactsUnread> for MekaError {
    fn from(unread: FactsUnread) -> Self {
        match unread {
            FactsUnread::File(error) | FactsUnread::StartLevel(error) => error,
        }
    }
}

/// What a migration of the store needs from the installation, from `config.toml` and never from a
/// flag or an operational variable such as `MEKA_PERMISSION`, since what it stamps into rows is
/// read by every later process: the profile the file's `default_profile` picks, the level
/// `[permissions]` starts a session at, the endpoint each MCP server's credentials are bound to
/// (its `url`, with each `${VAR}` it names expanded from the environment as a connect expands it),
/// and which profiles seal ChatGPT's reasoning.
pub fn migration_context(
    directories: &meka_base::paths::Directories,
) -> std::result::Result<meka_store::migrations::Context, FactsUnread> {
    let adopted =
        meka_base::config::default_profile_on_disk(directories, None).map_err(FactsUnread::File)?;
    // The file is read again for its profile table and its servers, which the default reader does
    // not hand back.
    let file =
        meka_base::config::load_config_file_or_err(directories).map_err(FactsUnread::File)?;
    let permission = meka_base::config::default_permission_on_disk(directories)
        .map_err(FactsUnread::StartLevel)?;
    Ok(
        meka_store::migrations::Context::adopting(adopted.as_deref())
            .starting_at(&permission.to_string())
            .binding_mcp_credentials_to(meka_mcp::auth::endpoints_of(&file.mcp_servers()))
            .sealing_chatgpt_reasoning_at(meka_provider::chatgpt_reasoning_origins(
                &file.accounts,
                &file.profiles,
            )),
    )
}

/// The [`Assembly`] together with the serving of the installation, made once as the runtime opens
/// ([`Self::over`]). Cheap to clone (every field is either an `Arc`, an owned-but-small value, or a
/// clonable handle).
#[derive(Clone)]
pub(crate) struct SharedDeps {
    /// What every session this host builds is made of, which the host reads through this value.
    assembly: Assembly,
    /// Holds each write of the installation together with the read that serves the file after
    /// it: the file's own lock is released between an edit and its serving, and two writes
    /// interleaved across it would leave the manager running an entry the file no longer states,
    /// or the catalog a staler parse. Taken by [`Self::write_installation`] alone.
    installation_doors: Arc<tokio::sync::Mutex<()>>,
    /// The last whole read of `config.toml`: the one the process started on, and each serving of
    /// the file since.
    whole_read: Arc<std::sync::Mutex<WholeRead>>,
    /// What a host serves of `config.toml` beyond what every host serves, asked of each file
    /// [`Self::servable`] holds to startup and applied to each file [`Self::serve_installation`]
    /// serves, under the same doors: `meka serve`'s `[serve]` section and its tokens.
    serve_also: Arc<std::sync::OnceLock<ServeHook>>,
}

impl std::ops::Deref for SharedDeps {
    type Target = Assembly;

    fn deref(&self) -> &Assembly {
        &self.assembly
    }
}

impl std::ops::DerefMut for SharedDeps {
    fn deref_mut(&mut self) -> &mut Assembly {
        &mut self.assembly
    }
}

/// A host's part of serving `config.toml`; see [`SharedDeps::over`].
type ServeHook = Box<dyn HostServing>;

/// One whole read of `config.toml`: when it was made, and the file's modification time as it was
/// then, which a host compares with the file's now to say whether an edit is unread.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WholeRead {
    pub(crate) at: chrono::DateTime<chrono::Utc>,
    pub(crate) modified: Option<std::time::SystemTime>,
}

/// The modification time to record a whole read of `config.toml` with once the preload of device
/// ids has written the file: the file's own now when it states what the read did, `read`, and the
/// ids written into the `claude-subscription` accounts that stated none, since that write is
/// Meka's own; the read's own, `modified`, otherwise. The write rewrites the file as it finds it,
/// so an edit from outside that landed after the read is in the file the write leaves, and taking
/// that file's time would record the edit as read where nothing served it.
fn modified_through_device_ids(
    read: &toml::Table,
    modified: Option<std::time::SystemTime>,
    directories: &meka_base::paths::Directories,
) -> Option<std::time::SystemTime> {
    let now = meka_base::config::ConfigRead::now(directories);
    let Some(written) = now.sections() else {
        return modified;
    };
    let unstated: Vec<String> = read
        .get("accounts")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .filter(|(_, account)| {
            account.get("backend").and_then(toml::Value::as_str)
                == Some(meka_base::config::Backend::ClaudeSubscription.name())
                && account
                    .get("device_id")
                    .and_then(toml::Value::as_str)
                    .is_none_or(str::is_empty)
        })
        .map(|(name, _)| name.clone())
        .collect();
    let without_them = |table: &toml::Table| {
        let mut table = table.clone();
        if let Some(accounts) = table
            .get_mut("accounts")
            .and_then(toml::Value::as_table_mut)
        {
            for name in &unstated {
                if let Some(account) = accounts.get_mut(name).and_then(toml::Value::as_table_mut) {
                    account.remove("device_id");
                }
            }
        }
        table
    };
    if without_them(&written) == without_them(read) {
        now.modified
    } else {
        modified
    }
}

/// Why `config.toml` cannot be served as it stands: it fails to parse, holds an MCP server entry
/// the manager would refuse, or holds anything else startup would refuse. A write is refused for
/// it before anything is written.
#[derive(Debug)]
pub enum Unservable {
    /// Where the file fails to parse, and why, without quoting it.
    Parse(String),
    /// What the entry is refused for, naming it.
    Entry(String),
    /// What startup refuses the file for, typed, so a surface words a refusal whose remedy is a
    /// command with its own.
    Startup(meka_base::error::MekaError),
}

impl std::fmt::Display for Unservable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.worded(meka_base::error::MekaError::sentence))
    }
}

impl std::error::Error for Unservable {}

impl Unservable {
    /// Why the file cannot be served, a startup refusal in `word`'s terms: the shell's sentence
    /// by [`Display`](std::fmt::Display), a surface's own by its wording.
    pub(crate) fn worded(&self, word: impl Fn(&meka_base::error::MekaError) -> String) -> String {
        match self {
            Self::Parse(sentence) => {
                format!("config.toml fails to parse; repair it first: {sentence}")
            }
            Self::Entry(message) => format!(
                "config.toml holds an MCP server entry Meka refuses; repair it first: {message}"
            ),
            Self::Startup(error) => format!(
                "config.toml holds a setting Meka refuses at startup; repair it first: {}",
                word(error)
            ),
        }
    }

    /// The sentence for a file found unservable after a write landed in it, in `word`'s terms:
    /// an edit from outside broke it in between, so the write is in the file and not served.
    pub(crate) fn after_the_write(
        &self,
        word: impl Fn(&meka_base::error::MekaError) -> String,
    ) -> String {
        let (what, sentence) = match self {
            Self::Parse(sentence) => ("fails to parse", sentence.clone()),
            Self::Entry(message) => ("holds an MCP server entry Meka refuses", message.clone()),
            Self::Startup(error) => ("holds a setting Meka refuses at startup", word(error)),
        };
        format!(
            "the change is written, but config.toml as it now stands {what}, so it is not served; \
             repair it: {sentence}"
        )
    }
}

/// What serving the file brought the running manager to, by server name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServedServers {
    /// Servers the file names that were not running, started.
    pub added: Vec<String>,
    /// Servers whose connection or credential changed, restarted on the file's entry.
    pub restarted: Vec<String>,
    /// Servers whose tool policy alone changed, given it on the connection they hold.
    pub reconfigured: Vec<String>,
    /// Servers the file no longer names, taken out.
    pub removed: Vec<String>,
}

/// Why a write of the installation did not end with the file served.
#[derive(Debug)]
pub(crate) enum InstallationFailure<E> {
    /// The file as it stood could not be served, so nothing was written.
    Unservable(Unservable),
    /// The edit refused or failed, in its own terms.
    Edit(E),
    /// The edit landed and the file could not be served after it.
    Unserved(ServeFailure),
}

/// Why the file could not be served after a write landed in it.
#[derive(Debug)]
pub(crate) enum ServeFailure {
    /// An edit from outside, landing between the write and its serving, left the file as it now
    /// stands unservable.
    Unservable(Unservable),
    /// The store or the manager failed the serving.
    Fault(meka_base::error::MekaError),
}

impl std::fmt::Display for ServeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unservable(unservable) => {
                f.write_str(&unservable.after_the_write(meka_base::error::MekaError::sentence))
            }
            Self::Fault(error) => error.fmt(f),
        }
    }
}

/// Why a write of the standing instructions did not end with them read again.
#[derive(Debug)]
pub(crate) enum InstructionsFailure<E> {
    /// The write failed, in its own terms.
    Write(E),
    /// The write landed and the instructions could not be read again.
    Reload(meka_base::error::MekaError),
}

impl InstallationFailure<meka_base::error::MekaError> {
    /// A write of the installation whose edit speaks in [`meka_base::error::MekaError`], as one:
    /// the file's own defect as the refusal it is, a startup refusal inside it in `word`'s terms,
    /// the edit's and the serving's as they are.
    pub(crate) fn worded(
        self,
        word: impl Fn(&meka_base::error::MekaError) -> String,
    ) -> meka_base::error::MekaError {
        match self {
            Self::Unservable(unservable) => crate::installation::refusal(unservable.worded(word)),
            Self::Unserved(ServeFailure::Unservable(unservable)) => {
                crate::installation::refusal(unservable.after_the_write(word))
            }
            Self::Edit(error) | Self::Unserved(ServeFailure::Fault(error)) => error,
        }
    }
}

impl From<InstallationFailure<meka_base::error::MekaError>> for meka_base::error::MekaError {
    /// [`InstallationFailure::worded`] in the shell's words: what a surface that states an error by
    /// its own sentence answers.
    fn from(failure: InstallationFailure<meka_base::error::MekaError>) -> Self {
        failure.worded(meka_base::error::MekaError::sentence)
    }
}

impl SharedDeps {
    /// The last whole read of `config.toml`.
    pub(crate) fn whole_read(&self) -> WholeRead {
        *meka_base::sync::lock(&self.whole_read)
    }

    /// The sections of `config.toml` that state something else than the file this process
    /// started on and are read at startup alone, so only a restart applies them.
    /// None while the file fails to parse: what it would change cannot be told, and the parse error
    /// is what a write or a reload answers.
    pub(crate) fn sections_awaiting_restart(&self) -> Vec<&'static str> {
        match meka_base::config::ConfigRead::now(&self.config.directories).sections() {
            Some(now) => {
                meka_base::config::sections_awaiting_restart(&self.config.started_on, &now)
            }
            None => Vec::new(),
        }
    }

    /// Write the installation: the one sequence every edit of `config.toml`'s accounts, profiles
    /// and MCP servers, and of the credentials stored for them, runs through on a host that
    /// serves the file. Under [`Self::installation_doors`], the file is read once, held to
    /// everything startup holds it to and refused as [`Unservable`] when it could not be served;
    /// `edit` is handed that parse to decide on, the existence of what it names included, and runs
    /// its door; the file is then read whole, held to everything again, and served
    /// ([`Self::serve_installation`]). An `edit` that changes nothing serves the file as it
    /// stands, which is a reload. The parse is [`Self::servable`]'s.
    ///
    /// An `edit` that fails undoes what it wrote, and the file is served all the same when it has
    /// moved since the read, so the host never runs something other than what the file states.
    pub(crate) async fn write_installation<T, E>(
        &self,
        edit: impl AsyncFnOnce(&meka_base::config::ConfigFile) -> std::result::Result<T, E>,
    ) -> std::result::Result<(T, ServedServers), InstallationFailure<E>> {
        let _doors = self.installation_doors.lock().await;
        let read = meka_base::config::ConfigRead::now(&self.config.directories);
        let config_file = self
            .servable(&read)
            .map_err(InstallationFailure::Unservable)?;
        let value = match edit(&config_file).await {
            Ok(value) => value,
            Err(error) => {
                if meka_base::config::config_file_modified(&self.config.directories)
                    != read.modified
                    && let Err(failure) = self.serve_installation().await
                {
                    tracing::warn!(
                        "failed to serve config.toml after a write that failed: {failure}"
                    );
                }
                return Err(InstallationFailure::Edit(error));
            }
        };
        let served = self
            .serve_installation()
            .await
            .map_err(InstallationFailure::Unserved)?;
        Ok((value, served))
    }

    /// Write the standing instructions with `write` and read them again for the sessions that
    /// open after it, under [`Self::installation_doors`]: serving the installation reads the same
    /// file, and a read it made before this write must not land after this one's.
    pub(crate) async fn write_instructions<E>(
        &self,
        write: impl FnOnce() -> std::result::Result<(), E>,
    ) -> std::result::Result<(), InstructionsFailure<E>> {
        let _doors = self.installation_doors.lock().await;
        write().map_err(InstructionsFailure::Write)?;
        self.reload_instructions()
            .map_err(InstructionsFailure::Reload)
    }

    /// The file as parsed, or why it could not be served, which a write is refused for and a door
    /// that begins what it later commits asks first: [`Self::servable`] of the file as it stands.
    pub(crate) fn installation_as_written(
        &self,
    ) -> std::result::Result<meka_base::config::ConfigFile, Unservable> {
        self.servable(&meka_base::config::ConfigRead::now(
            &self.config.directories,
        ))
    }

    /// `read` as parsed, or why it could not be served: a parse error, an MCP server entry the
    /// manager would refuse, and whatever else startup refuses, asked of the file resolved under
    /// the command line this process started with. Asked in full of every read, changed since the
    /// last whole read or not: what startup refuses also turns on files `config.toml` only names
    /// (a `[[serve.tokens]]` `token_file`, a webhook's `secret_file`, `[web].ca_cert_file`),
    /// which can go without the file's modification time moving.
    fn servable(
        &self,
        read: &meka_base::config::ConfigRead,
    ) -> std::result::Result<meka_base::config::ConfigFile, Unservable> {
        if let Some(refusal) = read.parse_refusal() {
            return Err(Unservable::Parse(refusal));
        }
        let config_file = read
            .parse_or_err()
            .map_err(|error| Unservable::Parse(error.sentence()))?;
        meka_mcp::sanitize::validate_server_entries(&config_file.mcp_servers())
            .map_err(Unservable::Entry)?;
        let resolved = meka_base::config::ResolvedConfig::resolve_from(
            self.config.overrides.clone(),
            &self.config.environment,
            &self.config.directories,
            read,
        );
        resolved.validate().map_err(Unservable::Startup)?;
        // Each reason names an operator's path or an expanded URL, a webhook's carrying its
        // secret, so it goes to the log and the refusal names the section.
        refuse_an_unbuildable_web_client(&resolved).map_err(|error| {
            tracing::warn!("config.toml's `[web]` cannot be started on: {error}");
            Unservable::Startup(meka_base::error::MekaError::Config(
                "the `[web]` settings build no client; the server log says why".to_string(),
            ))
        })?;
        if let Some(hook) = self.serve_also.get() {
            hook.check(&resolved)?;
        }
        Ok(config_file)
    }

    /// Read `config.toml` whole and serve what it holds: the read is held to everything startup
    /// holds a file to, the accounts and profiles replace the catalog, an account stating no
    /// device id is given one, the MCP servers are brought to the file's entries, the standing
    /// instructions are read again, and the read is recorded. Asked under
    /// [`Self::installation_doors`] by [`Self::write_installation`] alone.
    async fn serve_installation(&self) -> std::result::Result<ServedServers, ServeFailure> {
        let read = meka_base::config::ConfigRead::now(&self.config.directories);
        // Held again: an edit from outside landing between the read a door decided on and this
        // one is in the file served.
        let config_file = self.servable(&read).map_err(ServeFailure::Unservable)?;
        let wanted = config_file.mcp_servers();
        self.providers.replace_catalog(&config_file);
        if let Some(hook) = self.serve_also.get() {
            hook.serve(&config_file);
        }
        // As at startup, so a session's first use of an account writes nothing into the file this
        // read did not see; the write is Meka's own and counts as read.
        let modified = if self.providers.preload_device_ids().await {
            read.sections().map_or(read.modified, |table| {
                modified_through_device_ids(&table, read.modified, &self.config.directories)
            })
        } else {
            read.modified
        };
        let served = self
            .reconcile_servers(&wanted)
            .await
            .map_err(ServeFailure::Fault)?;
        *meka_base::sync::lock(&self.whole_read) = WholeRead {
            at: read.at,
            modified,
        };
        // The file is read and served; the standing instructions are another source's, read next.
        // One that cannot be read keeps the last text in force and is the log's to say: the write
        // this serves has landed, and answering it as a fault would invite a retry of a done write.
        if let Err(error) = self.reload_instructions() {
            tracing::warn!(
                "failed to read the standing instructions again; sessions keep the last text: \
                 {error}"
            );
        }
        tracing::debug!(
            "served config.toml: {added} MCP server(s) added, {restarted} restarted, \
             {reconfigured} reconfigured, {removed} removed",
            added = served.added.len(),
            restarted = served.restarted.len(),
            reconfigured = served.reconfigured.len(),
            removed = served.removed.len()
        );
        Ok(served)
    }

    /// The profile `--profile` named when this host started, which the catalog selects as the
    /// default for as long as it runs.
    pub(crate) fn requested_profile(&self) -> Option<&str> {
        self.config.request.requested_profile.as_deref()
    }

    /// Bring the running manager to `wanted`, the file's entries: a server the file names and the
    /// manager does not run is started; one whose credentials have been written since its entry
    /// was built, or whose connection differs as the file would be written from each, is
    /// restarted on the file's entry; one whose tool policy alone differs takes it in place; one
    /// the file no longer names is taken out. Any other server is left as it is, connected or not,
    /// so serving the file is not a reconnect. A host without a manager (MCP disabled at startup)
    /// has nothing to bring anywhere.
    async fn reconcile_servers(
        &self,
        wanted: &[meka_base::config::McpServerConfig],
    ) -> meka_base::error::Result<ServedServers> {
        let Some(manager) = self.mcp_manager.as_ref() else {
            return Ok(ServedServers::default());
        };
        let generations = self
            .store
            .token_store()
            .mcp_credential_generations()
            .await?;
        let generation = |name: &str| generations.get(name).copied().unwrap_or(0);
        let running: std::collections::BTreeMap<String, Arc<meka_mcp::ServerEntry>> = manager
            .server_names()
            .into_iter()
            .filter_map(|name| manager.server_entry(&name).map(|entry| (name, entry)))
            .collect();
        let mut served = ServedServers::default();
        for config in wanted {
            let Some(entry) = running.get(&config.name) else {
                manager.add_server(config, generation(&config.name))?;
                served.added.push(config.name.clone());
                continue;
            };
            let running_entry = entry.configured();
            let restart = entry.credential_generation != generation(&config.name)
                || !crate::installation::mcp::same_connection(&running_entry, config);
            if restart {
                manager
                    .replace_server(config, generation(&config.name))
                    .await?;
                served.restarted.push(config.name.clone());
            } else if !crate::installation::mcp::same_entry(&running_entry, config) {
                // A listing the new policy cannot be had under restarts the server instead.
                if manager.reconfigure_server(config).await? {
                    served.reconfigured.push(config.name.clone());
                } else {
                    served.restarted.push(config.name.clone());
                }
            }
        }
        for name in running.keys() {
            if wanted.iter().any(|config| &config.name == name) {
                continue;
            }
            manager.remove_server(name).await?;
            served.removed.push(name.clone());
        }
        Ok(served)
    }
}

impl SharedDeps {
    /// The serving of the installation over `assembly`, just built, whose preload wrote device ids
    /// into the file when `wrote_device_ids`, with `serving`, a host's own part of it, when one
    /// is handed in at once.
    pub(crate) fn over(
        assembly: Assembly,
        wrote_device_ids: bool,
        serving: Option<Box<dyn HostServing>>,
    ) -> Self {
        let config = &assembly.config;
        // A device id the preload wrote is Meka's own write, so the read takes the file's time
        // after it, unless the file then states more than the read and the ids.
        let whole_read = Arc::new(std::sync::Mutex::new(WholeRead {
            at: config.read_at,
            modified: if wrote_device_ids {
                modified_through_device_ids(
                    &config.started_on,
                    config.file_modified,
                    &config.directories,
                )
            } else {
                config.file_modified
            },
        }));
        Self {
            assembly,
            installation_doors: Arc::new(tokio::sync::Mutex::new(())),
            whole_read,
            serve_also: Arc::new(
                serving.map_or_else(std::sync::OnceLock::new, std::sync::OnceLock::from),
            ),
        }
    }
}

/// What one host serves of `config.toml` beyond what every host serves, under the installation's
/// doors: `meka serve` holds its `[serve]` section to what its startup holds it to, and takes its
/// tokens from the file. Handed in once, to [`SharedDeps::over`].
pub trait HostServing: Send + Sync {
    /// Refuse `resolved`, the file resolved under the command line this process started with, for
    /// what this host's startup alone refuses: asked wherever the file is held to everything
    /// startup holds it to, ahead of any write it would refuse.
    fn check(&self, resolved: &ResolvedConfig) -> std::result::Result<(), Unservable>;

    /// Serve this host's part of `file`, once the catalog serves its accounts and profiles.
    fn serve(&self, file: &meka_base::config::ConfigFile);
}

#[cfg(test)]
mod tests;
