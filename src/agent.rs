//! Per-turn agent loop: streams provider output, dispatches tool calls, and persists the resulting
//! messages to the session store. Compaction runs from here too, when the context ceiling is
//! crossed, when the model asks or when the user does.

use std::{collections::HashMap, sync::Arc};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    conversation::{
        ContentBlock, Conversation, Message, Role, Stop, StopReason, ToolResultContent,
    },
    error::{MekaError, Result},
    frontend::{FrontendEvent, PermissionOutcome, PermissionRequest, PromptedCall},
    image::ImageSource,
    prompt,
    provider::{CompletionRequest, Provider, ResolvedProfile, StreamEvent, ToolDefinition},
    skills::SkillCache,
    store::{Store, memory::MemoryStore},
    tools::ToolRegistry,
};

mod compaction;
mod dispatch;
mod fallback;
mod recovery;
mod turn;

pub(crate) use self::{compaction::compaction_refusal, turn::*};
use self::{compaction::*, recovery::*};
use crate::session::{AgentOptions, SessionCells};

/// What a request went to: the profile, and the model it named where that is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServedBy {
    pub(crate) profile: String,
    pub(crate) model: Option<String>,
}

impl ServedBy {
    /// Whether a request to `other` switches from `self`: another profile, or another model where
    /// both name one. A model read back from a stored reply is the one the response named, which
    /// need not spell the configured one, so it is never compared.
    fn differs_from(&self, other: &Self) -> bool {
        self.profile != other.profile
            || matches!((&self.model, &other.model), (Some(was), Some(is)) if was != is)
    }
}

/// Driver for a single conversation. One [`Agent`] handles one or more sequential turns against a
/// single provider, with a shared tool registry, shared permission state, and a persistent SQLite
/// session. A turn fans out tool calls (in parallel via `join_all`) and persists every assistant
/// and tool-result message to the session store.
///
/// `Agent` is held across turns *and* across providers: [`Self::set_provider`] moves a live one, so
/// a switch keeps the conversation, the session lock and the background-task registry. `/profile`,
/// `PATCH /v1/sessions/{id}` and ACP's `session/set_config_option` all land there.
pub(crate) struct Agent {
    /// The live state of the session this agent drives, shared by handle with every tool and with
    /// the host: permission, working directory, the published profile, the gauges, the
    /// frontend. The agent reads and writes through the cells rather than copies of them, so a
    /// change made anywhere reaches everywhere.
    cells: SessionCells,
    /// What the shell holds for `cells.network`, which its backend may narrow; fixed with the
    /// cells, since neither the setting nor the backend changes within a session.
    shell_network: crate::config::Network,
    /// Whether the shell's reads follow the read boundary on this backend.
    shell_confines_reads: bool,
    /// Whether this is the session's own agent or a worker spawned from it.
    role: AgentRole,
    /// The MCP manager, held weakly like the materials hold it; `None` where the process has none.
    /// A worker never consults it: see [`Self::mcp_manager`].
    mcp_manager: Option<std::sync::Weak<crate::mcp::McpClientManager>>,
    tool_registry: ToolRegistry,
    /// What keeps the registry following the MCP manager's tool changes, held for as long as this
    /// agent lives, since the manager holds it only weakly. `None` for a worker, whose registry
    /// takes the tools once at its spawn, and where the process has no manager.
    mcp_subscription: Option<crate::tools::mcp_adapter::McpSubscription>,
    store: Store,
    options: AgentOptions,
    /// Last checklist state pushed to the frontend, so a `checklist_*` call that changes nothing
    /// doesn't re-render the list. Private to this `Agent`; sub-agents route through `Agent::new`
    /// and so get their own.
    last_rendered_checklist: tokio::sync::RwLock<Option<crate::checklist::ChecklistState>>,
    /// The tool/skill/MCP picture the model was last shown. `None` means "tell it everything": a
    /// fresh or rewound conversation. Compaction publishes the snapshot restored into its saved
    /// summary, so the continuing loop has that picture already.
    last_rendered_world: tokio::sync::RwLock<Option<crate::prompt::WorldSnapshot>>,
    /// The turn this agent is running, for as long as it runs it, a compaction run between turns
    /// included, since that is a turn of its own. Every row the agent writes names it; the store
    /// is told rather than left to find an open turn, which a dead process can leave behind.
    current_turn: std::sync::Mutex<Option<uuid::Uuid>>,
    /// What the compactions run since the current turn opened have spent, for the turn's row: a
    /// turn's spend is its rounds and the compactions it ran. Never shared with a sub-agent, whose
    /// turns are rows of its own session.
    compaction_spend: std::sync::Mutex<crate::stats::TokenUsage>,
    /// Whether a write of the conversation failed since memory last matched the store, so memory
    /// may hold what the store lacks; see [`Agent::match_the_store`].
    store_behind: std::sync::atomic::AtomicBool,
    /// Where the view stops being known accepted after [`Agent::match_the_store`] replaced it:
    /// the first position at which what the store held differed from what memory had sent, so
    /// content a provider rejected and a repair the store never took had degraded can be degraded
    /// again. Every turn's degrade reaches from there at the furthest until a request is accepted;
    /// a compaction, which moves every position, widens it to the whole view.
    unaccepted_from: std::sync::Mutex<Option<usize>>,
    /// Shared skill cache. Re-checks the on-disk snapshot at the top of each turn and re-discovers
    /// when something changed, so adds / removes / frontmatter edits land without restart.
    /// Body-only edits take effect even sooner; `load_skill_body` re-reads from disk on every
    /// invocation regardless of cache state.
    skills: Arc<SkillCache>,
    /// Shared memory cache, same contract as `skills`: re-checked at the top of each turn so a
    /// memory the agent writes mid-turn appears in the very next turn's index.
    memories: Arc<MemoryStore>,
    /// How many times this session has been compacted, for the `[Context budget]` block.
    ///
    /// Held in memory and seeded lazily from the database ([`GENERATION_UNKNOWN`]) rather than
    /// queried per turn: the count only changes when this agent compacts, so one read per process
    /// is enough and a resumed session still reports its true generation. `context_check` goes to
    /// the database directly, since it is on demand and can afford to be authoritative.
    compaction_generation: std::sync::atomic::AtomicU64,
    /// Per-turn map of `tool_use_id` → what the tool said about spilling its result: the name an
    /// MCP adapter wants an oversized output persisted under, or that the tool sized the result to
    /// the context itself. Taken by the turn loop each round for `persist_oversized_results`.
    scratchpad_hints:
        Arc<tokio::sync::RwLock<std::collections::HashMap<String, crate::tools::SpillHint>>>,
    /// Tools that have already been the subject of a [`Self::schema_advisory`]. Held rather than
    /// re-sent, because the advisory lives on in the conversation and a second copy teaches
    /// nothing while costing context on every later call.
    ///
    /// Cleared by [`Self::compact_session`], for the reason the read tracker beside it is: a
    /// summary may have taken the advisory with it, and the set is a claim about a conversation
    /// that no longer exists.
    schema_advisories_sent: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Images the request budget redacted from the round in flight, as the provider reported them,
    /// waiting to be recorded on the conversation the moment the round's answer lands. Cleared
    /// before each request, so a report from a compaction's own requests never lands on a view it
    /// does not address.
    pending_redactions: Arc<std::sync::Mutex<Vec<crate::image::RedactedImage>>>,
    /// Ceiling on this session's concurrent background tasks, from `[background] max_tasks`. Zero
    /// when the feature is off, which is also what refuses a call that somehow arrives anyway.
    background_max_tasks: usize,
    /// Counters surfaced by `/status`. Shared with the Claude providers, which increment the
    /// redaction-related fields when oversized request bodies trigger image-block redaction.
    session_stats: Arc<crate::stats::SessionStats>,
    /// Where this conversation's most recent provider request id waits for the next request to
    /// name it. Per-`Agent`, so a sub-agent reports its own last response rather than its
    /// spawner's. Read and written only by the Claude subscription provider, which is the one
    /// backend that puts it on the wire (`cc_prev_req`); every other backend leaves it empty.
    previous_request: crate::provider::PreviousRequestSlot,
    /// The message id twin of [`Self::previous_request`], read for
    /// `diagnostics.previous_message_id`.
    previous_message: crate::provider::PreviousMessageSlot,
    /// What set the last compaction going, waiting for the conversation's next request to report
    /// it in the context-compacted headers, which is when Claude Code clears its own flag. Set by
    /// the root agent alone, since Claude Code stamps it on the main thread and nowhere else.
    context_compacted: std::sync::Mutex<Option<crate::provider::CompactionKind>>,
    /// The main thread's last response and the one before its last compaction, which the root
    /// agent's turns hand their requests and the Claude drivers record into as responses arrive.
    main_thread: crate::provider::MainThreadResponses,
    /// Conversation length at the time of the most recent request the provider *accepted*, or
    /// [`LAST_ACCEPTED_UNKNOWN`] before the first one. Everything appended past it is what a
    /// `MekaError::InvalidRequest` is allowed to blame: the failing request differs from the last
    /// good one by exactly those messages, which is how `run_turn` locates the offending content
    /// without parsing the provider's error path (Anthropic's `messages.34.content.0…`), a shape
    /// no other backend produces.
    ///
    /// Carried across turns rather than reset per turn so a turn that failed *after* appending its
    /// user message leaves that message a suspect on the retry; a fresh-per-turn floor would put
    /// it out of reach and leave the session stuck. The cost is that it must be invalidated
    /// whenever the conversation is rewritten under the agent, which
    /// [`Self::reset_conversation_markers`] and `compact_session` are responsible for.
    ///
    /// Atomic rather than `&mut` because `run_turn` takes `&self`; never shared between agents
    /// (sub-agents construct their own through [`Self::new`]).
    last_accepted_len: std::sync::atomic::AtomicUsize,
    /// What the session's own profile served last, once this agent has had a request accepted by
    /// it; see [`Agent::switched_from`].
    served_by: std::sync::Mutex<Option<ServedBy>>,
    /// Every profile the process configured, for the fallbacks a turn may move to and the breaker
    /// that says which of them failed lately.
    providers: Arc<crate::provider::ProviderRegistry>,
    /// The profiles this turn has already sent its request to, so a turn asks each profile in its
    /// chain at most once; forgotten when the turn's routing ends. See `fallback`.
    profiles_tried: std::sync::Mutex<Vec<String>>,
}

