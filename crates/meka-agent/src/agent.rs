//! Per-turn agent loop: streams provider output, dispatches tool calls, and persists the resulting
//! messages to the session store. Compaction runs from here too, when the context ceiling is
//! crossed, when the model asks or when the user does.

// A test panics on failure by design, so the workspace's `[workspace.lints.clippy]` panic lints
// are relaxed for test builds alone.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::indexing_slicing,
        clippy::match_wildcard_for_single_variants,
        clippy::significant_drop_tightening,
        clippy::redundant_clone,
        clippy::unused_async
    )
)]

use std::{collections::HashMap, sync::Arc};

use meka_base::{
    conversation::{
        ContentBlock, Conversation, Message, Role, Stop, StopReason, ToolResultContent,
    },
    error::{MekaError, Result},
    image::ImageSource,
    ports::{EngineEvent, PermissionOutcome, PermissionRequest, PromptedCall},
    skills::SkillCache,
};
use meka_provider::{CompletionRequest, Provider, ResolvedProfile, StreamEvent, ToolDefinition};
use meka_store::{Store, memory::MemoryStore};
use meka_tools::ToolRegistry;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod arrivals;
mod compaction;
mod dispatch;
mod fallback;
mod journal;
mod ledger;
pub mod prompt;
mod recovery;
mod runs;
mod turn;

use meka_tools::session::{AgentOptions, SessionCells};

pub use self::{
    arrivals::{Arrivals, Arrived},
    journal::{Journal, NewSessionRow, StoreJournal},
    ledger::{TurnLedger, TurnSettlement},
    runs::{NoRuns, Run, Runs},
    turn::*,
};
use self::{compaction::*, recovery::*};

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
/// a switch keeps the conversation, the session lock and the ports it was built with. `/profile`,
/// `PATCH /v1/sessions/{id}` and ACP's `session/set_config_option` all land there.
pub struct Agent {
    /// The live state of the session this agent drives, shared by handle with every tool and with
    /// the host: permission, working directory, the published profile, the gauges, the ports. The
    /// agent reads and writes through the cells rather than copies of them, so a change made
    /// anywhere reaches everywhere.
    cells: SessionCells,
    /// What the shell holds for `cells.network`, which its backend may narrow; fixed with the
    /// cells, since neither the setting nor the backend changes within a session.
    shell_network: meka_base::config::Network,
    /// Whether the shell's reads follow the read boundary on this backend.
    shell_confines_reads: bool,
    /// Whether this is the session's own agent or a worker spawned from it.
    role: AgentRole,
    /// The MCP manager, held weakly like the materials hold it; `None` where the process has none.
    /// A worker never consults it: see [`Self::mcp_manager`].
    mcp_manager: Option<std::sync::Weak<meka_mcp::McpClientManager>>,
    tool_registry: ToolRegistry,
    /// What keeps the registry following the MCP manager's tool changes, held for as long as this
    /// agent lives, since the manager holds it only weakly. `None` for a worker, whose registry
    /// takes the tools once at its spawn, and where the process has no manager.
    mcp_subscription: Option<meka_tools::mcp_adapter::McpSubscription>,
    store: Store,
    /// Where every write to the session's rows goes ([`AgentPorts::journal`]).
    journal: Arc<dyn Journal>,
    /// What tells a running turn what has arrived for its session ([`AgentPorts::arrivals`]).
    arrivals: Arc<dyn Arrivals>,
    /// Who holds the slots of this session's detached calls and owns each run once it starts
    /// ([`AgentPorts::runs`]).
    runs: Arc<dyn Runs>,
    options: AgentOptions,
    /// Last checklist state told through `Events`, so a `checklist_*` call that changes nothing
    /// doesn't re-render the list. Private to this `Agent`; sub-agents route through `Agent::new`
    /// and so get their own.
    last_rendered_checklist: tokio::sync::RwLock<Option<meka_base::checklist::ChecklistState>>,
    /// The tool/skill/MCP picture the model was last shown. `None` means "tell it everything": a
    /// fresh or rewound conversation. Compaction publishes the snapshot restored into its saved
    /// summary, so the continuing loop has that picture already.
    last_rendered_world: tokio::sync::RwLock<Option<crate::prompt::WorldSnapshot>>,
    /// The turn this agent is running, for as long as it runs it, a compaction run between turns
    /// included, since that is a turn of its own. Every row the agent writes names it; the store
    /// is told rather than left to find an open turn, which a dead process can leave behind.
    current_turn: std::sync::Mutex<Option<uuid::Uuid>>,
    /// The ledger of the turn [`Self::current_turn`] names, while it runs: where the doors that
    /// take `&self` record what the turn spends and claims, its compactions' spend included, for
    /// the turn's row. Never shared with a sub-agent, whose turns are rows of its own session.
    ledger: std::sync::Mutex<Option<crate::ledger::TurnLedger>>,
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
        Arc<tokio::sync::RwLock<std::collections::HashMap<String, meka_tools::SpillHint>>>,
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
    pending_redactions: Arc<std::sync::Mutex<Vec<meka_base::image::RedactedImage>>>,
    /// Images a request budget redacted that the user has been told of and the conversation has
    /// not recorded yet. A round that fails after its report is sent again and reports them
    /// again, which is neither counted nor shown twice. Emptied when the redaction is recorded and
    /// when a turn starts.
    redactions_told: Arc<std::sync::Mutex<Vec<meka_base::image::RedactedImage>>>,
    /// Ceiling on this session's concurrent background tasks, from `[background] max_tasks`. Zero
    /// when the feature is off, which is also what refuses a call that somehow arrives anyway.
    background_max_tasks: usize,
    /// Counters surfaced by `/status`, written by this agent alone: a provider is cached per
    /// profile and cannot tell whose session a request was, so it reports an image redaction on
    /// its notice and [`Self::forward_notice`] counts it here.
    session_stats: Arc<meka_base::stats::SessionStats>,
    /// Where this conversation's most recent provider request id waits for the next request to
    /// name it. Per-`Agent`, so a sub-agent reports its own last response rather than its
    /// spawner's. Read and written only by the Claude subscription provider, which is the one
    /// backend that puts it on the wire (`cc_prev_req`); every other backend leaves it empty.
    previous_request: meka_provider::PreviousRequestSlot,
    /// The message id twin of [`Self::previous_request`], read for
    /// `diagnostics.previous_message_id`.
    previous_message: meka_provider::PreviousMessageSlot,
    /// What set the last compaction going, waiting for the conversation's next request to report
    /// it in the context-compacted headers, which is when Claude Code clears its own flag. Set by
    /// the root agent alone, since Claude Code stamps it on the main thread and nowhere else.
    context_compacted: std::sync::Mutex<Option<meka_provider::CompactionKind>>,
    /// The main thread's last response and the one before its last compaction, which the root
    /// agent's turns hand their requests and the Claude drivers record into as responses arrive.
    main_thread: meka_provider::MainThreadResponses,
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
    providers: Arc<meka_provider::ProviderRegistry>,
    /// The profiles this turn has already sent its request to, so a turn asks each profile in its
    /// chain at most once; forgotten when the turn's routing ends. See `fallback`.
    profiles_tried: std::sync::Mutex<Vec<String>>,
}