/// Where a rewind of a resident conversation cuts: so many turns back from the end, as the
/// screen's `/rewind` counts, or so many messages, as `POST /rewind` places the cut before a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RewindCut {
    Turns(usize),
    Messages(usize),
}

/// What [`Agent::rewind_resident`] did: the rewind it saved, `None` when the conversation held
/// nothing to cut there, and whether it first replaced the conversation with what the store holds.
#[derive(Debug)]
pub(crate) struct ResidentRewind {
    pub(crate) event: Option<crate::conversation::Event>,
    pub(crate) matched: bool,
}

/// What a worker descends from: the prompt its spawning call answered, so its requests bill to
/// it, its spawner's agent id when the spawner is itself a worker, and the session at the root of
/// its family, which its requests name as the conversation they belong to. The prompt id alone of
/// the spawning turn's attribution: Claude Code stamps neither an origin nor a position on a
/// sub-agent's messages, so a sub-agent's requests report neither.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct WorkerLineage {
    pub(crate) prompt_id: Option<uuid::Uuid>,
    pub(crate) parent_agent_id: Option<String>,
    pub(crate) root_session_id: Option<uuid::Uuid>,
}

/// Whether an agent is the session's own or a worker spawned from it, and everything that follows
/// from that in one place: whose prompt its requests bill to, whether it persists the shared
/// statistics onto its row, whether it consults the MCP manager, and whether it may detach work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AgentRole {
    Root,
    Worker(WorkerLineage),
}

impl AgentRole {
    pub(crate) fn is_worker(&self) -> bool {
        matches!(self, Self::Worker(_))
    }

    pub(crate) fn is_root(&self) -> bool {
        matches!(self, Self::Root)
    }

    fn inherited_prompt_id(&self) -> Option<uuid::Uuid> {
        match self {
            Self::Root => None,
            Self::Worker(lineage) => lineage.prompt_id,
        }
    }
}

impl Agent {
    pub(crate) fn new(
        materials: &crate::session::SessionMaterials,
        cells: SessionCells,
        tool_registry: ToolRegistry,
        options: AgentOptions,
        role: AgentRole,
    ) -> Self {
        // The registry's switch is the one definition of whether background is on: it is what
        // offers `background` to the model, so the ceiling refusing a call the model was told
        // about cannot disagree with it. Zero for a worker whatever the configuration says: a
        // worker runs only inside its parent's call, and nothing opens a turn of its own for a
        // report between follow-ups, so a task outliving the call would report to nobody until a
        // follow-up the parent may never make.
        let background_max_tasks = match role {
            AgentRole::Root if tool_registry.background_enabled() => materials.background.max_tasks,
            _ => 0,
        };
        let shell_network =
            crate::sandbox::held_network(&materials.core.sandbox_capability, cells.network);
        let shell_confines_reads =
            crate::sandbox::shell_confines_reads(&materials.core.sandbox_capability);
        Self {
            cells,
            shell_network,
            shell_confines_reads,
            role,
            mcp_manager: materials.mcp_manager.clone(),
            options,
            tool_registry,
            mcp_subscription: None,
            store: materials.store.clone(),
            last_rendered_checklist: tokio::sync::RwLock::new(None),
            last_rendered_world: tokio::sync::RwLock::new(None),
            current_turn: std::sync::Mutex::new(None),
            compaction_spend: std::sync::Mutex::new(crate::stats::TokenUsage::default()),
            store_behind: std::sync::atomic::AtomicBool::new(false),
            unaccepted_from: std::sync::Mutex::new(None),
            skills: materials.skills.clone(),
            memories: materials.memories.clone(),
            compaction_generation: std::sync::atomic::AtomicU64::new(GENERATION_UNKNOWN),
            scratchpad_hints: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
            schema_advisories_sent: Arc::new(std::sync::Mutex::new(
                std::collections::HashSet::new(),
            )),
            pending_redactions: Arc::new(std::sync::Mutex::new(Vec::new())),
            background_max_tasks,
            session_stats: Arc::clone(&materials.session_stats),
            // Fresh per agent: it describes one conversation, and a worker's requests are not its
            // spawner's.
            previous_request: crate::provider::PreviousRequestSlot::default(),
            previous_message: crate::provider::PreviousMessageSlot::default(),
            context_compacted: std::sync::Mutex::new(None),
            main_thread: crate::provider::MainThreadResponses::default(),
            last_accepted_len: std::sync::atomic::AtomicUsize::new(LAST_ACCEPTED_UNKNOWN),
            served_by: std::sync::Mutex::new(None),
            providers: Arc::clone(&materials.providers),
            profiles_tried: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The cells this agent drives, for a host that reads them without going through a turn.
    pub(crate) fn cells(&self) -> &SessionCells {
        &self.cells
    }

    /// Keep the registry following the MCP manager for as long as this agent lives.
    pub(crate) fn hold_mcp_subscription(
        &mut self,
        subscription: crate::tools::mcp_adapter::McpSubscription,
    ) {
        self.mcp_subscription = Some(subscription);
    }

    /// What the session's own profile sends to: its name and the model its provider names. A
    /// fallback serving in its place is not the session's, so it is never what a switch is from.
    fn own_server(&self) -> ServedBy {
        let named = self.cells.profile.named();
        ServedBy {
            model: named.provider.model().map(str::to_string),
            profile: named.profile,
        }
    }

    /// The profile the session's own last accepted request went to, when its own profile or that
    /// profile's model has changed since: a switch, whose rejection is the switcher's to handle
    /// (AGENTS.md, "What goes back to a provider", rule 3). `None` when nothing was accepted yet,
    /// nothing changed, or the profile is no longer configured, since a rename leaves the old name
    /// in the history and nothing tells it from a profile removed.
    ///
    /// Before this agent has a request accepted, the replies the context holds say what served
    /// it: every door that makes a stored conversation resident (a resume under `--profile`, an
    /// editor's load, a re-attach, a reopened sub-agent, a rewrite of the log) reaches a turn
    /// with nothing sent from this process yet. A context that holds none, as after a compaction
    /// that kept no turn, carries nothing another profile produced, so it is no switch.
    pub(crate) async fn switched_from(&self) -> Option<String> {
        let known = crate::sync::lock(&self.served_by).clone();
        let last = match known {
            Some(last) => last,
            None => self.recorded_server().await?,
        };
        (last.differs_from(&self.own_server())
            && self
                .providers
                .catalog()
                .profiles
                .contains_key(&last.profile))
        .then_some(last.profile)
    }

    /// The profile the latest reply in the context the session's own profile served names as the
    /// one that sent its request ([`Store::last_context_reply_profile`]), with no model, since the
    /// one a response names need not spell the configured one.
    async fn recorded_server(&self) -> Option<ServedBy> {
        let session_id = self.session_id()?;
        match self.store.last_context_reply_profile(session_id).await {
            Ok(profile) => profile.map(|profile| ServedBy {
                profile,
                model: None,
            }),
            Err(error) => {
                tracing::warn!("failed to read the latest reply's profile: {error}");
                None
            }
        }
    }

    /// Note that a request was accepted, by the session's own profile unless a fallback serves in
    /// its place, which records nothing: the profile coming back after it is no switch.
    pub(crate) fn note_served(&self) {
        if self.serving_fallback().is_none() {
            *crate::sync::lock(&self.served_by) = Some(self.own_server());
        }
    }

    /// The session this agent is on, or `None` before its first turn has created one.
    pub(crate) fn session_id(&self) -> Option<Uuid> {
        self.cells.session_id.get()
    }

    /// The provider this agent talks to now: whatever the published profile says. Read per use
    /// rather than held, so a switch is one store into the cell and nothing to keep in step.
    pub(crate) fn provider(&self) -> Arc<dyn Provider> {
        self.cells.profile.current().provider
    }

    /// The MCP manager, for the readiness gate and the server instructions in the prompt. `None`
    /// for a worker: its tools were fixed at spawn and it has no `[MCP]` section to fill, so it
    /// neither waits for servers nor describes them.
    fn mcp_manager(&self) -> Option<Arc<crate::mcp::McpClientManager>> {
        if self.role.is_worker() {
            return None;
        }
        self.mcp_manager.as_ref()?.upgrade()
    }

    /// Move this agent onto another profile, mid-conversation.
    ///
    /// Every surface that offers the switch lands here: `/profile`, `PATCH /v1/sessions/{id}` and
    /// ACP's `session/set_config_option`. All three parts move together because all three describe
    /// one profile: a profile that disagreed with the provider beside it would make the row a lie,
    /// and a context window left behind would gauge the new model against the old one's size and
    /// compact at the wrong point (or never). A fallback serving in the old profile's place ends
    /// with the move; see `fallback`.
    pub(crate) fn set_provider(&self, resolved: ResolvedProfile) {
        self.cells.profile.store(&resolved);
    }

    /// The window this agent gauges against, and the one every collaborator watching the published
    /// cell sees.
    ///
    /// Read from the cell rather than mirrored into a field of its own: hand-written assignments
    /// enforcing what the cell already guarantees break the day a third holder is added and only
    /// two are remembered.
    pub(crate) fn context_window(&self) -> u64 {
        self.cells.profile.context_window()
    }

    /// Point the occupancy gauge at a cell a test can read, the way a host's frontend gauge does
    /// through [`crate::session::SessionCells`].
    #[cfg(test)]
    pub(crate) fn set_context_tokens_for_test(&mut self, cell: Arc<std::sync::atomic::AtomicU64>) {
        self.cells.context_tokens = cell;
    }

    /// Move the window without a whole profile switch, for the tests that drive the auto-compaction
    /// guards. Goes through the published cell rather than poking an atomic, so the profile a test
    /// leaves behind is one the agent could actually be in.
    #[cfg(test)]
    pub(crate) fn set_context_window_for_test(&self, window: u64) {
        let mut resolved = self.cells.profile.current();
        resolved.context_window = window;
        self.set_provider(resolved);
    }

    /// The occupancy above which a turn compacts, or `None` when auto-compaction cannot apply.
    ///
    /// `None` for auto-compaction switched off, and for a zero window, which is not a small window
    /// but "unknown": a ceiling of zero would compact every turn including the first.
    ///
    /// One function for the four sites that need it (the reactive check at a turn's start and
    /// after each of its rounds, the proactive projection before the first request, and the
    /// overflow-recovery guard), so the formula and its two-part guard cannot drift between them.
    pub(crate) fn auto_compact_ceiling(&self) -> Option<u64> {
        if !self.options.auto_compact {
            return None;
        }
        let window = self.context_window();
        (window > 0)
            .then(|| crate::session::context_ceiling(window, self.options.context_ceiling_percent))
    }

    /// Publish what is in context now: to the cell the gauges read, to the frontend as a
    /// measurement, and to the session row, so a resume seeds its gauge from this measurement
    /// rather than an estimate. The write is best-effort: the gauge is what decides, and a row that
    /// missed a write reads one measurement stale, which the next turn corrects.
    pub(super) async fn record_context_tokens(&self, total: u64) {
        self.cells.record_context_tokens(total);
        self.cells
            .frontend
            .emit(FrontendEvent::ContextMeasured {
                used: total,
                window: self.context_window(),
            })
            .await;
        if let Some(session_id) = self.cells.session_id.get()
            && let Err(error) = self.store.save_context_tokens(session_id, total).await
        {
            tracing::warn!("failed to record the context occupancy: {error}");
        }
    }

    /// How many pieces the standing instructions this session runs under were read as, the
    /// files `[instructions].files` names included; zero for none.
    pub(crate) fn user_instructions_count(&self) -> usize {
        self.options.user_instructions_count
    }

    /// What this agent runs on, for a host that has to report it.
    ///
    /// The session's own profile, which is not the process default once a resume or a switch has
    /// happened, or the fallback serving this turn in its place; the only thing a status display
    /// may read if it is to agree with the turn.
    pub(crate) fn profile(&self) -> String {
        self.cells.profile.current().profile
    }

    /// The project this agent's session is on, or `None`: the memory tier its writes land in and
    /// the tiers it sees. Read per use rather than held, as the provider is, so a move is one
    /// store into the cell.
    pub(crate) fn project(&self) -> Option<String> {
        self.cells.project.get()
    }

    /// Move this agent's session onto another project, or off one, mid-conversation.
    ///
    /// Every surface that offers the move lands here: `/project`, `PATCH /v1/sessions/{id}` and
    /// ACP's `session/set_config_option`. The row is the caller's to write, through
    /// `host::assembly::record_project_switch`; the next turn's context restates the memory
    /// section for the new view.
    pub(crate) fn set_project(&self, project: Option<String>) {
        self.cells.project.set(project);
    }

    /// The slot holding the lock on a session this agent created, for a host that has to outlive
    /// the turn that took it.
    ///
    /// The screen needs all three of what this allows: to leave the lock held between turns, to
    /// replace it when `/fork` moves the conversation to a copy, and to drop it after its last
    /// message rather than whenever the agent happens to fall out of scope.
    pub(crate) fn session_lock_slot(&self) -> crate::store::SessionLockSlot {
        Arc::clone(&self.cells.session_lock)
    }

    /// Build an `Agent` configured for sub-agent use: silent, with no MCP readiness gate.
    ///
    /// Inherits `sandboxed_shell` and the auto-compaction settings from the parent's options.
    /// `user_instructions` is deliberately *not* inherited: they describe the root agent, and a
    /// worker handed one task by one of its turns is not that agent.
    ///
    /// `sub_system_prompt` is the pre-built sub-agent system prompt (typically from
    /// `build_subagent_system_prompt`); `run_turn` uses it verbatim instead of building one
    /// dynamically.
    ///
    /// `frontend` decides where the sub-agent's output and permission requests go. The standard
    /// caller (the `agent_spawn` tool) uses [`crate::frontend::PermissionForwardingFrontend`]
    /// wrapping the parent's frontend. That wrapper drops emits (the sub-agent's report flows back
    /// via the tool result) but forwards approval prompts so the user is asked in their original
    /// UI. Tests can pass [`crate::frontend::SilentFrontend`] for fully-isolated sub-agent
    /// runs.
    ///
    /// Doesn't call `set_mcp_manager`. MCP tool dispatch from the sub-agent's registry works
    /// without an attached manager because the adapters delegate through `Arc<ServerEntry>`
    /// directly, and the paths that do need the manager (`tool_load`, the unknown-tool
    /// explanation) reach it through the registry, which
    /// [`crate::tools::mcp_adapter::install_on_worker_registry`] wires up.
    pub(crate) fn new_subagent(
        materials: &crate::session::SessionMaterials,
        // The worker's own cells. Its profile is a detached cell seeded from its binding: what the
        // parent runs on *now*, or the profile its spawn call named. It inherits the window with
        // the provider rather than from `parent_options`, which is a clone frozen when the session
        // was assembled and cannot hear about a switch.
        cells: crate::session::SessionCells,
        tool_registry: ToolRegistry,
        parent_options: &AgentOptions,
        sub_system_prompt: String,
        lineage: WorkerLineage,
    ) -> Self {
        let options = AgentOptions {
            sandboxed_shell: parent_options.sandboxed_shell,
            one_shot: parent_options.one_shot,
            // A sub-agent has no `[Scheduled]` section: the schedules belong to the parent's
            // session, and `new_subagent` gives it a session of its own.
            gate_tools: None,
            // Deliberately not inherited. Instructions are installation-wide and describe the
            // root agent; a worker handed a task by another agent is not that agent. The
            // sub-agent's system prompt is built by
            // `crate::tools::subagent::build_subagent_system_prompt` and skills are the reusable
            // worker-instruction unit.
            user_instructions: None,
            user_instructions_count: 0,
            // Follows the parent because the flag is the one lever a user has for an endpoint that
            // lacks SSE, and a sub-agent on that endpoint would fail streaming where its parent
            // does not. Nothing of the sub-agent's output is rendered either way, so the choice is
            // about the wire alone, and a whole reply is safe to wait for because a dead peer is
            // found by the transport (`provider::build_http_client`) rather than by a clock on the
            // reply. No MCP readiness gate.
            streaming: parent_options.streaming,
            // The ceiling and auto-compaction are inherited: a worker handed a large task has the
            // same context window as its parent and the same need to compact within it.
            context_ceiling_percent: parent_options.context_ceiling_percent,
            auto_compact: parent_options.auto_compact,
            // Inherited for the same reason: a worker that compacts is about to
            // discard its own working state, and the checkpoint is what lets it keep the part that
            // mattered. It reaches its own memory only if the spawn granted it any, so a worker
            // with no memory access still gets the better summary and simply has nowhere to write.
            compact_checkpoint: parent_options.compact_checkpoint,
            // Inherited because the sweep is store-wide and reads every session the same way; a
            // worker that outlived the window would otherwise carry turns the rule says are gone.
            turn_retention: parent_options.turn_retention,
            mcp_grace: std::time::Duration::ZERO,
            system_prompt_override: Some(sub_system_prompt),
        };
        Self::new(
            materials,
            cells,
            tool_registry,
            options,
            AgentRole::Worker(lineage),
        )
    }

    /// The session of the conversation this agent's requests belong to: its own for the root
    /// agent, and for a worker the one at the root of its family.
    pub(crate) fn root_session_id(&self) -> Option<uuid::Uuid> {
        match &self.role {
            AgentRole::Root => self.cells.session_id.get(),
            AgentRole::Worker(lineage) => lineage.root_session_id,
        }
    }

    /// How this agent's requests name it when it is a worker: its id from its own session, its
    /// spawner's from the lineage. `None` for the root, and for a worker before its session
    /// exists, which no request precedes.
    pub(crate) fn worker_identity(&self) -> Option<crate::provider::WorkerIdentity> {
        let AgentRole::Worker(lineage) = &self.role else {
            return None;
        };
        let session_id = self.cells.session_id.get()?;
        Some(crate::provider::WorkerIdentity {
            agent_id: crate::provider::WorkerIdentity::agent_id_for(session_id),
            parent_agent_id: lineage.parent_agent_id.clone(),
        })
    }

    /// Whether this agent detaches tool calls and carries their outcomes: the registry's switch,
    /// which is also what offers `background` to the model. Off for a worker and for every host
    /// that never enabled it.
    pub(crate) fn background_enabled(&self) -> bool {
        self.tool_registry.background_enabled()
    }

    /// Snapshot of the per-session counters used by `/status`. Called from the screen on demand.
    pub(crate) fn session_stats_snapshot(&self) -> crate::stats::SessionStatsSnapshot {
        self.session_stats.snapshot()
    }

    /// Live context occupancy for `/status`: `(tokens_in_context, context_window)`.
    ///
    /// `tokens_in_context` is the total tokens of this agent's most recent provider round (all
    /// input tiers + output) = what the next request re-sends minus the new prompt; `0` before
    /// the first turn. It is per-`Agent`, so sub-agents are excluded; a sub-agent's *returned
    /// result* counts only insofar as it became a tool result in this agent's own context.
    /// `context_window` is the resolved window for the active model (`0` if unknown).
    pub(crate) fn context_usage(&self) -> (u64, u64) {
        (
            self.cells
                .context_tokens
                .load(std::sync::atomic::Ordering::Relaxed),
            self.context_window(),
        )
    }

    /// What the system prompt is built from. Read once per build and fixed for the session: the
    /// options never change, and the built-in tools named here are settled before the first turn.
    fn system_prompt_inputs(&self) -> crate::prompt::SystemPromptInputs<'_> {
        crate::prompt::SystemPromptInputs {
            sandboxed_shell: self.options.sandboxed_shell,
            user_instructions: self.options.user_instructions.as_deref(),
            one_shot: self.options.one_shot,
            background: self.tool_registry.background_enabled().then(|| {
                crate::prompt::BackgroundTools {
                    task_list: self.tool_registry.get("task_list").is_some(),
                    task_cancel: self.tool_registry.get("task_cancel").is_some(),
                }
            }),
            scheduling: self.tool_registry.get("schedule_create").is_some(),
            auto_compact: self.options.auto_compact,
            turn_retention: self.options.turn_retention,
            conversation_search: self.tool_registry.get("conversation_search").is_some(),
            conversation_read: self.tool_registry.get("conversation_read").is_some(),
            memory_write: self.tool_registry.get("memory_write").is_some(),
        }
    }

    /// The occupancy figures behind the `[Context budget]` block the turn path pushes to the model.
    ///
    /// `GET /v1/sessions/{id}/context` deliberately does *not* route through here: it reads the
    /// same counters off `SessionEntry` as atomics so it can answer during a turn instead of
    /// waiting on the runtime mutex. The two agree because they read the same handles, not because
    /// they share this function, so a change here has to be mirrored there.
    ///
    /// `used` is `0` until the first provider response of this process lands, and for a session
    /// reopened over a row that recorded no measurement: the conversation is long but nothing has
    /// measured it yet. Callers that render a percentage must treat `0` as unmeasured rather than
    /// empty, the way [`crate::prompt::ContextBudget::render`] does.
    pub(crate) async fn context_budget(&self, session_id: Uuid) -> crate::prompt::ContextBudget {
        crate::prompt::ContextBudget {
            used: self
                .cells
                .context_tokens
                .load(std::sync::atomic::Ordering::Relaxed),
            window: self.context_window(),
            compact_at_percent: self
                .options
                .auto_compact
                .then_some(self.options.context_ceiling_percent),
            generation: self.compaction_generation(session_id).await,
        }
    }

    /// The reasoning-effort value this agent's provider will send on the wire, or `None` when it
    /// sends none. Used by the `/status` model block.
    pub(crate) fn resolved_effort(&self) -> Option<String> {
        self.provider().resolved_effort()
    }

    /// Fetch the account's rate-limit usage from the active provider, for the `/usage` command.
    /// `Ok(None)` when the provider has no per-account usage endpoint.
    pub(crate) async fn fetch_usage(&self) -> Result<Option<crate::provider::AccountUsage>> {
        self.provider().fetch_usage().await
    }

    /// Replace `conversation` with what the store holds of session `session_id` when the two views
    /// hold different numbers of messages, ahead of anything counted on one view and applied to the
    /// other, as a rewind, a repair and a redaction are: a count taken on either would cut the
    /// other in the wrong place. A view that differs only in what a message says (a repair or
    /// redaction whose save failed) cuts both in one place, and is left as it is. The store's is
    /// what a resume would load, so it is the one both keep, and what it lacks is lost here as it
    /// would be there. Whether it replaced anything.
    pub(crate) async fn match_the_store(
        &self,
        session_id: Uuid,
        conversation: &mut crate::conversation::Conversation,
    ) -> Result<bool> {
        let stored = self.store.load_view_events(session_id).await?;
        let stored_len = crate::conversation::Conversation::from_events(stored).len();
        if stored_len == conversation.len() {
            self.store_behind
                .store(false, std::sync::atomic::Ordering::Relaxed);
            return Ok(false);
        }
        let stored = self.store.load_conversation(session_id).await?;
        let unchanged = stored
            .as_slice()
            .iter()
            .zip(conversation.as_slice())
            .take_while(|(stored, held)| stored == held)
            .count();
        {
            let mut from = crate::sync::lock(&self.unaccepted_from);
            *from = Some(from.map_or(unchanged, |earlier| earlier.min(unchanged)));
        }
        tracing::warn!(
            "session {session_id}: a save failed, so the conversation goes on from the {stored} \
             message(s) the store holds rather than the {held} in memory",
            stored = stored.len(),
            held = conversation.len(),
        );
        self.cells
            .frontend
            .emit(FrontendEvent::Notice(crate::frontend::Notice::warn(
                "A save failed, so the conversation goes on as the session's store holds it."
                    .to_string(),
            )))
            .await;
        *conversation = stored;
        self.store_behind
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.reset_conversation_markers(conversation).await;
        Ok(true)
    }

    /// [`Self::match_the_store`] when a write of the conversation failed since memory last
    /// matched the store, and nothing otherwise: the doors that would otherwise read the store on
    /// every pass, a turn's start, a compaction and the background poller.
    pub(crate) async fn match_the_store_after_a_failed_save(
        &self,
        session_id: Uuid,
        conversation: &mut crate::conversation::Conversation,
    ) -> Result<bool> {
        if !self.store_behind.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(false);
        }
        self.match_the_store(session_id, conversation).await
    }