/// Where a rewind of a resident conversation cuts: so many turns back from the end, as the
/// screen's `/rewind` counts, or so many messages, as `POST /rewind` places the cut before a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindCut {
    Turns(usize),
    Messages(usize),
}

/// What a worker descends from: the prompt its spawning call answered, so its requests bill to
/// it, its spawner's agent id when the spawner is itself a worker, and the session at the root of
/// its family, which its requests name as the conversation they belong to. The prompt id alone of
/// the spawning turn's attribution: Claude Code stamps neither an origin nor a position on a
/// sub-agent's messages, so a sub-agent's requests report neither.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkerLineage {
    pub prompt_id: Option<uuid::Uuid>,
    pub parent_agent_id: Option<String>,
    pub root_session_id: Option<uuid::Uuid>,
}

/// Whether an agent is the session's own or a worker spawned from it, and everything that follows
/// from that in one place: whose prompt its requests bill to, whether it persists the shared
/// statistics onto its row, whether it consults the MCP manager, and whether it may detach work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentRole {
    Root,
    Worker(WorkerLineage),
}

/// What an agent is built with of the session that owns it, as its builder chooses: where it writes
/// the session's rows, what tells its turns what has arrived, and who runs its detached calls.
pub struct AgentPorts {
    /// Where every write to the session's rows goes.
    pub journal: Arc<dyn Journal>,
    /// What tells a running turn what has arrived for its session.
    pub arrivals: Arc<dyn Arrivals>,
    /// Who holds the slots of the session's detached calls and owns each run once it starts.
    pub runs: Arc<dyn Runs>,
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
    pub fn new(
        materials: &meka_tools::session::SessionMaterials,
        cells: SessionCells,
        tool_registry: ToolRegistry,
        options: AgentOptions,
        role: AgentRole,
        ports: AgentPorts,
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
            meka_base::sandbox::held_network(&materials.core.sandbox_capability, cells.network);
        let shell_confines_reads =
            meka_base::sandbox::shell_confines_reads(&materials.core.sandbox_capability);
        let AgentPorts {
            journal,
            arrivals,
            runs,
        } = ports;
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
            journal,
            arrivals,
            runs,
            last_rendered_checklist: tokio::sync::RwLock::new(None),
            last_rendered_world: tokio::sync::RwLock::new(None),
            current_turn: std::sync::Mutex::new(None),
            ledger: std::sync::Mutex::new(None),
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
            redactions_told: Arc::new(std::sync::Mutex::new(Vec::new())),
            background_max_tasks,
            session_stats: Arc::clone(&materials.session_stats),
            // Fresh per agent: it describes one conversation, and a worker's requests are not its
            // spawner's.
            previous_request: meka_provider::PreviousRequestSlot::default(),
            previous_message: meka_provider::PreviousMessageSlot::default(),
            context_compacted: std::sync::Mutex::new(None),
            main_thread: meka_provider::MainThreadResponses::default(),
            last_accepted_len: std::sync::atomic::AtomicUsize::new(LAST_ACCEPTED_UNKNOWN),
            served_by: std::sync::Mutex::new(None),
            providers: Arc::clone(&materials.providers),
            profiles_tried: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The cells this agent drives, for a host that reads them without going through a turn.
    pub fn cells(&self) -> &SessionCells {
        &self.cells
    }

    /// Keep the registry following the MCP manager for as long as this agent lives.
    pub fn hold_mcp_subscription(
        &mut self,
        subscription: meka_tools::mcp_adapter::McpSubscription,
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
        let known = meka_base::sync::lock(&self.served_by).clone();
        let last = match known {
            Some(last) => last,
            None => self.recorded_server().await?,
        };
        (last.differs_from(&self.own_server())
            && self.providers.require_profile(&last.profile).is_ok())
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
            *meka_base::sync::lock(&self.served_by) = Some(self.own_server());
        }
    }