    /// Rewind the resident `conversation` of session `session_id` by `cut`, in memory and in the
    /// store alike: matched to the store first, so the cut lands in one place on both, then saved,
    /// and put back if the save fails, as a rewind left in memory alone would be undone by the
    /// next resume. The one rewind of a conversation an agent holds, for every host.
    pub(crate) async fn rewind_resident(
        &self,
        session_id: Uuid,
        conversation: &mut crate::conversation::Conversation,
        cut: RewindCut,
    ) -> Result<ResidentRewind> {
        let matched = self.match_the_store(session_id, conversation).await?;
        let rewound = match cut {
            RewindCut::Turns(turns) => conversation.rewind(turns),
            RewindCut::Messages(count) => conversation.rewind_messages(count),
        };
        let Some(event) = rewound else {
            return Ok(ResidentRewind {
                event: None,
                matched,
            });
        };
        if let Err(error) = self.store.save_rewind(session_id, &event).await {
            conversation.pop_repair();
            return Err(error);
        }
        self.reset_conversation_markers(conversation).await;
        Ok(ResidentRewind {
            event: Some(event),
            matched,
        })
    }

    /// Whether a write of the conversation failed since memory last matched the store.
    #[cfg(test)]
    pub(crate) fn is_store_behind(&self) -> bool {
        self.store_behind.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `saved` as it came, noting a failure: memory may now hold what the store lacks. Every save
    /// helper of the agent passes its result through here; the writes of the conversation that do
    /// not, a compaction's and a rewind's, put memory back themselves when they fail.
    fn note_save<T>(&self, saved: Result<T>) -> Result<T> {
        if saved.is_err() {
            self.store_behind
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        saved
    }

    /// Tell the agent that the conversation it holds was rewritten out from under it, as `/rewind`
    /// does. Both markers the agent keeps against message *positions* stop meaning anything and are
    /// cleared: the accepted-prefix length a rejection is measured back from, and the index where
    /// the world-state delta was last rendered.
    ///
    /// Leaving either stale is silently wrong rather than loud. A stale accepted-prefix makes the
    /// degrade-and-retry recovery compute an empty suspect window and quietly not fire; a stale
    /// world-state index makes `run_turn` believe it already told the model about a tool or MCP
    /// server whose announcement the rewind just deleted, so it never mentions it again.
    ///
    /// Compaction replaces the world snapshot with the live context it restores into the summary.
    ///
    /// The read tracker and the schema advisories go with them: each records something the model
    /// was shown in a conversation that no longer exists, and left standing, a `file_edit` after
    /// the rewrite trusts a read the model no longer holds, and a model that repeats a mistake
    /// after a boundary gets no hint for the rest of the session. The gauge is seeded with an
    /// estimate of what is left, on the row as well, so `/status` and the next turn's ceiling
    /// check read the conversation as it is rather than as it was, until the provider measures.
    ///
    /// The checklist is read back from the rewritten log, because the cell is only a copy of what
    /// the conversation records: a rewind that dropped the turn an item was added in has dropped
    /// the item, and a compaction carried the list on its boundary.
    ///
    /// The one reset every door that rewrites the log calls: compaction, a rewind on every host,
    /// and a reload of what the store holds after a failed save. A door that resets its own subset
    /// leaves the rest stale.
    pub(crate) async fn reset_conversation_markers(
        &self,
        conversation: &crate::conversation::Conversation,
    ) {
        let messages = conversation.as_slice();
        self.hydrate_checklist(conversation).await;
        self.last_accepted_len
            .store(LAST_ACCEPTED_UNKNOWN, std::sync::atomic::Ordering::Relaxed);
        // `diagnostics.previous_message_id` and `cc_prev_req` name the response the conversation
        // still ends on, which Claude Code reads off the last assistant message it sends. A rewrite
        // that leaves no assistant message leaves nothing to name, the `null` and the absent
        // segment a first request sends; one that leaves an earlier reply keeps both, since which
        // response Claude Code names then is not known.
        if !messages
            .iter()
            .any(|message| message.role == Role::Assistant)
        {
            *crate::sync::lock(&self.previous_message) = None;
            *crate::sync::lock(&self.previous_request) = None;
        }
        // What served the conversation is read back from its replies when next asked: the rewrite
        // may have taken the one last accepted here.
        *crate::sync::lock(&self.served_by) = None;
        *self.last_rendered_world.write().await = None;
        *crate::sync::lock(&self.context_compacted) = None;
        *crate::sync::lock(&self.main_thread.before_compaction) = None;
        self.note_tools_called(messages);
        self.tool_registry.clear_read_tracker().await;
        crate::sync::lock(&self.schema_advisories_sent).clear();
        self.record_context_tokens(self.cells.estimate_context_tokens(messages))
            .await;
    }

    /// Replace the checklist cell with what `conversation` records, and announce the list when
    /// that changed what was last shown: a rewind that dropped the turn an item was added in has
    /// dropped the item, and a resumed session is owed the list it was left with. Called wherever
    /// the conversation and the cell can disagree: when a persisted session becomes resident, at
    /// the start of every turn, and after every rewrite of the log. The dispatcher announces the
    /// changes the tools make through the same marker, so neither door announces twice.
    pub(crate) async fn hydrate_checklist(&self, conversation: &crate::conversation::Conversation) {
        let state = crate::tools::checklist::replay_checklist(conversation);
        self.cells.checklist.replace(state.clone());
        let changed = {
            let mut last = self.last_rendered_checklist.write().await;
            // Nothing shown yet reads as an empty list, so a list emptied by its last disposition
            // is nothing to announce, as on a fresh session.
            let shown = last.clone().unwrap_or_default();
            let changed = !state.shows_the_same_items(&shown);
            *last = Some(state.clone());
            changed
        };
        if changed {
            self.cells
                .frontend
                .emit(FrontendEvent::ChecklistUpdated { items: state.items })
                .await;
        }
    }

    /// The compaction the next request is the first to follow, if any; see
    /// [`Self::context_compacted`].
    pub(super) fn take_context_compacted(&self) -> Option<crate::provider::CompactionKind> {
        crate::sync::lock(&self.context_compacted).take()
    }

    /// The main thread's records, for a turn's requests to carry; `None` on a worker, whose
    /// responses are never the main thread's.
    pub(super) fn main_thread(&self) -> Option<crate::provider::MainThreadResponses> {
        self.role.is_root().then(|| self.main_thread.clone())
    }

    /// What a compaction about to rewrite the conversation arms: the response the main thread
    /// received since the last one, else what the last one armed and no response has answered
    /// yet. Taken, so a compaction straight after names the same response. `None` on a worker.
    pub(super) fn take_response_before_compaction(&self) -> Option<crate::provider::MainResponse> {
        if !self.role.is_root() {
            return None;
        }
        crate::sync::lock(&self.main_thread.last)
            .take()
            .or_else(|| crate::sync::lock(&self.main_thread.before_compaction).take())
    }

    /// Arm what [`Self::take_response_before_compaction`] took, once the compaction is done.
    pub(super) fn arm_response_before_compaction(
        &self,
        response: Option<crate::provider::MainResponse>,
    ) {
        *crate::sync::lock(&self.main_thread.before_compaction) = response;
    }

    /// Record the tool `name` among those the session called, when the call reaches a tool: one
    /// the registry resolves and the serving wire carries, as Claude Code records a call once its
    /// tool is found. A name no tool answers to was never called, whatever the model asked for,
    /// and neither was one dispatch refuses as not carried. The one rule for both doors, a call
    /// about to go through its admission and a conversation read back.
    pub(super) fn note_tool_called(&self, name: &str) {
        if self.tool_registry.get(name).is_none() || !self.tool_registry.is_carried(name) {
            return;
        }
        self.session_stats
            .record_tools_used([crate::stats::ToolUsed {
                name: name.to_string(),
                mcp: crate::tools::server_of_tool(name).is_some(),
            }]);
    }

    /// Record the tools `messages` call among the session's, in order, by
    /// [`Self::note_tool_called`]'s rule: a conversation as it is read, as Claude Code reads its
    /// transcript on a resume, so a session whose calls were never saved names them still.
    pub(super) fn note_tools_called<'a>(
        &self,
        messages: impl IntoIterator<Item = &'a crate::conversation::Message>,
    ) {
        for message in messages {
            for block in &message.content {
                if let crate::conversation::ContentBlock::ToolUse { name, .. } = block {
                    self.note_tool_called(name);
                }
            }
        }
    }

    /// The registry this agent dispatches through. Exposed so a host that attached it to the MCP
    /// manager can detach it again on the way out.
    pub(crate) fn tool_registry(&self) -> &ToolRegistry {
        &self.tool_registry
    }

    /// Background detachment for a test that built its registry by hand.
    #[cfg(test)]
    pub(crate) fn enable_background_for_test(&mut self, max_tasks: usize) {
        self.tool_registry.enable_background();
        self.background_max_tasks = max_tasks;
    }

    /// The shared registry, for the screen's `/task` command and its Ctrl+C handling.
    pub(crate) fn background_tasks(&self) -> crate::background::BackgroundTasks {
        self.cells.background_tasks.clone()
    }

    /// This agent's session store, so a signal handler can record a terminal outcome without the
    /// screen threading a second handle through every call site.
    pub(crate) fn store(&self) -> Store {
        self.store.clone()
    }

    /// The memory store this agent writes through, for the screen's `/memory` commands, so they
    /// read the store under the same inline budget the agent's writes are held to.
    pub(crate) fn memories(&self) -> &Arc<MemoryStore> {
        &self.memories
    }

    /// Shared handle to the auto-refreshing skill cache. The screen's `/skill <name>` dispatch
    /// reads from this so the agent's system prompt and the user-invocable list never diverge.
    pub(crate) fn skills(&self) -> &Arc<SkillCache> {
        &self.skills
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        conversation::ToolResultContent, permission::SharedPermission, provider::PublishedProfile,
    };

    /// The switch has to reach the collaborators that outlive a turn, not just the agent's own
    /// fields: `agent_spawn` and `context_check` hold the published cell, and a provider cloned
    /// when the session was assembled would go on billing the account the session had just left.
    #[tokio::test]
    async fn a_switch_reaches_everything_holding_the_published_binding() {
        let first: Arc<dyn Provider> =
            Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
        let (agent, _store) = agent_for_test(Arc::clone(&first)).await;
        // The agent's own cell, which is what `agent_spawn` and `context_check` hold.
        agent.set_provider(ResolvedProfile {
            provider: Arc::clone(&first),
            profile: "alpha".to_string(),
            context_window: 32_000,
            vision: true,
            max_output_tokens: None,
        });
        let published = agent.cells.profile.clone();
        let gauge = published.window();
        assert_eq!(published.current().profile, "alpha");
        assert_eq!(gauge.load(std::sync::atomic::Ordering::Acquire), 32_000);

        let second: Arc<dyn Provider> =
            Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
        agent.set_provider(ResolvedProfile {
            provider: Arc::clone(&second),
            profile: "beta".to_string(),
            context_window: 500_000,
            vision: false,
            max_output_tokens: None,
        });

        assert_eq!(published.current().profile, "beta");
        assert!(Arc::ptr_eq(&published.current().provider, &second));
        assert_eq!(gauge.load(std::sync::atomic::Ordering::Acquire), 500_000);
        assert_eq!(agent.profile(), "beta");
        assert_eq!(agent.context_window(), 500_000);
    }

    /// [`agent_for_test`] against a store on disk, for a test that has to break it from outside.
    pub(super) async fn agent_at_for_test(
        provider: Arc<dyn Provider>,
        path: &std::path::Path,
    ) -> (Agent, Store) {
        let store = Store::open(
            Some(path),
            &Default::default(),
            crate::clock::Clock::system(),
        )
        .await
        .expect("open");
        (
            build_test_agent(provider, crate::tools::ToolRegistry::new(), &store),
            store,
        )
    }

    pub(super) async fn agent_for_test(provider: Arc<dyn Provider>) -> (Agent, Store) {
        agent_with_registry_for_test(provider, crate::tools::ToolRegistry::new()).await
    }

    /// A round the store failed to save is in memory alone; before a rewind counts on either
    /// view, the conversation is brought back to the store's, so the count cuts both in one place.
    #[tokio::test]
    async fn a_conversation_ahead_of_the_store_is_brought_back_to_it() {
        use crate::conversation::{Conversation, Event, Message};
        let provider: Arc<dyn Provider> =
            Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
        let (agent, store) = agent_for_test(provider).await;
        let id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create");
        let saved = [
            Message::user("one?"),
            Message::assistant_text("One."),
            Message::user("two?"),
        ];
        for message in &saved {
            store
                .save_event(id, &Event::Append(message.clone()), None)
                .await
                .expect("save");
        }
        let mut conversation =
            Conversation::from_events(saved.iter().cloned().map(Event::Append).collect());
        assert!(
            !agent
                .match_the_store(id, &mut conversation)
                .await
                .expect("read"),
            "the views are one"
        );
        conversation.append(Message::assistant_text("Two, never saved."));
        assert!(
            agent
                .match_the_store(id, &mut conversation)
                .await
                .expect("read")
        );
        assert_eq!(conversation.as_slice(), &saved);

        // A failed save that left the two one length apart in content only, as a repair whose save
        // failed does, cuts both in one place: memory keeps what it sends, and the check is spent.
        let mut rewritten = Conversation::from_events(vec![
            Event::Append(Message::user("one?")),
            Event::Append(Message::assistant_text("One, rewritten.")),
            Event::Append(Message::user("two?")),
        ]);
        let noted: Result<()> = agent.note_save(Err(MekaError::Database("full".to_string())));
        assert!(noted.is_err() && agent.is_store_behind());
        assert!(
            !agent
                .match_the_store_after_a_failed_save(id, &mut rewritten)
                .await
                .expect("read")
        );
        assert_eq!(
            rewritten.as_slice().get(1),
            Some(&Message::assistant_text("One, rewritten."))
        );
        assert!(!agent.is_store_behind(), "the check is spent");
    }

    /// A rewind of a conversation ahead of its store cuts both in one place, whichever way it is
    /// counted: memory is matched to the store first, and the cut is saved.
    #[tokio::test]
    async fn a_rewind_of_a_conversation_ahead_of_its_store_cuts_both_in_one_place() {
        use crate::conversation::{Conversation, Event, Message};
        let provider: Arc<dyn Provider> =
            Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
        let (agent, store) = agent_for_test(provider).await;
        for cut in [RewindCut::Turns(1), RewindCut::Messages(1)] {
            let id = store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create");
            let saved = [
                Message::user("one?"),
                Message::assistant_text("One."),
                Message::user("two?"),
            ];
            for message in &saved {
                store
                    .save_event(id, &Event::Append(message.clone()), None)
                    .await
                    .expect("save");
            }
            let mut conversation =
                Conversation::from_events(saved.iter().cloned().map(Event::Append).collect());
            conversation.append(Message::assistant_text("Two, never saved."));
            let rewind = agent
                .rewind_resident(id, &mut conversation, cut)
                .await
                .expect("rewind");
            assert!(rewind.matched && rewind.event.is_some(), "{cut:?}");
            let stored = Conversation::from_events(store.load_view_events(id).await.expect("view"));
            assert_eq!(
                stored.as_slice(),
                &saved[..2],
                "{cut:?}: the store keeps the first turn"
            );
            assert_eq!(
                conversation.as_slice(),
                &saved[..2],
                "{cut:?}: and so does memory"
            );
        }
    }

    /// A rewind the store cannot take is put back in memory too: left there alone, the next resume
    /// would bring back the turns the model was no longer shown.
    #[tokio::test]
    async fn a_rewind_the_store_cannot_take_is_undone_in_memory() {
        use crate::conversation::{Conversation, Event, Message};
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meka.db");
        let provider: Arc<dyn Provider> =
            Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
        let (agent, store) = agent_at_for_test(provider, &path).await;
        let id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create");
        let saved = [Message::user("one?"), Message::assistant_text("One.")];
        for message in &saved {
            store
                .save_event(id, &Event::Append(message.clone()), None)
                .await
                .expect("save");
        }
        let mut conversation =
            Conversation::from_events(saved.iter().cloned().map(Event::Append).collect());
        // The view reads before the write fails: only the write is refused.
        rusqlite::Connection::open(&path)
            .expect("second connection")
            .execute_batch(
                "CREATE TRIGGER refuse_writes BEFORE INSERT ON messages \
                 BEGIN SELECT RAISE(ABORT, 'full'); END;",
            )
            .expect("refuse writes");
        assert!(
            agent
                .rewind_resident(id, &mut conversation, RewindCut::Turns(1))
                .await
                .is_err()
        );
        assert_eq!(conversation.as_slice(), &saved, "memory keeps the turn");
    }

    /// The previous message and request ids name a reply the conversation still holds: a rewind
    /// that takes every reply clears both, as a first request has neither, and one that leaves a
    /// reply keeps them.
    #[tokio::test]
    async fn a_rewind_that_takes_every_reply_forgets_the_previous_ids() {
        use crate::conversation::{Conversation, Event, Message};
        let provider: Arc<dyn Provider> =
            Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
        let (agent, store) = agent_for_test(provider).await;
        for (turns, kept) in [(1, true), (2, false)] {
            let id = store
                .create_session(None, "test-profile".to_string())
                .await
                .expect("create");
            let saved = [
                Message::user("one?"),
                Message::assistant_text("One."),
                Message::user("two?"),
                Message::assistant_text("Two."),
            ];
            for message in &saved {
                store
                    .save_event(id, &Event::Append(message.clone()), None)
                    .await
                    .expect("save");
            }
            let mut conversation =
                Conversation::from_events(saved.iter().cloned().map(Event::Append).collect());
            *crate::sync::lock(&agent.previous_message) = Some("msg_01last".to_string());
            *crate::sync::lock(&agent.previous_request) = Some("req_011last".to_string());
            let rewind = agent
                .rewind_resident(id, &mut conversation, RewindCut::Turns(turns))
                .await
                .expect("rewind");
            assert!(rewind.event.is_some(), "{turns} turn(s)");
            let expected = |id: &str| kept.then(|| id.to_string());
            assert_eq!(
                *crate::sync::lock(&agent.previous_message),
                expected("msg_01last"),
                "{turns} turn(s)"
            );
            assert_eq!(
                *crate::sync::lock(&agent.previous_request),
                expected("req_011last"),
                "{turns} turn(s)"
            );
        }
    }

    /// The number three separate sites divide by, pinned exactly.
    ///
    /// The tests that drive compaction all force it, so they prove the machinery runs and say
    /// nothing about when it starts, and a wrong ceiling is silent either way: compact every
    /// turn and lose history, or never compact and have the provider reject the turn.
    #[tokio::test]
    async fn the_auto_compaction_ceiling_is_the_configured_percent_of_the_window() {
        let provider: Arc<dyn Provider> =
            Arc::new(crate::provider::mock::MockProvider::from_rounds(Vec::new()));
        let (mut agent, _manager) = agent_for_test(provider).await;

        agent.options.auto_compact = true;
        agent.set_context_window_for_test(200_000);
        assert_eq!(
            agent.auto_compact_ceiling(),
            Some(160_000),
            "80% of 200k; a `*`/`/` slip here moves the trigger by orders of magnitude"
        );

        agent.set_context_window_for_test(1_000_000);
        assert_eq!(agent.auto_compact_ceiling(), Some(800_000));

        // The percent is the user's, not a constant the switch merely turns on.
        agent.options.context_ceiling_percent = 50;
        assert_eq!(agent.auto_compact_ceiling(), Some(500_000));
        agent.options.context_ceiling_percent = 80;

        // Not "a tiny window": a zero window means Meka does not know the size, and a threshold of
        // zero would compact on the very first turn, before there is anything to summarize.
        agent.set_context_window_for_test(0);
        assert_eq!(
            agent.auto_compact_ceiling(),
            None,
            "an unknown window must disable auto-compaction, not set the trigger to zero"
        );

        agent.set_context_window_for_test(200_000);
        agent.options.auto_compact = false;
        assert_eq!(
            agent.auto_compact_ceiling(),
            None,
            "the config switch must win over any window"
        );
    }

    /// A harness that can reach the emergency-compaction arm.
    ///
    /// The default one cannot: it sets `auto_compact: false` and a zero window, and the guard
    /// requires both, so a test driving `FailContextOverflow` through `agent_for_test` proves only
    /// that the guard short-circuits.
    pub(super) async fn agent_that_compacts_for_test(
        provider: Arc<dyn Provider>,
    ) -> (Agent, Store) {
        let (mut agent, store) =
            agent_with_registry_for_test(provider, crate::tools::ToolRegistry::new()).await;
        agent.options.auto_compact = true;
        agent.set_context_window_for_test(200_000);
        (agent, store)
    }

    pub(super) async fn agent_with_registry_for_test(
        provider: Arc<dyn Provider>,
        registry: crate::tools::ToolRegistry,
    ) -> (Agent, Store) {
        let store = Store::for_test().await;
        let agent = build_test_agent(provider, registry, &store);
        (agent, store)
    }

    /// The agent every test harness here builds, separated so one can hand it a different store.
    pub(super) fn build_test_agent(
        provider: Arc<dyn Provider>,
        registry: crate::tools::ToolRegistry,
        store: &Store,
    ) -> Agent {
        build_test_agent_on(
            crate::session::SessionMaterials::for_test(store.clone()),
            ResolvedProfile {
                provider,
                profile: "test-profile".to_string(),
                context_window: 0,
                vision: true,
                max_output_tokens: None,
            },
            Arc::new(crate::frontend::SilentFrontend),
            registry,
        )
    }

    /// [`build_test_agent`] over the materials, the profile and the frontend a test chooses: the
    /// one constructor behind every harness, so a test on another registry builds the same agent.
    pub(super) fn build_test_agent_on(
        materials: crate::session::SessionMaterials,
        resolved: ResolvedProfile,
        frontend: Arc<dyn crate::frontend::Frontend>,
        registry: crate::tools::ToolRegistry,
    ) -> Agent {
        let options = AgentOptions {
            streaming: true,
            one_shot: false,
            sandboxed_shell: false,
            gate_tools: None,
            // 80 rather than the shipped default so the tests that switch compaction on keep
            // their round numbers: 160k of a 200k window.
            context_ceiling_percent: 80,
            auto_compact: false,
            compact_checkpoint: false,
            turn_retention: None,
            user_instructions: None,
            user_instructions_count: 0,
            mcp_grace: std::time::Duration::from_secs(0),
            system_prompt_override: Some("test".to_string()),
        };
        Agent::new(
            &crate::session::SessionMaterials {
                skills: crate::skills::SkillCache::disabled(),
                memories: crate::store::memory::MemoryStore::disabled(),
                ..materials
            },
            crate::session::SessionCells::new(
                SharedPermission::new(
                    crate::permission::Permission::Read,
                    crate::permission::EnabledPermissions::ALL,
                ),
                crate::workspace::SharedCwd::new(std::env::temp_dir()),
                crate::workspace::SharedRoots::default(),
                PublishedProfile::detached(&resolved),
                frontend,
            ),
            registry,
            options,
            AgentRole::Root,
        )
    }

    pub(super) fn image_source() -> ImageSource {
        ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "QUJD".to_string(),
        }
    }

    pub(super) const REJECTION: &str = "API returned status 400 Bad Request: the image was specified using \
                             the image/png media type, but the image appears to be a image/jpeg \
                             image";

    /// A deferred tool with a documented optional parameter, standing in for mekabridge's
    /// `send_file`.
    pub(super) struct SendFileFixture;

    #[async_trait::async_trait]
    impl crate::tools::Tool for SendFileFixture {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "mcp__bridge__send_file".to_string(),
                description: "Send a file to a conversation.".to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Path to the file"},
                        "as_photo": {
                            "type": "boolean",
                            "default": false,
                            "description": "Send as a viewable photo rather than a document.",
                        },
                    },
                    "required": ["path"]
                }),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> crate::permission::Permission {
            crate::permission::Permission::Read
        }

        async fn execute(
            &self,
            input: serde_json::Value,
            _context: crate::tools::ToolContext,
        ) -> Result<crate::tools::ToolOutput> {
            // One path that fails, so a test can tell a call that ran and failed from one that
            // never ran: the two are treated differently by the schema advisory's bookkeeping.
            if input.get("path").and_then(serde_json::Value::as_str) == Some("/missing.png") {
                return Ok(crate::tools::ToolOutput::text(
                    "No such file: /missing.png".to_string(),
                    true,
                ));
            }
            Ok(crate::tools::ToolOutput::text(
                "Sent (message id 1)".to_string(),
                false,
            ))
        }
    }

    pub(super) fn send_file_registry() -> crate::tools::ToolRegistry {
        let registry = crate::tools::ToolRegistry::new();
        registry.register_load_tool_for_test();
        registry
            .register(Arc::new(SendFileFixture))
            .expect("register fixture");
        registry.mark_deferred("mcp__bridge__send_file");
        registry
    }

    /// `count` user turns with an answer each, long enough that a cap on the message count would
    /// cut it, so a test built on it can fail if one comes back.
    pub(super) fn alternating_turns(count: usize) -> Conversation {
        let mut messages = Conversation::new();
        for index in 0..count {
            messages.append(Message::user(format!("question {index}")));
            messages.append(Message::assistant_text(format!("answer {index}")));
        }
        messages
    }

    pub(super) fn user_message(text: &str) -> Message {
        Message::user(text)
    }

    pub(super) fn assistant_message(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
                provider_fields: None,
            }],
            provider_fields: None,
        }
    }

    pub(super) fn assistant_tool_use() -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call_1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({"path": "/tmp/test"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        }
    }

    pub(super) fn tool_result_message() -> Message {
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call_1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "file contents".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        }
    }
}