    /// The session this agent is on, or `None` before its first turn has created one.
    pub fn session_id(&self) -> Option<Uuid> {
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
    fn mcp_manager(&self) -> Option<Arc<meka_mcp::McpClientManager>> {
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
    pub fn set_provider(&self, resolved: ResolvedProfile) {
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

    /// Point the occupancy gauge at a cell a test can read, the way a host's gauge does through
    /// [`meka_tools::session::SessionCells`].
    #[cfg(test)]
    pub(crate) fn set_context_tokens_for_test(&mut self, cell: Arc<std::sync::atomic::AtomicU64>) {
        self.cells.context_tokens = cell;
    }

    /// Move the window without a whole profile switch, for the tests that drive the auto-compaction
    /// guards. Goes through the published cell rather than poking an atomic, so the profile a test
    /// leaves behind is one the agent could actually be in.
    #[cfg(any(test, feature = "testing"))]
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
        (window > 0).then(|| {
            meka_tools::session::context_ceiling(window, self.options.context_ceiling_percent)
        })
    }

    /// Publish what is in context now: to the cell the gauges read, to the session's `Events` as a
    /// measurement, and to the session row, so a resume seeds its gauge from this measurement
    /// rather than an estimate. The write is best-effort: the gauge is what decides, and a row that
    /// missed a write reads one measurement stale, which the next turn corrects.
    pub(crate) async fn record_context_tokens(&self, total: u64) {
        self.cells.record_context_tokens(total);
        self.cells
            .events
            .emit(EngineEvent::ContextMeasured {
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
    pub fn user_instructions_count(&self) -> usize {
        self.options.user_instructions_count
    }

    /// What this agent runs on, for a host that has to report it.
    ///
    /// The session's own profile, which is not the process default once a resume or a switch has
    /// happened, or the fallback serving this turn in its place; the only thing a status display
    /// may read if it is to agree with the turn.
    pub fn profile(&self) -> String {
        self.cells.profile.current().profile
    }

    /// The project this agent's session is on, or `None`: the memory tier its writes land in and
    /// the tiers it sees. Read per use rather than held, as the provider is, so a move is one
    /// store into the cell.
    pub fn project(&self) -> Option<String> {
        self.cells.project.get()
    }

    /// Move this agent's session onto another project, or off one, mid-conversation.
    ///
    /// Every surface that offers the move lands here: `/project`, `PATCH /v1/sessions/{id}` and
    /// ACP's `session/set_config_option`. The row is the caller's to write, through the session's
    /// own change of its settings; the next turn's context restates the memory
    /// section for the new view.
    pub fn set_project(&self, project: Option<String>) {
        self.cells.project.set(project);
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
    /// `cells` carries the worker's ports as its builder chose them: the runtime's tree gives a
    /// worker a sink of its own, which tells its parent's events what a parent is shown, and an
    /// asker that puts its questions to its root, naming it, and serves it its root's files.
    ///
    /// `ports` are the worker's session's as its builder chose them: the runtime's tree hands the
    /// worker's own sink as its journal, its session's arrivals, and [`NoRuns`], since a worker
    /// detaches nothing.
    ///
    /// Doesn't call `set_mcp_manager`. MCP tool dispatch from the sub-agent's registry works
    /// without an attached manager because the adapters delegate through `Arc<ServerEntry>`
    /// directly, and the paths that do need the manager (`tool_load`, the unknown-tool
    /// explanation) reach it through the registry, which
    /// [`meka_tools::mcp_adapter::install_on_worker_registry`] wires up.
    pub fn new_subagent(
        materials: &meka_tools::session::SessionMaterials,
        // The worker's own cells. Its profile is a detached cell seeded from its binding: what the
        // parent runs on *now*, or the profile its spawn call named. It inherits the window with
        // the provider rather than from `parent_options`, which is a clone frozen when the session
        // was assembled and cannot hear about a switch.
        cells: meka_tools::session::SessionCells,
        tool_registry: ToolRegistry,
        parent_options: &AgentOptions,
        sub_system_prompt: String,
        lineage: WorkerLineage,
        ports: AgentPorts,
    ) -> Self {
        let options = AgentOptions {
            sandboxed_shell: parent_options.sandboxed_shell,
            one_shot: parent_options.one_shot,
            // A sub-agent has no `[Scheduled]` section: the schedules belong to the parent's
            // session, and `new_subagent` gives it a session of its own.
            gate_tools: None,
            // Deliberately not inherited. Instructions are installation-wide and describe the root
            // agent; a worker handed a task by another agent is not that agent. What builds the
            // worker writes its system prompt (`build_subagent_system_prompt`), and skills are the
            // reusable worker-instruction unit.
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
            ports,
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
    pub(crate) fn worker_identity(&self) -> Option<meka_provider::WorkerIdentity> {
        let AgentRole::Worker(lineage) = &self.role else {
            return None;
        };
        let session_id = self.cells.session_id.get()?;
        Some(meka_provider::WorkerIdentity {
            agent_id: meka_provider::WorkerIdentity::agent_id_for(session_id),
            parent_agent_id: lineage.parent_agent_id.clone(),
        })
    }

    /// Whether this agent detaches tool calls and carries their outcomes: the registry's switch,
    /// which is also what offers `background` to the model. Off for a worker and for every host
    /// that never enabled it.
    pub fn background_enabled(&self) -> bool {
        self.tool_registry.background_enabled()
    }

    /// Snapshot of the per-session counters used by `/status`. Called from the screen on demand.
    pub fn session_stats_snapshot(&self) -> meka_base::stats::SessionStatsSnapshot {
        self.session_stats.snapshot()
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
    /// `GET /v1/sessions/{id}/context` deliberately does *not* route through here: it is answered
    /// with the gauge the session's task shows, read off the same cells, so it can answer during a
    /// turn. The two agree because they read the same cells, not because they share this function,
    /// so a change here has to be mirrored there.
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
    pub fn resolved_effort(&self) -> Option<String> {
        self.provider().resolved_effort()
    }

    /// What the store holds of session `session_id`, as a resume runs on it, with the repair the
    /// read made written through the journal: the read of an agent that holds the session, so its
    /// sink is told the row as it is told every other.
    pub async fn load_conversation(
        &self,
        session_id: Uuid,
    ) -> Result<meka_base::conversation::Conversation> {
        let loaded = self.store.load_conversation(session_id).await?;
        if let Some(repair) = &loaded.repair {
            self.save_load_repair(session_id, repair).await?;
        }
        Ok(loaded.conversation)
    }

    /// Write `repair`, the repair a read of session `session_id`'s stored conversation made
    /// ([`meka_store::LoadedConversation::repair`]), through the journal, naming no turn: for an
    /// opening, which reads ahead of the steps that can refuse it and writes once none can. A
    /// failed write leaves the store behind memory, which the next turn's start puts right.
    pub async fn save_load_repair(
        &self,
        session_id: Uuid,
        repair: &meka_base::conversation::Event,
    ) -> Result<()> {
        self.note_save(
            self.journal
                .save_event(session_id, repair, &[], &[], None)
                .await,
        )
        .map(drop)
    }

    /// Replace `conversation` with what the store holds of session `session_id` when the two views
    /// hold different numbers of messages, ahead of anything counted on one view and applied to the
    /// other, as a rewind, a repair and a redaction are: a count taken on either would cut the
    /// other in the wrong place. A view that differs only in what a message says (a repair or
    /// redaction whose save failed) cuts both in one place, and is left as it is. The store's is
    /// what a resume would load, so it is the one both keep, and what it lacks is lost here as it
    /// would be there. Whether it replaced anything.
    pub async fn match_the_store(
        &self,
        session_id: Uuid,
        conversation: &mut meka_base::conversation::Conversation,
    ) -> Result<bool> {
        let stored = self.store.load_view_events(session_id).await?;
        let stored_len = meka_base::conversation::Conversation::from_events(stored).len();
        if stored_len == conversation.len() {
            self.store_behind
                .store(false, std::sync::atomic::Ordering::Relaxed);
            return Ok(false);
        }
        let stored = self.load_conversation(session_id).await?;
        let unchanged = stored
            .as_slice()
            .iter()
            .zip(conversation.as_slice())
            .take_while(|(stored, held)| stored == held)
            .count();
        {
            let mut from = meka_base::sync::lock(&self.unaccepted_from);
            *from = Some(from.map_or(unchanged, |earlier| earlier.min(unchanged)));
        }
        tracing::warn!(
            "session {session_id}: a save failed, so the conversation goes on from the {stored} \
             message(s) the store holds rather than the {held} in memory",
            stored = stored.len(),
            held = conversation.len(),
        );
        self.cells
            .events
            .emit(EngineEvent::Notice(meka_base::ports::Notice::warn(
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
    /// matched the store, and nothing otherwise: for the doors that would otherwise read the store
    /// on every pass, a turn's start and a compaction.
    pub(crate) async fn match_the_store_after_a_failed_save(
        &self,
        session_id: Uuid,
        conversation: &mut meka_base::conversation::Conversation,
    ) -> Result<bool> {
        if !self.store_behind.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(false);
        }
        self.match_the_store(session_id, conversation).await
    }

    /// Rewind the resident `conversation` of session `session_id` by `cut`, in memory and in the
    /// store alike: matched to the store first, so the cut lands in one place on both, then saved,
    /// and put back if the save fails, as a rewind left in memory alone would be undone by the
    /// next resume. The one rewind of a conversation an agent holds, for every host. Answers the
    /// rewind it saved, `None` when the conversation held nothing to cut there.
    pub async fn rewind_resident(
        &self,
        session_id: Uuid,
        conversation: &mut meka_base::conversation::Conversation,
        cut: RewindCut,
    ) -> Result<Option<meka_base::conversation::Event>> {
        self.match_the_store(session_id, conversation).await?;
        let rewound = match cut {
            RewindCut::Turns(turns) => conversation.rewind(turns),
            RewindCut::Messages(count) => conversation.rewind_messages(count),
        };
        let Some(event) = rewound else {
            return Ok(None);
        };
        if let Err(error) = self.journal.save_rewind(session_id, &event).await {
            conversation.pop_repair();
            return Err(error);
        }
        self.reset_conversation_markers(conversation).await;
        Ok(Some(event))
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
    pub async fn reset_conversation_markers(
        &self,
        conversation: &meka_base::conversation::Conversation,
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
            *meka_base::sync::lock(&self.previous_message) = None;
            *meka_base::sync::lock(&self.previous_request) = None;
        }
        // What served the conversation is read back from its replies when next asked: the rewrite
        // may have taken the one last accepted here.
        *meka_base::sync::lock(&self.served_by) = None;
        *self.last_rendered_world.write().await = None;
        *meka_base::sync::lock(&self.context_compacted) = None;
        *meka_base::sync::lock(&self.main_thread.before_compaction) = None;
        self.note_tools_called(messages);
        self.tool_registry.clear_read_tracker().await;
        meka_base::sync::lock(&self.schema_advisories_sent).clear();
        self.record_context_tokens(self.cells.estimate_context_tokens(messages))
            .await;
    }

    /// Keep the accepted-prefix marker within a view of `len` messages whose tail was taken back,
    /// as a withdrawn prompt is. Left past the end, it reads the next turn's own additions as
    /// accepted, and a rejection of them degrades nothing.
    pub(crate) fn keep_accepted_within(&self, len: usize) {
        let accepted = self
            .last_accepted_len
            .load(std::sync::atomic::Ordering::Relaxed);
        if accepted != LAST_ACCEPTED_UNKNOWN && accepted > len {
            self.last_accepted_len
                .store(len, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Replace the checklist cell with what `conversation` records, and announce the list when
    /// that changed what was last shown: a rewind that dropped the turn an item was added in has
    /// dropped the item, and a resumed session is owed the list it was left with. Called wherever
    /// the conversation and the cell can disagree: when a persisted session becomes resident, at
    /// the start of every turn, and after every rewrite of the log. The dispatcher announces the
    /// changes the tools make through the same marker, so neither door announces twice.
    pub async fn hydrate_checklist(&self, conversation: &meka_base::conversation::Conversation) {
        let state = meka_tools::checklist::replay_checklist(conversation);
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
                .events
                .emit(EngineEvent::ChecklistUpdated { items: state.items })
                .await;
        }
    }

    /// The compaction the next request is the first to follow, if any; see
    /// [`Self::context_compacted`].
    pub(crate) fn take_context_compacted(&self) -> Option<meka_provider::CompactionKind> {
        meka_base::sync::lock(&self.context_compacted).take()
    }

    /// The main thread's records, for a turn's requests to carry; `None` on a worker, whose
    /// responses are never the main thread's.
    pub(crate) fn main_thread(&self) -> Option<meka_provider::MainThreadResponses> {
        self.role.is_root().then(|| self.main_thread.clone())
    }

    /// What a compaction about to rewrite the conversation arms: the response the main thread
    /// received since the last one, else what the last one armed and no response has answered
    /// yet. Taken, so a compaction straight after names the same response. `None` on a worker.
    pub(crate) fn take_response_before_compaction(&self) -> Option<meka_provider::MainResponse> {
        if !self.role.is_root() {
            return None;
        }
        meka_base::sync::lock(&self.main_thread.last)
            .take()
            .or_else(|| meka_base::sync::lock(&self.main_thread.before_compaction).take())
    }

    /// Arm what [`Self::take_response_before_compaction`] took, once the compaction is done.
    pub(crate) fn arm_response_before_compaction(
        &self,
        response: Option<meka_provider::MainResponse>,
    ) {
        *meka_base::sync::lock(&self.main_thread.before_compaction) = response;
    }

    /// Record the tool `name` among those the session called, when the call reaches a tool: one
    /// dispatch finds ([`ToolRegistry::find`]), as Claude Code records a call once its tool is
    /// found. A name no tool answers to was never called, whatever the model asked for, and
    /// neither was one whose name the wire rejects. The one rule for both doors, a call about
    /// to go through its admission and a conversation read back.
    pub(crate) fn note_tool_called(&self, name: &str) {
        if !matches!(
            self.tool_registry.find(name),
            meka_tools::Found::Active(_) | meka_tools::Found::Deferred(_)
        ) {
            return;
        }
        self.session_stats
            .record_tools_used([meka_base::stats::ToolUsed {
                name: name.to_string(),
                mcp: meka_tools::server_of_tool(name).is_some(),
            }]);
    }

    /// Record the tools `messages` call among the session's, in order, by
    /// [`Self::note_tool_called`]'s rule: a conversation as it is read, as Claude Code reads its
    /// transcript on a resume, so a session whose calls were never saved names them still. A call
    /// that stands for another counts as the tool it reached, which is the one the door noted,
    /// whether it ran there or was refused for a step it skipped.
    pub(crate) fn note_tools_called<'a>(
        &self,
        messages: impl IntoIterator<Item = &'a meka_base::conversation::Message>,
    ) {
        // Each name is looked up once, since a conversation calls few tools many times.
        let mut noted = std::collections::HashSet::new();
        for message in messages {
            for block in &message.content {
                if let meka_base::conversation::ContentBlock::ToolUse { name, input, .. } = block {
                    let name = self
                        .tool_registry
                        .call_stood_for(name, input)
                        .map_or(name.as_str(), |named| named.name);
                    if noted.insert(name) {
                        self.note_tool_called(name);
                    }
                }
            }
        }
    }

    /// The registry this agent dispatches through. Exposed so a host that attached it to the MCP
    /// manager can detach it again on the way out.
    pub fn tool_registry(&self) -> &ToolRegistry {
        &self.tool_registry
    }

    /// Background detachment for a test that built its registry by hand.
    #[cfg(any(test, feature = "testing"))]
    pub fn enable_background_for_test(&mut self, max_tasks: usize) {
        self.tool_registry.enable_background_for_test();
        self.background_max_tasks = max_tasks;
    }

    /// The shared registry of background tasks, for a test that counts, reserves, waits for or
    /// stops its tasks directly.
    #[cfg(test)]
    pub(crate) fn background_tasks(&self) -> meka_tools::background::BackgroundTasks {
        self.cells.background_tasks.clone()
    }
}

/// Helpers the agent's tests share with the screen's, which replay what a turn drew.
#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use meka_base::{conversation::InboxClass, permission::SharedPermission};
    #[cfg(test)]
    use meka_provider::mock::MockProvider;
    use meka_provider::{PublishedProfile, mock::MockEvent};
    use meka_store::inbox::NewInboxItem;

    use super::*;

    #[cfg(test)]
    pub(crate) async fn agent_for_test(provider: Arc<dyn Provider>) -> (Agent, Store) {
        agent_with_registry_for_test(provider, meka_tools::ToolRegistry::for_test(Vec::new())).await
    }

    /// A harness that can reach the emergency-compaction arm.
    ///
    /// The default one cannot: it sets `auto_compact: false` and a zero window, and the guard
    /// requires both, so a test driving `FailContextOverflow` through `agent_for_test` proves only
    /// that the guard short-circuits.
    #[cfg(test)]
    pub(crate) async fn agent_that_compacts_for_test(
        provider: Arc<dyn Provider>,
    ) -> (Agent, Store) {
        let (mut agent, store) =
            agent_with_registry_for_test(provider, meka_tools::ToolRegistry::for_test(Vec::new()))
                .await;
        agent.options.auto_compact = true;
        agent.set_context_window_for_test(200_000);
        (agent, store)
    }

    #[cfg(test)]
    pub(crate) async fn agent_with_registry_for_test(
        provider: Arc<dyn Provider>,
        registry: meka_tools::ToolRegistry,
    ) -> (Agent, Store) {
        let store = Store::for_test().await;
        let agent = build_test_agent(provider, registry, &store);
        (agent, store)
    }

    /// The agent every test harness here builds, separated so one can hand it a different store.
    pub fn build_test_agent(
        provider: Arc<dyn Provider>,
        registry: meka_tools::ToolRegistry,
        store: &Store,
    ) -> Agent {
        build_test_agent_on(
            meka_tools::session::SessionMaterials::for_test(store.clone()),
            ResolvedProfile {
                provider,
                profile: "test-profile".to_string(),
                context_window: 0,
                vision: true,
                max_output_tokens: None,
            },
            Arc::new(meka_base::ports::Unattended),
            Arc::new(meka_base::ports::Unattended),
            registry,
        )
    }

    /// [`build_test_agent`] over the materials, the profile, the events and the asks a test
    /// chooses, its files the disk's: the one constructor behind every harness, so a test on
    /// another registry builds the same agent.
    pub fn build_test_agent_on(
        materials: meka_tools::session::SessionMaterials,
        resolved: ResolvedProfile,
        events: Arc<dyn meka_base::ports::Events>,
        asks: Arc<dyn meka_base::ports::Asks>,
        registry: meka_tools::ToolRegistry,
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
        let cells = meka_tools::session::SessionCells::new(
            SharedPermission::new(
                meka_base::permission::Permission::Read,
                meka_base::permission::EnabledPermissions::ALL,
            ),
            meka_base::workspace::SharedCwd::new(std::env::temp_dir()),
            meka_base::workspace::SharedRoots::default(),
            PublishedProfile::detached(&resolved),
            events,
            asks,
            Arc::new(meka_base::ports::Unattended),
            &meka_base::paths::Directories::new(None, None),
        );
        let ports = AgentPorts::for_test(&materials.store, &cells);
        Agent::new(
            &meka_tools::session::SessionMaterials {
                skills: meka_base::skills::SkillCache::disabled(),
                memories: meka_store::memory::MemoryStore::disabled(),
                ..materials
            },
            cells,
            registry,
            options,
            AgentRole::Root,
            ports,
        )
    }

    impl AgentPorts {
        /// The ports of a session no runtime owns, for a test's agent: each write straight onto
        /// `store`, the arrivals read from it by the turn itself, and the detached calls run in the
        /// registry of background tasks `cells` hold.
        pub fn for_test(store: &Store, cells: &SessionCells) -> Self {
            Self {
                journal: Arc::new(StoreJournal::new(store.clone())),
                arrivals: Arc::new(arrivals::StoreArrivals::new(store.clone())),
                runs: Arc::new(runs::RegisteredRuns::of(cells)),
            }
        }
    }

    impl Agent {
        /// This agent, writing its session's rows through `journal`, for a test above that watches
        /// or breaks the writes.
        pub fn with_journal_for_test(mut self, journal: Arc<dyn Journal>) -> Self {
            self.journal = journal;
            self
        }

        /// This agent, asking `arrivals` what has arrived while its turns run, for a test above
        /// that tells its turns.
        pub fn with_arrivals_for_test(mut self, arrivals: Arc<dyn Arrivals>) -> Self {
            self.arrivals = arrivals;
            self
        }

        /// This agent, handing its detached calls to `runs`, for a test above that owns their runs.
        pub fn with_runs_for_test(mut self, runs: Arc<dyn Runs>) -> Self {
            self.runs = runs;
            self
        }

        /// Tell this agent's events to `events`, put its questions to `asks` and serve its files
        /// from `files`, for a test above that watches them.
        pub fn set_ports_for_test(
            &mut self,
            events: Arc<dyn meka_base::ports::Events>,
            asks: Arc<dyn meka_base::ports::Asks>,
            files: Arc<dyn meka_base::ports::Files>,
        ) {
            self.cells.events = events;
            self.cells.asks = asks;
            self.cells.files = files;
        }

        /// Judge this agent's calls by `permission`, its level and the levels it may be set to,
        /// for a test above whose installation enables fewer than every level.
        pub fn set_permission_for_test(&mut self, permission: SharedPermission) {
            self.cells.permission = permission;
        }

        /// This agent compacting on its own, on a window of 200,000 tokens, as
        /// [`agent_that_compacts_for_test`]'s does, for a test above that built it on a store of
        /// its own.
        pub fn compacting_for_test(mut self) -> Self {
            self.options.auto_compact = true;
            self.set_context_window_for_test(200_000);
            self
        }

        /// This agent asking its provider for whole replies rather than streams, so it tells of a
        /// reply's calls only as it runs them, for a test above.
        pub fn blocking_for_test(mut self) -> Self {
            self.options.streaming = false;
            self
        }

        /// This agent waiting up to `grace` for MCP servers still connecting, for a test above.
        pub fn with_mcp_grace_for_test(mut self, grace: std::time::Duration) -> Self {
            self.options.mcp_grace = grace;
            self
        }
    }

    /// A tool that enqueues an inbox item for its own session while it runs: the one way to land
    /// an item between a round's request and its results without a timer.
    pub struct EnqueueWhileRunning {
        pub store: Store,
        pub class: InboxClass,
        pub body: &'static str,
    }

    #[async_trait::async_trait]
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    impl meka_tools::Tool for EnqueueWhileRunning {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "enqueue_while_running".to_string(),
                description: "test".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            context: meka_tools::ToolContext,
        ) -> Result<meka_tools::ToolOutput> {
            let session_id = context.session_id.expect("a tool runs inside a session");
            self.store
                .inbox_store()
                .enqueue(NewInboxItem::from_parts(
                    session_id,
                    self.class,
                    Some("test".to_string()),
                    self.body,
                )?)
                .await?;
            Ok(meka_tools::ToolOutput::text("ran".to_string(), false))
        }
    }

    /// Enqueue an item for `session_id` after `delay`, from a task of its own, while a turn runs.
    #[cfg(test)]
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub(crate) fn enqueue_later(
        store: &Store,
        session_id: uuid::Uuid,
        class: InboxClass,
        body: &'static str,
        delay: std::time::Duration,
    ) -> tokio::task::JoinHandle<uuid::Uuid> {
        let inbox = store.inbox_store();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            inbox
                .enqueue(
                    NewInboxItem::from_parts(session_id, class, Some("test".to_string()), body)
                        .expect("item"),
                )
                .await
                .expect("enqueue")
                .id
        })
    }

    /// An agent on `rounds` with a session of its own, so an item can be enqueued for it before
    /// the turn opens.
    #[cfg(test)]
    pub(crate) async fn agent_with_session(
        rounds: Vec<Vec<MockEvent>>,
    ) -> (
        Agent,
        Arc<MockProvider>,
        Store,
        uuid::Uuid,
        Arc<meka_base::ports::testing::Recorder>,
    ) {
        agent_with_session_over(MockProvider::from_rounds(rounds)).await
    }

    /// [`agent_with_session`] on `provider`.
    #[cfg(test)]
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub(crate) async fn agent_with_session_over(
        provider: MockProvider,
    ) -> (
        Agent,
        Arc<MockProvider>,
        Store,
        uuid::Uuid,
        Arc<meka_base::ports::testing::Recorder>,
    ) {
        let provider = Arc::new(provider);
        let (mut agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
        let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
        agent.cells.record_for_test(&recorder);
        let session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("create session");
        agent.cells().session_id.set(session_id);
        (agent, provider, store, session_id, recorder)
    }

    #[cfg(test)]
    pub(crate) fn a_stalled_answer(first: &str, rest: &str) -> Vec<MockEvent> {
        vec![
            MockEvent::Text {
                text: first.to_string(),
            },
            MockEvent::Sleep { ms: 5000 },
            MockEvent::Text {
                text: rest.to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::EndTurn,
            },
        ]
    }

    /// A tool that blocks until canceled, standing in for a long build.
    #[cfg(test)]
    pub(crate) struct SlowFixture;

    #[cfg(test)]
    #[async_trait::async_trait]
    impl meka_tools::Tool for SlowFixture {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "shell_execute".to_string(),
                description: "Run a shell command.".to_string(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "The command"}
                    },
                    "required": ["command"]
                }),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            context: meka_tools::ToolContext,
        ) -> Result<meka_tools::ToolOutput> {
            let cancellation = context.cancellation.clone();
            cancellation.cancelled().await;
            Err(MekaError::Interrupted)
        }
    }

    /// A tool that returns once its gate opens, for a task that must end while a later round runs.
    #[cfg(test)]
    pub(crate) struct GatedFixture(pub Arc<tokio::sync::Notify>);

    #[cfg(test)]
    #[async_trait::async_trait]
    impl meka_tools::Tool for GatedFixture {
        fn definition(&self) -> ToolDefinition {
            SlowFixture.definition()
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> Result<meka_tools::ToolOutput> {
            self.0.notified().await;
            Ok(meka_tools::ToolOutput::text("42 passed".to_string(), false))
        }
    }

    /// A tool that opens the gate and returns once the task's row is terminal and undelivered:
    /// the row is written after the tool behind the gate returns, and the boundary reads the row.
    #[cfg(test)]
    pub(crate) struct AwaitFinished {
        pub(crate) gate: Arc<tokio::sync::Notify>,
        pub(crate) store: Store,
    }

    #[cfg(test)]
    #[async_trait::async_trait]
    #[allow(
        clippy::expect_used,
        clippy::panic,
        reason = "a test fixture panics on failure by design"
    )]
    impl meka_tools::Tool for AwaitFinished {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "await_finished".to_string(),
                description: "wait for the task".to_string(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                ..Default::default()
            }
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            context: meka_tools::ToolContext,
        ) -> Result<meka_tools::ToolOutput> {
            let session_id = context.session_id.expect("a session");
            self.gate.notify_one();
            for _ in 0..500 {
                let ready = self
                    .store
                    .background_store()
                    .list_undelivered_background_tasks(session_id)
                    .await
                    .expect("list");
                if !ready.is_empty() {
                    return Ok(meka_tools::ToolOutput::text("waited".to_string(), false));
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("the task never finished");
        }
    }

    #[cfg(test)]
    pub(crate) fn background_round(command: &str) -> Vec<meka_provider::mock::MockEvent> {
        use meka_provider::mock::{MockEvent, MockStopReason};
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "shell_execute".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"command": command, "background": true}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]
    }

    /// The three checklist tools on `agent`, sharing its cell and its session, the way the
    /// registry wires them for a real session.
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub fn register_checklist_tools(agent: &Agent, store: &Store) {
        for tool in meka_tools::checklist::tools_for_test(
            agent.cells.checklist.clone(),
            store.clone(),
            agent.cells.site(),
        ) {
            agent
                .tool_registry
                .register_for_test(tool)
                .expect("register");
        }
    }

    pub fn checklist_call_round(id: &str, name: &str, input: serde_json::Value) -> Vec<MockEvent> {
        vec![
            MockEvent::ToolUseStart {
                id: id.to_string(),
                name: name.to_string(),
            },
            MockEvent::ToolUseEnd { input },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::ToolUse,
            },
        ]
    }

    pub fn answer_round(
        text: &str,
        stop_reason: meka_provider::mock::MockStopReason,
    ) -> Vec<MockEvent> {
        vec![
            MockEvent::Text {
                text: text.to_string(),
            },
            MockEvent::MessageEnd { stop_reason },
        ]
    }

    pub fn complete_round(id: &str, item: u64) -> Vec<MockEvent> {
        checklist_call_round(
            id,
            "checklist_edit",
            serde_json::json!({"id": item, "status": "completed"}),
        )
    }

    pub fn call(id: &str, name: &str, input: serde_json::Value) -> Vec<MockEvent> {
        vec![
            MockEvent::ToolUseStart {
                id: id.to_string(),
                name: name.to_string(),
            },
            MockEvent::ToolUseEnd { input },
        ]
    }

    pub fn tool_round(calls: Vec<Vec<MockEvent>>) -> Vec<MockEvent> {
        let mut round: Vec<MockEvent> = calls.into_iter().flatten().collect();
        round.push(MockEvent::MessageEnd {
            stop_reason: meka_provider::mock::MockStopReason::ToolUse,
        });
        round
    }
}

#[cfg(test)]
mod tests;
