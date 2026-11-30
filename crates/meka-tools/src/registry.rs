//! Which tools a session has: the registry, the built-in filter and denials, deferred loading, and
//! the builders for each kind of agent.

use meka_base::config::BuiltinToolFilter;

use super::*;
use crate::session::{CoreMaterials, SessionCells, SessionMaterials};

pub(super) type DeferredSet = Arc<std::sync::RwLock<HashSet<String>>>;

#[cfg(any(test, feature = "testing"))]
impl ToolRegistry {
    /// A registry holding `tools`, for a test that hands an agent a tool set of its own.
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub fn for_test(tools: Vec<Arc<dyn Tool>>) -> Self {
        let registry = Self::new();
        for tool in tools {
            registry
                .register(tool)
                .expect("a test's tool names are unique");
        }
        registry
    }

    /// [`Self::for_test`] under the `[tools.tool_permissions]` overrides `overrides`.
    pub fn for_test_with_overrides(
        tools: Vec<Arc<dyn Tool>>,
        overrides: HashMap<String, Permission>,
    ) -> Self {
        let mut registry = Self::for_test(tools);
        registry.permission_overrides = Arc::new(overrides);
        registry
    }

    /// [`Self::register`], for a test above adding a tool to a registry something else built.
    pub fn register_for_test(&self, tool: Arc<dyn Tool>) -> Result<()> {
        self.register(tool)
    }

    /// [`Self::enable_background`], for a test above whose agent runs calls in the background.
    pub fn enable_background_for_test(&self) {
        self.enable_background();
    }

    /// [`Self::publish_profile`], for a test above whose registry reads what its wire carries.
    pub fn publish_profile_for_test(&self, profile: &meka_provider::PublishedProfile) {
        self.publish_profile(profile);
    }

    /// [`Self::mark_deferred`], for a test above that defers a tool of its own.
    pub fn mark_deferred_for_test(&self, name: &str) {
        self.mark_deferred(name);
    }

    /// [`Self::replace_server_tools`], for a test above whose server advertises again.
    pub fn replace_server_tools_for_test(
        &self,
        server_name: &str,
        new_tools: Vec<Arc<dyn Tool>>,
        deferred: &[String],
    ) {
        self.replace_server_tools(server_name, new_tools, deferred);
    }

    /// Register a [`crate::FixtureDeferredTool`] under `name` and defer it.
    #[allow(
        clippy::expect_used,
        reason = "a test fixture panics on failure by design"
    )]
    pub fn register_deferred_fixture(&self, name: &str) {
        self.register(Arc::new(crate::FixtureDeferredTool {
            name: name.to_string(),
        }))
        .expect("fixture tool name must be unique");
        self.mark_deferred(name);
    }

    /// [`Self::build_default`] over the store, the agent's `task_cancel` and `schedule_cancel`
    /// reaching it for the session's own cells, for a test that builds the registry a session has.
    pub fn build_default_for_test(
        materials: &SessionMaterials,
        cells: &SessionCells,
        options: &crate::session::AgentOptions,
        children: Arc<dyn super::subagent::ChildSessions>,
    ) -> Result<Self> {
        Self::build_default(materials, cells, options, Ports {
            children,
            tasks: Arc::new(task_tools::StoreTasks::new(
                materials.store.clone(),
                cells.background_tasks.clone(),
            )),
            schedules: Arc::new(schedule::StoreSchedules::new(materials.store.clone())),
        })
    }

    /// An empty registry under `tool_scope`, as a sub-agent's starts.
    #[cfg(unix)]
    #[cfg(test)]
    pub(crate) fn scoped_for_test(tool_scope: ToolScope) -> Self {
        Self::new_with_filter_and_scope(BuiltinToolFilter::default(), tool_scope)
    }
}
use meka_provider::DeferredToolDelivery;
pub(crate) use meka_provider::{LOAD_TOOL_NAME, SEARCH_TOOL_NAME, is_discovery_tool};
/// Most tools one `tool_load` call will render. A batch past this is more likely a model loading a
/// whole server speculatively than a task that genuinely needs them all, and each schema is
/// unbounded in size.
pub(crate) const MAX_LOAD_TOOL_BATCH: usize = 10;
/// Most matches one `tool_search` call renders: one `tool_load` batch, so everything a search
/// turns up can be loaded in the next call.
pub(crate) const TOOL_SEARCH_MAX_RESULTS: usize = MAX_LOAD_TOOL_BATCH;
/// The tool names one `tool_load` call refers to, in order, deduplicated, and capped at
/// [`MAX_LOAD_TOOL_BATCH`].
///
/// Accepts a bare string or an array of strings: a task needing three tools off one server should
/// cost one round trip, not three. Shared with the scanners that recover the active set, so it is
/// derived from exactly the names the tool acted on, cap included. A name dropped by the cap must
/// not become active, since its schema was never rendered.
pub(crate) fn load_tool_names(input: &serde_json::Value) -> Vec<String> {
    let mut names = requested_tool_names(input);
    names.truncate(MAX_LOAD_TOOL_BATCH);
    names
}
/// Every distinct name the call asked for, before [`MAX_LOAD_TOOL_BATCH`] is applied. `tool_load`
/// compares this against [`load_tool_names`] so an over-long batch is reported rather than quietly
/// half-honored, which is the same class of silent shortfall this whole advisory machinery exists
/// to eliminate.
pub(crate) fn requested_tool_names(input: &serde_json::Value) -> Vec<String> {
    // Read from recorded calls as well as live ones, so what is not a name is dropped rather
    // than refused; a blank one is no name either.
    let mut names: Vec<String> = match input.get("name") {
        Some(serde_json::Value::String(name)) => vec![name.clone()],
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    names.retain(|name| !meka_base::text::is_blank(name));
    let mut seen = HashSet::new();
    names.retain(|name| seen.insert(name.clone()));
    names
}
/// Walk the conversation and collect the names of tools that have been loaded via successful
/// `tool_load` calls. A `tool_load` `tool_use` block counts only when paired with a non-error
/// `tool_result` whose `tool_use_id` matches; this excludes errored loads (unknown name, malformed
/// args) and orphan `tool_use` blocks awaiting their result.
///
/// A batch that resolved some names and not others returns a non-error result, so every name it
/// carried is recorded here. Harmless: a name with no registry entry matches nothing when the
/// active set is assembled (see [`ToolRegistry::active_tools`]).
///
/// Test-only, because the answer it gives is not the one production wants: a materialized slice
/// shows only the `tool_load` exchanges still standing in the current view, and a compaction or a
/// `DegradeTier::ToolExchanges` repair takes them out of it.
/// [`crate::load_tool::extract_loaded_tool_names_from_events`] reads the log instead. The
/// `#[cfg(test)]` is what stops this drifting back into a live path.
#[cfg(any(test, feature = "testing"))]
pub fn extract_loaded_tool_names(messages: &[Message]) -> HashSet<String> {
    let mut pending: HashMap<String, Vec<String>> = HashMap::new();
    let mut loaded: HashSet<String> = HashSet::new();
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::ToolUse {
                    id, name, input, ..
                } if name == LOAD_TOOL_NAME => {
                    let names = load_tool_names(input);
                    if !names.is_empty() {
                        pending.insert(id.clone(), names);
                    }
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    ..
                } => {
                    if let Some(loaded_names) = pending.remove(tool_use_id)
                        && !is_error
                    {
                        loaded.extend(loaded_names);
                    }
                }
                _ => {}
            }
        }
    }
    loaded
}
/// What a sub-agent registry may hold: `[subagents]` narrowed by the `allow_servers`,
/// `allow_tools`, `deny_servers` and `deny_tools` of the `agent_spawn` call that built it.
/// Unrestricted on the primary agent's registry, which is what makes this a sub-agent concept
/// rather than a second `[tools]` filter.
///
/// Both kinds of list only narrow, and a denial wins on overlap, the rule `[tools]` and each
/// `[[mcp.servers]]` already apply: an allow-list is exhaustive over what it names, so nothing
/// outside it appears, and inside it anything a deny names is removed too. A scope only ever
/// narrows ([`Self::narrow`]): denials accumulate and allow-lists intersect, so no depth of nesting
/// can hand a descendant something config or an ancestor took away.
#[derive(Debug, Clone, Default)]
pub struct ToolScope {
    /// The MCP servers a worker may see at all, or `None` for every configured one.
    pub(super) allowed_servers: Option<HashSet<String>>,
    /// The tools a worker may see, built-ins and namespaced MCP tools in one namespace, or `None`
    /// for every one its registry would otherwise hold.
    pub(super) allowed_tools: Option<HashSet<String>>,
    pub(super) denied_servers: HashSet<String>,
    pub(super) denied_tools: HashSet<String>,
}
impl ToolScope {
    /// A scope that denies `servers` and `tools` and allows everything else.
    pub fn new(
        servers: impl IntoIterator<Item = String>,
        tools: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            allowed_servers: None,
            allowed_tools: None,
            denied_servers: servers.into_iter().collect(),
            denied_tools: tools.into_iter().collect(),
        }
    }

    /// This scope with the allow-lists set: `None` leaves a side unrestricted.
    pub(crate) fn allowing(
        mut self,
        servers: Option<impl IntoIterator<Item = String>>,
        tools: Option<impl IntoIterator<Item = String>>,
    ) -> Self {
        self.allowed_servers = servers.map(|list| list.into_iter().collect());
        self.allowed_tools = tools.map(|list| list.into_iter().collect());
        self
    }

    /// Whether this scope admits everything, so a caller can skip filtering altogether.
    pub(crate) fn is_unrestricted(&self) -> bool {
        self.allowed_servers.is_none()
            && self.allowed_tools.is_none()
            && self.denied_servers.is_empty()
            && self.denied_tools.is_empty()
    }

    /// Whether a worker may see `server_name` at all: its tools, its resources and its prompts.
    pub fn admits_server(&self, server_name: &str) -> bool {
        if self.denied_servers.contains(server_name) {
            return false;
        }
        self.allowed_servers
            .as_ref()
            .is_none_or(|servers| servers.contains(server_name))
    }

    /// Whether a worker may see the tool `name`: not denied by its own registry name, within the
    /// tool allow-list when there is one, and, for a namespaced MCP tool, from a server the scope
    /// admits. The server arm is what makes `deny_servers` and `allow_servers` cover tools
    /// registered through paths that never see a server name, so the lists cannot disagree.
    pub fn admits_tool(&self, name: &str) -> bool {
        if self.denied_tools.contains(name) {
            return false;
        }
        if let Some(server) = server_of_tool(name)
            && !self.admits_server(server)
        {
            return false;
        }
        self.allowed_tools
            .as_ref()
            .is_none_or(|tools| tools.contains(name))
    }

    /// This scope narrowed by `other`: everything either denies is denied, and what both allow is
    /// allowed, an absent allow-list being everything. Used when an `agent_spawn` call narrows what
    /// config and its own ancestors already set, and again when the child's own `agent_spawn`
    /// inherits the result. Never wider than either side.
    pub(crate) fn narrow(&self, other: &Self) -> Self {
        fn intersect(
            left: &Option<HashSet<String>>,
            right: &Option<HashSet<String>>,
        ) -> Option<HashSet<String>> {
            match (left, right) {
                (Some(left), Some(right)) => Some(left.intersection(right).cloned().collect()),
                (Some(only), None) | (None, Some(only)) => Some(only.clone()),
                (None, None) => None,
            }
        }
        Self {
            allowed_servers: intersect(&self.allowed_servers, &other.allowed_servers),
            allowed_tools: intersect(&self.allowed_tools, &other.allowed_tools),
            denied_servers: self
                .denied_servers
                .union(&other.denied_servers)
                .cloned()
                .collect(),
            denied_tools: self
                .denied_tools
                .union(&other.denied_tools)
                .cloned()
                .collect(),
        }
    }

    /// Sorted, for the persisted spawn spec and for tests. `HashSet` iteration order is not stable,
    /// and a spec that round-trips differently every time is one nobody can diff.
    pub(crate) fn denied_server_list(&self) -> Vec<String> {
        sorted(&self.denied_servers)
    }

    pub(crate) fn denied_tool_list(&self) -> Vec<String> {
        sorted(&self.denied_tools)
    }

    /// The allow-lists, sorted, or `None` for a side that is unrestricted.
    pub(crate) fn allowed_server_list(&self) -> Option<Vec<String>> {
        self.allowed_servers.as_ref().map(sorted)
    }

    pub(crate) fn allowed_tool_list(&self) -> Option<Vec<String>> {
        self.allowed_tools.as_ref().map(sorted)
    }
}
fn sorted(names: &HashSet<String>) -> Vec<String> {
    let mut names: Vec<String> = names.iter().cloned().collect();
    names.sort();
    names
}
/// Which list of a [`ToolScope`] an entry came from, for a report that names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ScopeList {
    AllowedServers,
    AllowedTools,
    DeniedServers,
    DeniedTools,
}
/// The entries of `scope` that match nothing, each with the list it came from: a server name no
/// `[[mcp.servers]]` configures, and a tool name that is neither a built-in nor namespaced under
/// a configured server. One rule for the config lists and the `agent_spawn` lists, which report
/// under their own key names. An entry that matches nothing restricts nothing, and the reader gets
/// no signal either way: they asked for a narrowed worker and would get a wider one believing
/// otherwise.
///
/// Checked against configured server names rather than advertised tool names, because the config
/// pass runs at startup before any server has completed its handshake. So
/// `mcp__notion__craete_page` with `notion` configured is accepted here and never warned about:
/// nothing else checks it either (`mcp::warn_on_stale_tool_config` only inspects the per-server
/// `[[mcp.servers]]` lists, against raw un-namespaced names). Catching it would mean deferring this
/// pass until every server has connected, which is a different shape of startup. Server names,
/// which are the coarse lever and the more consequential half, are checked exactly.
pub(crate) fn stale_scope_entries(
    scope: &ToolScope,
    configured_servers: &[String],
) -> Vec<(ScopeList, String)> {
    let servers: HashSet<&str> = configured_servers.iter().map(String::as_str).collect();
    let known: HashSet<&str> = BUILTIN_TOOL_NAMES.iter().copied().collect();
    let tool_is_stale = |name: &str| {
        !known.contains(name)
            && !server_of_tool(name).is_some_and(|server| servers.contains(server))
    };
    let mut stale = Vec::new();
    for (list, names) in [
        (ScopeList::AllowedServers, scope.allowed_server_list()),
        (ScopeList::DeniedServers, Some(scope.denied_server_list())),
    ] {
        for name in names.unwrap_or_default() {
            if !servers.contains(name.as_str()) {
                stale.push((list, name));
            }
        }
    }
    for (list, names) in [
        (ScopeList::AllowedTools, scope.allowed_tool_list()),
        (ScopeList::DeniedTools, Some(scope.denied_tool_list())),
    ] {
        for name in names.unwrap_or_default() {
            if tool_is_stale(&name) {
                stale.push((list, name));
            }
        }
    }
    stale
}
/// How the wire of the session that published `profile` carries deferred tools. A cell no session
/// published to (a test's, a gate probe's) appends, like a wire with no declaration of its own.
pub(super) fn wire_delivery(
    profile: &std::sync::OnceLock<meka_provider::PublishedProfile>,
) -> DeferredToolDelivery {
    profile
        .get()
        .map(|profile| profile.current().provider.deferred_tool_delivery())
        .unwrap_or(DeferredToolDelivery::Appended)
}
/// Whether the wire of the session that published `profile` carries the tool `name`. A backend
/// may reject a name outright, and a session can move onto one mid-conversation, so the tool stays
/// registered and every door that would carry, show, load or run it asks here, per request. A
/// cell no session published to carries everything.
pub(super) fn is_carried_by_wire(
    profile: &std::sync::OnceLock<meka_provider::PublishedProfile>,
    name: &str,
) -> bool {
    !profile
        .get()
        .is_some_and(|profile| profile.current().provider.rejects_tool_name(name))
}
/// The one sentence a load or a call of a tool the wire does not carry is answered with, under the
/// failure label each caller puts it under.
pub fn not_carried_refusal(name: &str) -> String {
    format!("tool '{name}' is not available on this profile's backend.")
}
/// Server name out of a namespaced MCP tool name, or `None` for a built-in. Server names cannot
/// contain `__` (`mcp::sanitize::normalize_server_name`), so the first occurrence splits them.
pub fn server_of_tool(tool_name: &str) -> Option<&str> {
    let rest = tool_name.strip_prefix("mcp__")?;
    rest.split_once("__").map(|(server, _tool)| server)
}
/// The MCP resource and prompt meta-tools, which `mcp_resources::register_all` registers directly
/// rather than through `register_builtin`. Deniable via `disabled_tools`, but deliberately outside
/// `allowed_tools`; see [`BuiltinToolFilter::denies`].
pub(crate) const MCP_META_TOOL_NAMES: &[&str] = &[
    "mcp_prompt_get",
    "mcp_prompt_list",
    "mcp_resource_list",
    "mcp_resource_read",
    "mcp_resource_subscribe",
    "mcp_resource_unsubscribe",
    "mcp_resource_updates_list",
];
/// Canonical built-in names for the stale-entry warning pass, sorted.
///
/// Every name a user may legitimately put in `[tools]` or `[subagents]`, which is wider than
/// [`ToolRegistry::build_default`]'s own list: the conditionally-registered families
/// (`schedule_*`, `task_*`) and the tools registered outside `register_builtin` (the MCP
/// meta-tools) are all deniable, so leaving them out made the warning fire on correct entries.
/// Update when adding any new built-in.
pub(crate) const BUILTIN_TOOL_NAMES: &[&str] = &[
    "agent_delete",
    "agent_followup",
    "agent_list",
    "agent_spawn",
    "agent_steer",
    "checklist_add",
    "checklist_edit",
    "checklist_read",
    "context_check",
    "context_compact",
    "conversation_read",
    "conversation_search",
    "file_edit",
    "file_find",
    "file_read",
    "file_search",
    "file_write",
    "image_render",
    "mcp_prompt_get",
    "mcp_prompt_list",
    "mcp_resource_list",
    "mcp_resource_read",
    "mcp_resource_subscribe",
    "mcp_resource_unsubscribe",
    "mcp_resource_updates_list",
    "memory_delete",
    "memory_edit",
    "memory_read",
    "memory_search",
    "memory_write",
    "schedule_cancel",
    "schedule_create",
    "schedule_list",
    "scratchpad_delete",
    "scratchpad_edit",
    "scratchpad_list",
    "scratchpad_load_file",
    "scratchpad_merge",
    "scratchpad_read",
    "scratchpad_rename",
    "scratchpad_save_file",
    "scratchpad_write",
    "session_list",
    "session_search",
    "shell_execute",
    "skill_delete",
    "skill_edit",
    "skill_read",
    "skill_search",
    "skill_write",
    "task_cancel",
    "task_list",
    "tool_load",
    "tool_search",
    "web_fetch",
];
/// Tools a checkpoint turn may reach, on top of the `context_replace` it is given.
///
/// An allow-list, because the guiding rule is that **a checkpoint can save, but not act**: the turn
/// exists to preserve what already happened, not to do more work while the window is about to be
/// rewritten. So no `shell_execute`, no `file_write` / `file_edit` / `scratchpad_save_file`, no
/// `agent_spawn`, no `schedule_*`, and no MCP tools.
///
/// The read tools *are* here, because deciding what is worth keeping sometimes means checking
/// something first. The two delete tools are not: deleting is not saving, and a mistaken
/// `memory_delete` in an unattended checkpoint is unrecoverable, while the agent can still delete
/// on any ordinary turn. Nor are the checklist edits: a checkpoint's calls are not recorded, and
/// the list is what the recorded calls add up to, so an edit made here would show in the summary
/// and be undone by the next reading of the log.
///
/// Kept sorted, and every entry must exist in [`BUILTIN_TOOL_NAMES`]; a test enforces both.
pub(crate) const CHECKPOINT_TOOL_NAMES: &[&str] = &[
    "checklist_read",
    "conversation_read",
    "conversation_search",
    "file_find",
    "file_read",
    "file_search",
    "memory_edit",
    "memory_read",
    "memory_search",
    "memory_write",
    "scratchpad_edit",
    "scratchpad_list",
    "scratchpad_load_file",
    "scratchpad_merge",
    "scratchpad_read",
    "scratchpad_rename",
    "scratchpad_write",
];
/// Warn (never fail) on `[tools]` entries that don't match any known built-in. Mirrors MCP's
/// `warn_on_stale_tool_config()`.
pub fn warn_on_stale_builtin_tool_config(filter: &BuiltinToolFilter) {
    let known: HashSet<&str> = BUILTIN_TOOL_NAMES.iter().copied().collect();
    if let Some(allowed) = filter.allowed.as_ref() {
        for name in allowed {
            if !known.contains(name.as_str()) {
                let hint = builtin_name_hint(name);
                tracing::warn!(
                    "`[tools].allowed_tools` entry '{name}' matches no built-in tool.{hint}"
                );
            } else if MCP_META_TOOL_NAMES.contains(&name.as_str()) {
                // These register outside the allow-list (see
                // `ToolRegistry::admits_infrastructure`), so naming one here is inert while
                // looking like it keeps the tool.
                tracing::warn!(
                    "`[tools].allowed_tools` entry '{name}' has no effect; name it in \
                     `[tools].disabled_tools` to remove it"
                );
            }
        }
    }
    for name in &filter.disabled {
        if !known.contains(name.as_str()) {
            let hint = builtin_name_hint(name);
            tracing::warn!(
                "`[tools].disabled_tools` entry '{name}' matches no built-in tool.{hint}"
            );
        }
    }
    for name in filter.permission_overrides.keys() {
        if !known.contains(name.as_str()) {
            let hint = builtin_name_hint(name);
            tracing::warn!(
                "`[tools.tool_permissions]` entry '{name}' matches no built-in tool.{hint}"
            );
        }
    }
}
/// Suggest a built-in for a `[tools]` entry that matches none.
///
/// The same service `did_you_mean_hint` does for the model, for the other reader of these names.
/// A rename leaves stale entries in config files, and a bare "matches nothing" makes a `[tools]`
/// block that silently stopped applying look like a typo the user has to hunt for.
pub(super) fn builtin_name_hint(name: &str) -> String {
    did_you_mean_hint(name, BUILTIN_TOOL_NAMES.iter().copied())
}
/// Warn (never fail) on `[subagents]` entries that match nothing; see [`stale_scope_entries`]
/// for the rule and why. A typo here denies nothing at all while reading as a restriction, which
/// is the worst of both: the user believes a sub-agent cannot reach a server it can reach.
pub fn warn_on_stale_subagent_config(scope: &ToolScope, configured_servers: &[String]) {
    for (list, name) in stale_scope_entries(scope, configured_servers) {
        match list {
            ScopeList::DeniedServers => tracing::warn!(
                "`[subagents].disabled_servers` entry '{name}' matches no configured MCP server"
            ),
            ScopeList::DeniedTools => tracing::warn!(
                "`[subagents].disabled_tools` entry '{name}' matches no built-in tool and no \
                 configured MCP server"
            ),
            // Config has no allow-lists for sub-agents; the call site does.
            ScopeList::AllowedServers | ScopeList::AllowedTools => {}
        }
    }
}
pub(super) type ToolSet = Arc<std::sync::RwLock<Registered>>;
/// Tool registry. Backed by a [`ToolSet`] so MCP notification handlers can replace a server's
/// tools on `tools/list_changed`. Individual registrations only hold the write lock briefly;
/// dispatch clones the matching `Arc<dyn Tool>` out of the lock before awaiting `execute`, so no
/// lock is held across `.await`.
#[derive(Clone)]
pub struct ToolRegistry {
    pub(super) tools: ToolSet,
    pub(super) deferred: DeferredSet,
    /// Per-tool overrides from `[tools.tool_permissions]`. Immutable after construction so the
    /// cached system-prompt prefix stays byte-stable across `/permission` toggles.
    pub(super) permission_overrides: Arc<HashMap<String, Permission>>,
    /// The scope built during `register_core_tools`, so the session-scoped pass can hand the same
    /// one to `scratchpad_save_file` without re-deriving it from a different set of inputs.
    pub(super) write_scope: Arc<std::sync::RwLock<Option<meka_base::workspace::WriteScope>>>,
    /// Built-in allow/block-list. MCP tools have their own per-server filtering in
    /// `crates/meka-mcp/src/mcp.rs` and bypass this.
    pub(super) builtin_filter: Arc<BuiltinToolFilter>,
    /// The sub-agent's tool scope, unrestricted on the root agent's registry. Unlike
    /// `builtin_filter` this covers MCP tools too, and is read back out by
    /// [`crate::mcp_adapter::install_on_worker_registry`] and
    /// [`mcp_resources::register_all`] so the registry stays the single place the answer lives.
    pub(super) tool_scope: Arc<ToolScope>,
    /// Files read this session, shared with the file tools so `file_edit` can require a prior
    /// read. Cleared on conversation compaction.
    pub(super) read_tracker: ReadTracker,
    /// Back-reference to the MCP manager, filled in by
    /// [`crate::mcp_adapter::attach_session_registry`] for session registries and
    /// [`crate::mcp_adapter::install_on_worker_registry`] for sub-agent ones. Both
    /// `tool_load` and `Agent::resolve_and_execute_tool` read it to distinguish "no such tool"
    /// from "that tool's server isn't connected". `Weak` because the manager owns the registry
    /// list, not the other way round.
    pub(super) mcp_manager: Arc<std::sync::OnceLock<std::sync::Weak<meka_mcp::McpClientManager>>>,
    /// Whether the `background` property is spliced into the schemas this registry hands the
    /// provider. Off leaves it out entirely rather than refusing it at dispatch: a parameter the
    /// model can see but cannot use is worse than one it cannot see.
    pub(super) background_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// The session's published profile, whose provider says how the wire carries deferred tools.
    /// Read per request rather than copied, so a profile switch is one store into the cell and
    /// nothing to keep in step. Unset on a registry no session published to (a test's, a gate
    /// probe's), which appends.
    pub(super) profile: Arc<std::sync::OnceLock<meka_provider::PublishedProfile>>,
    /// Scratchpad entries a parent lent this session read-only, recorded by the session-scoped
    /// pass so the turn's universal `scratchpad` parameter refuses them like the tools do. Empty
    /// on the root agent's registry.
    pub(super) inherited_scratchpad_names: Arc<std::sync::RwLock<Vec<String>>>,
    /// Where this registry's `context_replace` lands, armed by a checkpoint turn for its duration.
    pub(super) checkpoint: context::CheckpointSlot,
    /// The servers' listings a session's follower staged where they arrived, oldest first, at
    /// most one per server: applied by [`Self::take_staged`] where one reader owns the registry,
    /// so a round's request, its fallback and its calls read one list.
    pub(super) staged: Arc<std::sync::Mutex<Vec<StagedListing>>>,
}
/// One server's listing, staged for a registry to take: its tools, adapted, and the names of
/// those that are deferred.
pub(super) struct StagedListing {
    server_name: String,
    tools: Vec<Arc<dyn Tool>>,
    deferred: Vec<String>,
}
/// The registered tools in the order a request carries them, each with the definition it answered
/// when it was registered, indexed by name.
///
/// The order is kept because the provider sees it: a stable tools array is what a cache prefix
/// is. Tools that are not a server's ([`server_of_tool`] answers `None`) come first, in the order
/// they were registered; a server's tools follow, sorted by name, wherever and whenever they were
/// registered. The array is then a function of what is registered: a listing that changes nothing
/// changes no request, and two registries holding the same tools carry the same array.
///
/// The index is what makes a lookup by name one hash rather than a walk, and the stored
/// definition is what makes handing one out a clone rather than a rebuild: a built-in constructs
/// its schema from `json!` on every `definition()` call, and a registry of a few hundred MCP tools
/// would answer a name lookup by constructing all of them. The estimate beside each is the
/// schema's token cost, summed per round for the context gauge, so a round pays one addition per
/// active tool rather than one serialization.
#[derive(Default)]
pub(super) struct Registered {
    entries: Vec<RegisteredTool>,
    by_name: HashMap<String, usize>,
}

/// One registered tool: the tool, the definition it gave, and what that definition costs.
pub(super) struct RegisteredTool {
    pub(super) tool: Arc<dyn Tool>,
    pub(super) definition: ToolDefinition,
    pub(super) schema_tokens: u64,
}

impl Registered {
    pub(super) fn contains(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    pub(super) fn get(&self, name: &str) -> Option<&RegisteredTool> {
        self.by_name
            .get(name)
            .and_then(|&index| self.entries.get(index))
    }

    /// Put `tool`, which the caller has checked is not registered under its name, in its place in
    /// the order.
    pub(super) fn insert(&mut self, tool: Arc<dyn Tool>) {
        let definition = tool.definition();
        let schema_tokens = meka_base::tokens::estimate_text(&definition.name)
            .saturating_add(meka_base::tokens::estimate_text(&definition.description))
            .saturating_add(meka_base::tokens::estimate_text(
                &definition.parameters.to_string(),
            ));
        let is_server_tool = server_of_tool(&definition.name).is_some();
        let index = self.entries.partition_point(|entry| {
            let name = entry.definition.name.as_str();
            server_of_tool(name).is_none() || (is_server_tool && name < definition.name.as_str())
        });
        self.by_name.insert(definition.name.clone(), index);
        self.entries.insert(index, RegisteredTool {
            tool,
            definition,
            schema_tokens,
        });
        for (position, entry) in self.entries.iter().enumerate().skip(index + 1) {
            if let Some(slot) = self.by_name.get_mut(&entry.definition.name) {
                *slot = position;
            }
        }
    }

    /// Drop every tool `keep` refuses, keeping the order of the rest.
    pub(super) fn retain(&mut self, mut keep: impl FnMut(&ToolDefinition) -> bool) {
        self.entries.retain(|entry| keep(&entry.definition));
        self.by_name = self
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.definition.name.clone(), index))
            .collect();
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &RegisteredTool> {
        self.entries.iter()
    }

    pub(super) fn names(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .map(|entry| entry.definition.name.as_str())
    }
}

/// The tools a request carries, and what their schemas cost the window.
pub struct ActiveTools {
    pub definitions: Vec<ToolDefinition>,
    /// The deferred tools a declaring wire lists beside `definitions` with `defer_loading`; empty
    /// on a wire that appends a loaded tool to `definitions` instead.
    pub deferred_definitions: Vec<ToolDefinition>,
    pub schema_tokens: u64,
}

/// The registry's tools as one request carries them; see [`ToolRegistry::carried`].
struct Carried<'a> {
    delivery: DeferredToolDelivery,
    /// Every carried tool that is not deferred, in the registry's order, the two discovery tools
    /// among them whether or not they ride.
    active: Vec<&'a RegisteredTool>,
    /// Every carried deferred tool, in the registry's order.
    deferred: Vec<&'a RegisteredTool>,
    /// Whether the two discovery tools ride as functions: only while something is deferred for
    /// them to find, and never on a wire whose own search item does both jobs.
    discovery_rides: bool,
    /// Whether the deferred tools are declared outright, schemas and all, because nothing else
    /// rides. A declaring endpoint rejects an array that is deferred through, and an appending
    /// wire would leave such a scope (a sub-agent allow-listed to one MCP tool, with no
    /// `tool_load` in it) nothing it can call; with nothing active there is no prefix to keep
    /// stable either way.
    declared_outright: bool,
}

impl Carried<'_> {
    /// Whether `entry` is in the array: every active tool but a discovery tool that does not ride.
    fn rides(&self, entry: &RegisteredTool) -> bool {
        self.discovery_rides || !is_discovery_tool(&entry.definition.name)
    }
}

impl ToolRegistry {
    /// Empty registry with the default filter: no built-ins, no MCP tools. What a schedule's gate
    /// resolves against when its own could not be built ([`crate::gate`]), and what a test fills.
    pub(crate) fn new() -> Self {
        Self::new_with_filter(BuiltinToolFilter::default())
    }

    pub(crate) fn new_with_filter(filter: BuiltinToolFilter) -> Self {
        Self::new_with_filter_and_scope(filter, ToolScope::default())
    }

    pub(super) fn new_with_filter_and_scope(
        filter: BuiltinToolFilter,
        tool_scope: ToolScope,
    ) -> Self {
        let overrides = filter.permission_overrides.clone();
        let registry = Self {
            tools: Arc::new(std::sync::RwLock::new(Registered::default())),
            deferred: Arc::new(std::sync::RwLock::new(HashSet::new())),
            permission_overrides: Arc::new(overrides),
            builtin_filter: Arc::new(filter),
            tool_scope: Arc::new(tool_scope),
            mcp_manager: Arc::new(std::sync::OnceLock::new()),
            background_enabled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            profile: Arc::new(std::sync::OnceLock::new()),
            read_tracker: Arc::new(RwLock::new(HashMap::new())),
            write_scope: Arc::new(std::sync::RwLock::new(None)),
            inherited_scratchpad_names: Arc::new(std::sync::RwLock::new(Vec::new())),
            checkpoint: context::CheckpointSlot::default(),
            staged: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        // Compaction's plumbing, in every catalog from construction, so the checkpoint's request
        // carries the turn's own tool list and shares its cached prefix. Past `register_builtin`
        // on purpose: neither `[tools]` nor a sub-agent's scope may remove it, since either would
        // silently downgrade every compaction to the fallback summarizer, and the slot refuses it
        // outside a checkpoint.
        #[allow(
            clippy::expect_used,
            reason = "the first registration into an empty set cannot collide"
        )]
        registry
            .register(Arc::new(context::ContextReplaceTool {
                slot: registry.checkpoint.clone(),
            }))
            .expect("context_replace registers into an empty registry");
        registry
    }

    /// The scratchpad entries a parent lent this session read-only.
    pub fn inherited_scratchpad_names(&self) -> Vec<String> {
        meka_base::sync::read(&self.inherited_scratchpad_names).clone()
    }

    /// The scope `register_core_tools` built, or a deny-all one.
    ///
    /// `None` only on a registry whose core tools were never registered. Both production builders
    /// register them first and only then run the session-scoped pass, so the fallback is
    /// unreachable there; it fails closed so that a registry which cannot tell whether a boundary
    /// applies refuses rather than assumes.
    pub(super) fn write_scope_or_deny_all(
        &self,
        directories: &meka_base::paths::Directories,
    ) -> meka_base::workspace::WriteScope {
        meka_base::sync::read(&self.write_scope)
            .clone()
            .unwrap_or_else(|| meka_base::workspace::WriteScope::deny_all(directories))
    }

    /// What this registry refuses to register. Read by the MCP installation paths so they can skip
    /// a withheld server's listing and its resource/prompt meta-tools, rather than each caller
    /// threading its own copy of the lists.
    pub fn tool_scope(&self) -> &ToolScope {
        &self.tool_scope
    }

    /// Whether this registry will accept a tool by that name: it has to pass both the `[tools]`
    /// filter and the sub-agent's tool scope.
    ///
    /// The single predicate behind [`Self::register_builtin`] and the two paths that call
    /// [`Self::register`] directly ([`mcp_resources::register_all`] and
    /// [`subagent::register_subagent_tools`]), whose tools are built from collaborators the generic
    /// builder does not have; routing them past `register_builtin` would route them past the
    /// filters with it. Any future direct registration should come through here too.
    pub(crate) fn admits(&self, name: &str) -> bool {
        if !self.builtin_filter.admits(name) {
            tracing::info!("skipping tool '{name}': excluded by `[tools]`");
            return false;
        }
        self.not_denied(name)
    }

    /// Like [`Self::admits`] but consulting only `[tools].disabled_tools`, not `allowed_tools`.
    ///
    /// For the MCP meta-tools, which an exhaustive `allowed_tools` does not reach. See
    /// [`BuiltinToolFilter::denies`] for why widening it now would break working configs.
    pub(crate) fn admits_infrastructure(&self, name: &str) -> bool {
        if self.builtin_filter.denies(name) {
            tracing::info!("skipping tool '{name}': disabled by `[tools].disabled_tools`");
            return false;
        }
        self.not_denied(name)
    }

    pub(super) fn not_denied(&self, name: &str) -> bool {
        if !self.tool_scope.admits_tool(name) {
            tracing::info!("skipping tool '{name}' for sub-agent: outside its tool scope");
            return false;
        }
        true
    }

    /// Clear the read-tracker. Called when the conversation is rewritten (a compaction, a
    /// rewind): the model's context is reset, so a follow-up `file_edit` should re-read the file
    /// rather than trust a read the model no longer holds.
    pub async fn clear_read_tracker(&self) {
        self.read_tracker.write().await.clear();
    }

    /// How many files the tracker holds a read of.
    #[cfg(any(test, feature = "testing"))]
    pub async fn tracked_reads_for_test(&self) -> usize {
        self.read_tracker.read().await.len()
    }

    /// Record a read of `path` as `file_read` would, for a test of what forgets it.
    #[cfg(any(test, feature = "testing"))]
    pub async fn record_read_for_test(&self, path: PathBuf) {
        self.read_tracker
            .write()
            .await
            .insert(path, crate::ReadStamp::of_delegated(""));
    }

    /// Every clone of one registry reports the same number, and no live registry shares it with
    /// another. `crate::mcp_adapter` unsubscribes a session's registry by it.
    pub(crate) fn inner_identity(&self) -> usize {
        Arc::as_ptr(&self.tools) as usize
    }

    /// Register a tool. Returns an error if another tool with the same name is already registered.
    pub(crate) fn register(&self, tool: Arc<dyn Tool>) -> Result<()> {
        let name = tool.definition().name;
        let mut tools = meka_base::sync::write(&self.tools);
        if tools.contains(&name) {
            return Err(meka_base::error::MekaError::ToolRegistration {
                message: format!("tool name '{name}' is already registered"),
            });
        }
        tools.insert(tool);
        drop(tools);
        Ok(())
    }

    /// Replace every tool whose name starts with `mcp__<server_name>__`, and every deferred mark of
    /// such a name, with `new_tools` and the marks `deferred` names: one listing, applied in one
    /// step under both locks, so no request is built from the new tools without their marks. The
    /// tools take their places in [`Registered`]'s order, so a listing that changes nothing changes
    /// no request.
    pub(crate) fn replace_server_tools(
        &self,
        server_name: &str,
        new_tools: Vec<Arc<dyn Tool>>,
        deferred: &[String],
    ) {
        // Filter here rather than only at the call sites: a `tools/list_changed` notification
        // arriving mid-run goes through this same path, so a denied server would otherwise walk its
        // tools back in the moment it re-advertised them.
        let new_tools: Vec<Arc<dyn Tool>> = if self.tool_scope.is_unrestricted() {
            new_tools
        } else {
            new_tools
                .into_iter()
                .filter(|tool| self.tool_scope.admits_tool(&tool.definition().name))
                .collect()
        };
        let prefix = format!("mcp__{server_name}__");
        // In the order `active_tools` and `tool_catalog` take them, so neither side can hold one
        // while it waits for the other.
        let mut marks = meka_base::sync::write(&self.deferred);
        let mut tools = meka_base::sync::write(&self.tools);
        tools.retain(|definition| !definition.name.starts_with(&prefix));
        for tool in new_tools {
            tools.insert(tool);
        }
        marks.retain(|name| !name.starts_with(&prefix));
        marks.extend(
            deferred
                .iter()
                .filter(|name| self.tool_scope.admits_tool(name))
                .cloned(),
        );
        drop(tools);
        drop(marks);
    }

    /// Hold `server_name`'s listing for [`Self::take_staged`], in [`Self::replace_server_tools`]'s
    /// terms, changing nothing a request, a fallback or a call reads until it is taken. A listing
    /// staged before for the server is dropped: a listing is the server's whole list, so the later
    /// one is what applying both in order would leave.
    pub(crate) fn stage_server_tools(
        &self,
        server_name: &str,
        new_tools: Vec<Arc<dyn Tool>>,
        deferred: &[String],
    ) {
        let mut staged = meka_base::sync::lock(&self.staged);
        staged.retain(|listing| listing.server_name != server_name);
        staged.push(StagedListing {
            server_name: server_name.to_string(),
            tools: new_tools,
            deferred: deferred.to_vec(),
        });
    }

    /// Apply every listing staged by [`Self::stage_server_tools`], in the order they came, and
    /// leave none: what a turn calls once it is admitted and at the top of each round, and its
    /// session while it is idle or once a flight is over. Nothing to do on a registry nobody
    /// stages into, as every registry the MCP client writes itself is.
    pub fn take_staged(&self) {
        let staged = std::mem::take(&mut *meka_base::sync::lock(&self.staged));
        for listing in staged {
            self.replace_server_tools(&listing.server_name, listing.tools, &listing.deferred);
        }
    }

    /// Register just `tool_load`, for tests that exercise its unfindable-name path against a real
    /// registry + manager pair without building the whole builtin set.
    #[cfg(any(test, feature = "testing"))]
    pub fn register_load_tool_for_test(&self) {
        self.register_builtin(Arc::new(load_tool::LoadToolTool {
            tools: Arc::downgrade(&self.tools),
            deferred: Arc::downgrade(&self.deferred),
            mcp_manager: Arc::downgrade(&self.mcp_manager),
            permission_overrides: Arc::clone(&self.permission_overrides),
            permission: crate::testing::shared_permission_for_test(),
            profile: Arc::clone(&self.profile),
        }));
    }

    /// Register `file_read`, `file_edit` and `file_write` over `site`, as the core tools are, for a
    /// test above that routes their reads and writes through its own `Files`.
    #[cfg(any(test, feature = "testing"))]
    pub fn register_file_tools_for_test(&self, site: crate::session::ToolSite) {
        let scope = meka_base::workspace::WriteScope::new(
            site.permission.clone(),
            site.roots.clone(),
            meka_base::workspace::WriteLocks::default(),
            &meka_base::paths::Directories::new(None, None),
        );
        self.register_builtin(Arc::new(file::ReadFileTool {
            read_tracker: self.read_tracker.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(file::EditFileTool {
            scope: scope.clone(),
            read_tracker: self.read_tracker.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(file::WriteFileTool {
            scope,
            read_tracker: self.read_tracker.clone(),
            site,
        }));
    }

    /// Record the manager whose servers back this registry's MCP tools. Called by
    /// [`crate::mcp_adapter::attach_session_registry`] (session registries) and
    /// [`crate::mcp_adapter::install_on_worker_registry`] (sub-agent registries); a second
    /// call is ignored, since a registry is only ever wired to one manager.
    pub(crate) fn set_mcp_manager(&self, manager: std::sync::Weak<meka_mcp::McpClientManager>) {
        // `set` fails only when the slot is already filled, which is the documented no-op.
        let _already_set = self.mcp_manager.set(manager);
    }

    /// The manager recorded by [`Self::set_mcp_manager`], if it is still alive.
    ///
    /// The registry is the right place to ask "which manager owns these tools": a sub-agent's
    /// `meka_agent::Agent` has no `mcp_manager` of its own, but its registry does.
    pub fn mcp_manager(&self) -> Option<Arc<meka_mcp::McpClientManager>> {
        self.mcp_manager.get()?.upgrade()
    }

    /// Mark a tool as deferred. Deferred tools live in the registry but are hidden from the
    /// per-turn tools array until the model explicitly loads them via the `tool_load` meta-tool.
    /// Discoverability is preserved by the `[Tool discovery]` section of the per-turn `<context>`
    /// block (built from `tool_catalog()`), and the active set is recomputed per turn from the
    /// conversation, not from registry state.
    pub(crate) fn mark_deferred(&self, name: &str) {
        meka_base::sync::write(&self.deferred).insert(name.to_string());
    }

    /// Offer `background` on every tool this registry hands the provider that can run in the
    /// background ([`crate::Tool::as_detachable`]).
    ///
    /// Set once, from `[background] enabled`. Sub-agent registries are deliberately left off: a
    /// sub-agent runs only inside its parent's call, and nothing opens a turn of its own for a
    /// report between follow-ups, so a task outliving the call would report to nobody.
    pub(crate) fn enable_background(&self) {
        self.background_enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn background_enabled(&self) -> bool {
        self.background_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Hand the registry the session's published profile; see [`Self::profile`]. A second call is
    /// ignored, since every session's registries share one cell.
    pub(crate) fn publish_profile(&self, profile: &meka_provider::PublishedProfile) {
        // `set` fails only when the slot is already filled, which is the documented no-op.
        let _already_set = self.profile.set(profile.clone());
    }

    /// Whether this session's wire carries the tool `name` now; see [`is_carried_by_wire`].
    pub fn is_carried(&self, name: &str) -> bool {
        is_carried_by_wire(&self.profile, name)
    }

    /// How this session's wire carries deferred tools now; see [`wire_delivery`].
    pub fn deferred_tool_delivery(&self) -> DeferredToolDelivery {
        wire_delivery(&self.profile)
    }

    /// Every registered tool name the wire carries. Unlike [`Self::tool_catalog`] this clones no
    /// descriptions and imposes no order, which is all a "did you mean" lookup needs.
    pub fn registered_tool_names(&self) -> Vec<String> {
        meka_base::sync::read(&self.tools)
            .names()
            .filter(|name| self.is_carried(name))
            .map(str::to_string)
            .collect()
    }

    /// Whether `name` is deferred, i.e. whether the model has to have loaded it to have ever seen
    /// its schema.
    pub fn is_deferred(&self, name: &str) -> bool {
        meka_base::sync::read(&self.deferred).contains(name)
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        meka_base::sync::read(&self.tools)
            .get(name)
            .map(|entry| Arc::clone(&entry.tool))
    }

    /// The level a call to `name` must clear, by [`crate::effective_permission`]; `None`
    /// for a name that is not registered, an override or not, so an override cannot admit a
    /// probe that matches nothing.
    pub fn required_permission_for(&self, name: &str) -> Option<Permission> {
        self.get(name)
            .map(|tool| self.required_permission_of(name, &*tool))
    }

    /// The level a call to `name` must clear once it resolved to `tool`, by
    /// [`crate::effective_permission`]: asked of the tool in hand, so no later lookup can find
    /// the name gone and fall back to the tool's own level past the operator's override.
    pub fn required_permission_of(&self, name: &str, tool: &dyn Tool) -> Permission {
        crate::effective_permission(&self.permission_overrides, name, tool.required_permission())
    }

    /// Slice-based convenience wrapper for tests: composes [`extract_loaded_tool_names`] with
    /// [`Self::active_tools`]. Production code goes through the events-aware path
    /// (see [`crate::load_tool::extract_loaded_tool_names_from_events`]) so
    /// `Event::CompactBoundary::loaded_tools_snapshot` survives across compaction; a slice-only
    /// scan loses the snapshot.
    #[cfg(any(test, feature = "testing"))]
    pub fn definitions_active(&self, messages: &[Message]) -> Vec<ToolDefinition> {
        // Sorted so the slice-only path is deterministic; the events-aware path preserves real load
        // order, which is what the append-only cache prefix depends on.
        let mut loaded: Vec<String> = extract_loaded_tool_names(messages).into_iter().collect();
        loaded.sort();
        self.definitions_active_with_loaded(&loaded)
    }

    /// Returns every active tool definition regardless of the caller's current permission. The
    /// active set is the union of non-deferred tools and deferred tools whose schema has been
    /// loaded via the `tool_load` meta-tool. `loaded` is computed by the caller (via
    /// [`crate::load_tool::extract_loaded_tool_names_from_events`], which is the only door
    /// for that question outside tests).
    ///
    /// Blocked calls are rejected at dispatch; keeping the tools array permission-independent is
    /// what preserves the prompt cache prefix across `/permission` toggles (breakpoint 3 in the
    /// Claude provider's cache layout). `loaded` must be in load order (see
    /// [`crate::load_tool::extract_loaded_tool_names_from_events`]).
    ///
    /// Emits always-active tools first in [`Registered`]'s order, then loaded-deferred tools in the
    /// order they were loaded. Both halves grow only at the tail as a session proceeds, which is
    /// what keeps this array a stable cache prefix: `tool_load` only ever appends to the
    /// conversation, so the second half only ever gains entries.
    ///
    /// Filtering the registry's list in place would *not* be append-only. With tools registered
    /// `[a, b]`, loading `b` then `a` yields `[b]` and then `[a, b]`, inserting `a` ahead of `b`.
    /// The array precedes every message, so that edit re-caches the whole conversation.
    ///
    /// The one thing that does disturb the first half is [`Self::replace_server_tools`], when an
    /// MCP server's listing adds or withdraws a tool: the tool joins or leaves its place by name,
    /// which rewrites the array from there on. A listing that changes nothing leaves it as it was.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn definitions_active_with_loaded(&self, loaded: &[String]) -> Vec<ToolDefinition> {
        self.active_tools(loaded).definitions
    }

    /// The tools a request carries, by the wire's delivery. Every tool that is not deferred, in
    /// [`Registered`]'s order; then, on a wire that appends, the deferred ones `loaded` names in
    /// the order they were loaded, so a replay of the same conversation builds the same array. On a
    /// wire that declares, every deferred tool rides separately as a deferred definition whatever
    /// `loaded` holds, and `loaded` only prices the gauge. With what their schemas cost.
    ///
    /// `tool_load` and `tool_search` ride only while something is deferred for them to find, and
    /// never on a wire whose own search item does both jobs: with every tool declared or hidden
    /// they would be two schemas the model can only call for nothing.
    pub fn active_tools(&self, loaded: &[String]) -> ActiveTools {
        let deferred = meka_base::sync::read(&self.deferred);
        let tools = meka_base::sync::read(&self.tools);
        let carried = self.carried(&tools, &deferred);
        let delivery = carried.delivery;

        let mut definitions: Vec<ToolDefinition> = Vec::new();
        let mut deferred_definitions: Vec<ToolDefinition> = Vec::new();
        let mut schema_tokens: u64 = 0;
        for entry in carried.active.iter().filter(|entry| carried.rides(entry)) {
            definitions.push(entry.definition.clone());
            schema_tokens = schema_tokens.saturating_add(entry.schema_tokens);
        }
        for entry in &carried.deferred {
            if carried.declared_outright {
                definitions.push(entry.definition.clone());
                schema_tokens = schema_tokens.saturating_add(entry.schema_tokens);
            } else if delivery.declares() {
                deferred_definitions.push(entry.definition.clone());
            }
        }

        // On a wire that appends, a loaded tool joins the array in load order, so a replay of the
        // same conversation builds the same array; on a wire that declares, its schema reaches the
        // model through the reference rather than the array, so the load only prices it. A name
        // that isn't deferred is in the active half already; one with no registry entry was loaded
        // and later removed (an MCP `tools/list_changed` swap) and drops out; a set declared
        // outright is in the array and priced.
        let mut loaded_names: HashSet<&str> = HashSet::new();
        for name in loaded {
            if carried.declared_outright || !deferred.contains(name) || !self.is_carried(name) {
                continue;
            }
            if let Some(entry) = tools.get(name) {
                loaded_names.insert(name.as_str());
                if !delivery.declares() {
                    definitions.push(entry.definition.clone());
                }
                schema_tokens = schema_tokens.saturating_add(entry.schema_tokens);
            }
        }
        // Asked of the tools themselves while the map is held: the property rides on exactly the
        // tools that can start in the background.
        let detachable: HashSet<String> = definitions
            .iter()
            .chain(&deferred_definitions)
            .filter(|definition| {
                tools
                    .get(&definition.name)
                    .is_some_and(|entry| entry.tool.as_detachable().is_some())
            })
            .map(|definition| definition.name.clone())
            .collect();
        drop(carried);
        drop(tools);
        drop(deferred);

        if self.background_enabled() {
            for definition in &mut definitions {
                if detachable.contains(&definition.name)
                    && offer_background(&mut definition.parameters)
                {
                    schema_tokens = schema_tokens.saturating_add(*BACKGROUND_PROPERTY_TOKENS);
                }
            }
            // A deferred declaration carries the property so the schema the endpoint expands
            // offers it, but the window holds only the schemas the model loaded, so only those
            // price it.
            for definition in &mut deferred_definitions {
                if detachable.contains(&definition.name)
                    && offer_background(&mut definition.parameters)
                    && loaded_names.contains(definition.name.as_str())
                {
                    schema_tokens = schema_tokens.saturating_add(*BACKGROUND_PROPERTY_TOKENS);
                }
            }
        }

        ActiveTools {
            definitions,
            deferred_definitions,
            schema_tokens,
        }
    }

    /// What a request carries of the registry, before pricing: one classification for the array
    /// and the catalog, so the catalog never calls a tool deferred that the array declares.
    fn carried<'a>(&self, tools: &'a Registered, deferred_names: &HashSet<String>) -> Carried<'a> {
        let delivery = self.deferred_tool_delivery();
        let (deferred, active): (Vec<&RegisteredTool>, Vec<&RegisteredTool>) = tools
            .iter()
            .filter(|entry| self.is_carried(&entry.definition.name))
            .partition(|entry| deferred_names.contains(&entry.definition.name));
        let discovery_rides = !deferred.is_empty() && delivery != DeferredToolDelivery::Searched;
        let mut carried = Carried {
            delivery,
            active,
            deferred,
            discovery_rides,
            declared_outright: false,
        };
        // Compaction's plumbing is in every catalog and loads nothing, so it does not make a set
        // of deferred tools reachable: a catalog holding nothing else is declared outright, as an
        // empty one is.
        carried.declared_outright = !carried.deferred.is_empty()
            && !carried
                .active
                .iter()
                .any(|entry| entry.definition.name != "context_replace" && carried.rides(entry));
        carried
    }

    /// Returns (name, description, required_permission, is_deferred) for every registered tool.
    /// Drives the permission-independent `[Available tools]` catalog plus the per-turn
    /// `[Permission context]` block that names currently-blocked tools. Sorted by (name) for
    /// deterministic output.
    #[allow(
        clippy::significant_drop_tightening,
        reason = "the classification borrows the registry guard until the entries are built; the guard \
                  is scoped to that block and the sort runs after it is dropped"
    )]
    pub fn tool_catalog(&self) -> Vec<(String, String, Permission, bool)> {
        let entry_of = |entry: &RegisteredTool, is_deferred: bool| {
            let def = &entry.definition;
            let required = crate::effective_permission(
                &self.permission_overrides,
                &def.name,
                entry.tool.required_permission(),
            );
            (
                def.name.clone(),
                def.description.clone(),
                required,
                is_deferred,
            )
        };
        let mut entries: Vec<(String, String, Permission, bool)> = {
            let deferred = meka_base::sync::read(&self.deferred);
            let tools = meka_base::sync::read(&self.tools);
            let carried = self.carried(&tools, &deferred);
            carried
                .active
                .iter()
                // The wire's own search item answers to `tool_search`'s name; `tool_load` has no
                // counterpart there and leaves the catalog as it leaves the request.
                .filter(|entry| {
                    !(entry.definition.name == LOAD_TOOL_NAME
                        && carried.delivery == DeferredToolDelivery::Searched)
                })
                .map(|entry| entry_of(entry, false))
                // A set declared outright is in the array with its schemas, so to the model it is
                // not deferred.
                .chain(
                    carried
                        .deferred
                        .iter()
                        .map(|entry| entry_of(entry, !carried.declared_outright)),
                )
                .collect()
        };
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }

    /// Register the core tools shared by the main agent and sub-agents: file I/O, search, web, and
    /// shell execution. Takes a [`crate::session::ToolSite`] rather than the whole
    /// [`SessionCells`], because a gate probe has no session to take one from.
    pub(super) fn register_core_tools(
        &self,
        core: &CoreMaterials,
        site: crate::session::ToolSite,
    ) -> Result<()> {
        let web_client_config = &core.web_client;
        let sandbox_enabled = core.sandbox_enabled;
        let sandbox_capability = core.sandbox_capability.clone();
        let sandbox_backend = core.sandbox_backend;
        let backend_probe = core.backend_probe.clone();
        let read_tracker = self.read_tracker.clone();
        // One scope for every tool that writes a path the user named, so `file_write`, `file_edit`
        // and `scratchpad_save_file` cannot end up judging the boundary differently.
        let write_scope = meka_base::workspace::WriteScope::new(
            site.permission.clone(),
            site.roots.clone(),
            core.write_locks.clone(),
            &core.directories,
        );
        *meka_base::sync::write(&self.write_scope) = Some(write_scope.clone());
        self.register_builtin(Arc::new(file::ReadFileTool {
            read_tracker: read_tracker.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(file::EditFileTool {
            scope: write_scope.clone(),
            read_tracker: read_tracker.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(file::WriteFileTool {
            scope: write_scope.clone(),
            read_tracker,
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(find::FindFilesTool { site: site.clone() }));
        self.register_builtin(Arc::new(grep::SearchContentsTool { site: site.clone() }));
        // A malformed proxy URL or unreadable CA file surfaces as a startup error rather than
        // silently falling back to an unconfigured client (which would ignore the user's intent).
        if web::web_fetch_registered(site.network) {
            let refuse_own_addresses = web::web_fetch_refuses_own_addresses(site.network);
            let web_client = web::build_web_client(web_client_config, refuse_own_addresses)?;
            self.register_builtin(Arc::new(web::FetchUrlTool {
                refuse_private_destinations: web_client_config.refuse_private_destinations,
                refuse_own_addresses,
                client: web_client,
                headers: web_client_config.headers.clone(),
            }));
        }
        self.register_builtin(Arc::new(shell::ExecuteCommandTool {
            scope: write_scope,
            #[cfg(windows)]
            windows_grants: Arc::clone(meka_base::sandbox::windows::process_grants()),
            sandbox_capability,
            sandbox_backend,
            backend_probe,
            sandbox_enabled,
            site,
        }));
        Ok(())
    }

    /// Register a builtin. Collisions panic (programmer error). Tools rejected by the `[tools]`
    /// filter are silently skipped.
    pub(super) fn register_builtin(&self, tool: Arc<dyn Tool>) {
        let name = tool.definition().name;
        if !self.admits(&name) {
            return;
        }
        #[allow(
            clippy::expect_used,
            reason = "two builtins sharing a name is a bug the first build must surface"
        )]
        self.register(tool).expect("builtin tool name collision");
    }

    /// Register the session-scoped tools (tool_load, skill_*, image_render, checklist_*,
    /// scratchpad_*) on the registry. Shared between [`Self::build_default`] and
    /// [`Self::build_for_subagent`] so adding a new such tool to the parent automatically gives
    /// it to sub-agents too.
    ///
    /// `parent_session_id` + `inherited_scratchpad_names` configure read-only scratchpad
    /// inheritance for sub-agents. Both are `None`/empty on the root agent's registry, so no
    /// fallback path is taken there.
    pub(super) fn register_session_scoped_tools(
        &self,
        materials: &SessionMaterials,
        cells: &SessionCells,
        scope: SessionScope,
    ) {
        let SessionScope {
            skills_managed,
            memory_access,
            parent_session_id,
            inherited_scratchpad_names,
            schedule,
            gate_tools,
            background,
            context_ceiling_percent,
            auto_compact,
        } = scope;
        let store = materials.store.clone();
        let site = cells.site();
        let checklist = cells.checklist.clone();
        let skills = materials.skills.clone();
        let memories = materials.memories.clone();
        *meka_base::sync::write(&self.inherited_scratchpad_names) =
            inherited_scratchpad_names.clone();
        // The two registry meta-tools, root and sub-agent alike: the same door for both is what
        // keeps a worker's picture of its tools identical to its parent's.
        let loader = load_tool::LoadToolTool {
            tools: Arc::downgrade(&self.tools),
            deferred: Arc::downgrade(&self.deferred),
            mcp_manager: Arc::downgrade(&self.mcp_manager),
            permission_overrides: Arc::clone(&self.permission_overrides),
            permission: cells.permission.clone(),
            profile: Arc::clone(&self.profile),
        };
        // In the order the model meets them: a search finds, a load follows.
        self.register_builtin(Arc::new(load_tool::ToolSearchTool {
            loader: loader.clone(),
        }));
        self.register_builtin(Arc::new(loader));
        // Both stores register their tools only when the subsystem is switched on. Skipping is
        // the whole point of the config switch: a disabled subsystem must keep its schemas out of
        // every request, not ship tools that can only ever fail.
        if skills.enabled() {
            self.register_builtin(Arc::new(skill::SkillReadTool {
                skills: skills.clone(),
            }));
            self.register_builtin(Arc::new(skill::SkillSearchTool {
                skills: skills.clone(),
            }));
            // Authoring is opt-in per installation and never reaches a sub-agent. Same reasoning
            // as `MemoryAccess::Write` being unreachable from `agent_spawn`, and stronger here: a
            // sub-agent that inferred something from one narrow task should not rewrite the store
            // every future agent reasons from, and a skill is additionally spawnable *as* a task.
            if skills_managed {
                self.register_builtin(Arc::new(skill::SkillWriteTool {
                    skills: skills.clone(),
                }));
                self.register_builtin(Arc::new(skill::SkillEditTool {
                    skills: skills.clone(),
                }));
                self.register_builtin(Arc::new(skill::SkillDeleteTool { skills }));
            }
        }
        // Two independent gates: `enabled()` is whether this installation keeps memories at all,
        // `memory_access` is how much of that store the agent in front of us may reach.
        if memories.enabled() && memory_access != meka_base::config::MemoryAccess::None {
            // Registration order is the order the tools reach the provider, and the tool array
            // heads the prompt-cache prefix, so the gates are interleaved rather than grouped to
            // keep a full-access agent's order stable.
            let project = cells.project.clone();
            if memory_access == meka_base::config::MemoryAccess::Write {
                self.register_builtin(Arc::new(memory::MemoryWriteTool {
                    memories: memories.clone(),
                    project: project.clone(),
                }));
                self.register_builtin(Arc::new(memory::MemoryEditTool {
                    memories: memories.clone(),
                    project: project.clone(),
                }));
            }
            self.register_builtin(Arc::new(memory::MemoryReadTool {
                memories: memories.clone(),
                project: project.clone(),
            }));
            self.register_builtin(Arc::new(memory::MemorySearchTool {
                memories: memories.clone(),
                project: project.clone(),
            }));
            if memory_access == meka_base::config::MemoryAccess::Write {
                self.register_builtin(Arc::new(memory::MemoryDeleteTool { memories, project }));
            }
        }
        self.register_builtin(Arc::new(render_image::RenderImageTool {
            store: store.clone(),
            site: site.clone(),
            parent_session_id,
            inherited_names: inherited_scratchpad_names.clone(),
        }));
        if let Some((schedule_config, schedules)) = schedule
            && schedule_config.enabled
        {
            for tool in schedule::build(
                store.clone(),
                site.clone(),
                schedule_config,
                gate_tools,
                schedules,
            ) {
                self.register_builtin(tool);
            }
        }
        if let Some(tasks) = background
            && self.background_enabled()
        {
            for tool in task_tools::build(store.clone(), site.clone(), tasks) {
                self.register_builtin(tool);
            }
        }
        self.register_builtin(Arc::new(checklist::ChecklistAddTool {
            checklist: checklist.clone(),
            store: store.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(checklist::ChecklistEditTool {
            checklist: checklist.clone(),
            store: store.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(checklist::ChecklistReadTool {
            checklist,
            store: store.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(scratchpad::ScratchpadWriteTool {
            store: store.clone(),
            inherited_names: inherited_scratchpad_names.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(scratchpad::ScratchpadReadTool {
            store: store.clone(),
            parent_session_id,
            inherited_names: inherited_scratchpad_names.clone(),
            site: site.clone(),
            gauge: context::ContextGauge::new(cells, context_ceiling_percent, auto_compact),
        }));
        self.register_builtin(Arc::new(conversation::ConversationSearchTool {
            store: store.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(conversation::ConversationReadTool {
            store: store.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(conversation::SessionListTool {
            store: store.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(conversation::SessionSearchTool {
            store: store.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(scratchpad::ScratchpadEditTool {
            store: store.clone(),
            inherited_names: inherited_scratchpad_names.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(scratchpad::ScratchpadListTool {
            store: store.clone(),
            parent_session_id,
            inherited_names: inherited_scratchpad_names.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(scratchpad::ScratchpadMergeTool {
            store: store.clone(),
            parent_session_id,
            inherited_names: inherited_scratchpad_names.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(scratchpad::ScratchpadDeleteTool {
            store: store.clone(),
            inherited_names: inherited_scratchpad_names.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(scratchpad::ScratchpadRenameTool {
            store: store.clone(),
            inherited_names: inherited_scratchpad_names.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(scratchpad::ScratchpadLoadFileTool {
            store: store.clone(),
            inherited_names: inherited_scratchpad_names.clone(),
            site: site.clone(),
        }));
        self.register_builtin(Arc::new(scratchpad::ScratchpadSaveFileTool {
            scope: self.write_scope_or_deny_all(&materials.core.directories),
            store,
            parent_session_id,
            inherited_names: inherited_scratchpad_names,
            read_tracker: Arc::clone(&self.read_tracker),
            site,
        }));
    }

    /// Register the always-on half of the `context_*` family, from [`Self::build_default`] alone.
    ///
    /// Apart from [`Self::register_session_scoped_tools`] because sub-agents get neither tool. A
    /// sub-agent's window is its own, but the compaction it would be asking for happens inside a
    /// turn its parent is waiting on, and the parent owns that conversation.
    ///
    /// `context_replace` is not here either: it is registered at construction, on every registry,
    /// so the checkpoint's request carries the same catalog the turn does.
    pub(crate) fn register_context_tools(
        &self,
        gauge: context::ContextGauge,
        pending: crate::session::PendingCompaction,
        checkpoint_enabled: bool,
        materials: &SessionMaterials,
        cells: &SessionCells,
    ) {
        self.register_builtin(Arc::new(context::ContextCheckTool {
            gauge,
            store: materials.store.clone(),
            site: cells.site(),
        }));
        self.register_builtin(Arc::new(context::ContextCompactTool {
            pending,
            checkpoint_enabled,
        }));
    }

    /// The tools a checkpoint turn may call: this registry's, filtered to [`CHECKPOINT_TOOL_NAMES`]
    /// and the caller's permission, plus `context_replace`. The request still carries the whole
    /// catalog, so its prefix is the turn's and the prompt cache holds; a call to anything outside
    /// this set is refused at the checkpoint's dispatch. With `approvals` on the level does not
    /// filter: a call above it is put to the user at dispatch, the way it is in an ordinary turn,
    /// so the checkpoint offers what it can ask about.
    ///
    /// Read *out of* the live registry rather than built fresh, so a tool the user disabled in
    /// `[tools]` stays unavailable here, and every tool keeps the session's cwd and permission
    /// already baked into it.
    pub fn checkpoint_tools(&self, permission: Permission, approvals: bool) -> Vec<Arc<dyn Tool>> {
        let mut tools: Vec<Arc<dyn Tool>> = CHECKPOINT_TOOL_NAMES
            .iter()
            .filter_map(|name| self.get(name))
            .filter(|tool| {
                let definition = tool.definition();
                let required = self.required_permission_of(&definition.name, &**tool);
                !matches!(
                    crate::admit_tool_call(
                        &definition.name,
                        required,
                        permission,
                        approvals,
                        tool.runs_outside_confinement(),
                    ),
                    crate::Admission::Refuse(_)
                )
            })
            .collect();
        // Outside the permission filter above. `context_replace` has no effect outside this
        // process, it writes a summary into this registry's slot, and without it a checkpoint has
        // no way to finish, so filtering it out would silently downgrade every compaction at
        // `none` permission to the fallback summarizer. That leaves a `none`-permission checkpoint
        // holding exactly one tool, which is the right shape: it can still write the summary, it
        // just has nowhere to save anything.
        tools.extend(self.get("context_replace"));
        tools
    }

    /// Arm the slot `context_replace` writes into, for one checkpoint turn.
    pub fn arm_checkpoint(&self) -> context::ArmedCheckpoint {
        self.checkpoint.arm()
    }

    /// The root agent's registry: the core tools and the session-scoped set, with the
    /// `background` parameter offered when `[background]` is on, its tools reaching what sits
    /// above them through `ports`.
    pub fn build_default(
        materials: &SessionMaterials,
        cells: &SessionCells,
        options: &crate::session::AgentOptions,
        ports: Ports,
    ) -> Result<Self> {
        let Ports {
            children,
            tasks,
            schedules,
        } = ports;
        let registry = Self::new_with_filter(materials.core.builtin_filter.clone());
        registry.publish_profile(&cells.profile);
        // Before the tools are registered, because both the `task_*` registration and the schema
        // splice read this flag.
        if materials.background.enabled {
            registry.enable_background();
        }
        registry.register_core_tools(&materials.core, cells.site())?;
        registry.register_session_scoped_tools(materials, cells, SessionScope {
            skills_managed: materials.skills_agent_managed,
            memory_access: meka_base::config::MemoryAccess::Write,
            parent_session_id: None,
            inherited_scratchpad_names: Vec::new(),
            schedule: Some((materials.schedule.clone(), schedules)),
            gate_tools: options.gate_tools.clone(),
            background: Some(tasks),
            context_ceiling_percent: options.context_ceiling_percent,
            auto_compact: options.auto_compact,
        });
        // The `context_*` tools read the same cells the agent gauges with, so the two never
        // disagree about occupancy or about a compaction one of them asked for.
        registry.register_context_tools(
            context::ContextGauge::new(
                cells,
                options.context_ceiling_percent,
                options.auto_compact,
            ),
            Arc::clone(&cells.pending_compaction),
            options.compact_checkpoint,
            materials,
            cells,
        );
        // `[subagents].max_depth = 0` disables sub-agents entirely (the root gets no
        // `agent_spawn`); `>= 1` seeds the root's soft recursion budget, and `absolute_depth`
        // starts at 0 for the root. The predicate folds in the `[tools]` half too, and is named
        // because `meka tool list` has to reach the same answer with no provider to assemble a
        // session with.
        if super::subagent::agent_tools_registered(
            &materials.core.builtin_filter,
            materials.subagents.max_depth,
        ) {
            let config_scope = ToolScope::new(
                materials.subagents.disabled_servers.clone(),
                materials.subagents.disabled_tools.clone(),
            );
            super::subagent::register_subagent_tools(&registry, super::subagent::AgentSpawnTool {
                parent_permission: cells.permission.clone(),
                tool_builder_params: super::subagent::ToolBuilderParams {
                    materials: materials.clone(),
                    cells: cells.clone(),
                    root_session: cells.session_id.clone(),
                    // The root agent holds the whole store, so that is the ceiling on what it
                    // can grant a sub-agent. Whether a sub-agent gets anything is decided per
                    // `agent_spawn` call, and defaults to nothing.
                    memory_access: meka_base::config::MemoryAccess::Write,
                    config_scope: config_scope.clone(),
                    parent_options: options.clone(),
                    children,
                },
                inherited_scope: config_scope,
                remaining_depth: materials.subagents.max_depth,
                absolute_depth: 0,
            })?;
        }
        Ok(registry)
    }

    /// Build a registry holding only the core tools, for a scheduled gate's tool probe.
    ///
    /// Nothing session-scoped is registered: a gate is a predicate, and `memory_*` / `skill_*` /
    /// `checklist_*` are not questions about the world. What it does get is the read-only built-ins
    /// a watcher wants (`file_read`, `web_fetch`), built against the schedule's cwd rather
    /// than the host process's, for the same reason a shell gate runs there.
    ///
    /// Construction is allocation only, no I/O, so a caller may build one per evaluation. The probe
    /// calls its tool [`meka_base::ports::Unattended`], since nobody is watching a scheduled
    /// fire, on a site with empty roots.
    ///
    /// Empty roots is not the same as nowhere: `WriteScope::confined_to` at `read` still admits the
    /// schedule's own directory. A gate may only call a tool that resolves to `read`, and nothing
    /// Meka ships writes at that level, but `tool_permissions` can lower one that does, and it then
    /// writes under the session's cwd, unattended, for as long as the schedule exists: the
    /// operator's own instruction, which is why this does not claim writes are impossible.
    /// `shell_execute` cannot be opened this way, since it re-derives its own confinement rather
    /// than trusting the level.
    pub(crate) fn for_gate(core: &CoreMaterials, site: crate::session::ToolSite) -> Result<Self> {
        let registry = Self::new_with_filter(core.builtin_filter.clone());
        registry.register_core_tools(core, site)?;
        Ok(registry)
    }

    /// Build a tool registry for a sub-agent. Sub-agents get the same session-scoped tools as the
    /// parent (tool_load, skill_*, memory_*, image_render, checklist_*, scratchpad_*) scoped to
    /// their own child session, through `cells` that are the sub-agent's own.
    ///
    /// `agent_spawn` is deliberately not registered here, but sub-agents *can* nest: the caller
    /// adds it afterwards when the recursion budget allows (`AgentSpawnTool::execute`), because
    /// the child's depth counters aren't known until the parent's `max_depth` override has been
    /// resolved. Registering it outside this builder mirrors the root's own registration in
    /// `assemble_agent_with`.
    ///
    /// `scope` is what makes a sub-agent's registry narrower than its parent's rather than a copy
    /// of it. Its tool scope and memory level are already narrowed and resolved by the caller:
    /// this builder applies them, it does not decide them.
    pub fn build_for_subagent(
        materials: &SessionMaterials,
        cells: &SessionCells,
        scope: RegistryScope,
    ) -> Result<Self> {
        let registry = Self::new_with_filter_and_scope(
            materials.core.builtin_filter.clone(),
            scope.tool_scope,
        );
        registry.publish_profile(&cells.profile);
        registry.register_core_tools(&materials.core, cells.site())?;
        registry.register_session_scoped_tools(materials, cells, SessionScope {
            // Never, whatever the installation's `agent_managed` says. See the registration site.
            skills_managed: false,
            memory_access: scope.memory_access,
            parent_session_id: scope.parent_session_id,
            inherited_scratchpad_names: scope.inherited_scratchpad_names,
            schedule: None,
            gate_tools: None,
            background: None,
            context_ceiling_percent: scope.context_ceiling_percent,
            auto_compact: scope.auto_compact,
        });
        Ok(registry)
    }
}

/// What distinguishes a sub-agent's registry from its parent's.
pub struct RegistryScope {
    pub tool_scope: ToolScope,
    pub memory_access: meka_base::config::MemoryAccess,
    /// The parent, when the sub-agent may read some of its scratchpad; see
    /// [`ToolRegistry::build_for_subagent`].
    pub parent_session_id: Option<Uuid>,
    pub inherited_scratchpad_names: Vec<String>,
    /// The sub-agent's own `AgentOptions::context_ceiling_percent` and `auto_compact`, for the
    /// gauge its reads are sized against and `context_check` reports.
    pub context_ceiling_percent: u64,
    pub auto_compact: bool,
}

/// What a root agent's tools reach above the tools through, one port each: `agent_spawn` and
/// `agent_followup` start children through `children`, `task_cancel` cancels through `tasks`, and
/// `schedule_cancel` through `schedules`.
pub struct Ports {
    pub children: Arc<dyn super::subagent::ChildSessions>,
    pub tasks: Arc<dyn task_tools::Tasks>,
    pub schedules: Arc<dyn schedule::Schedules>,
}

/// Which of the session-scoped tools a registry gets, and at what level.
pub(super) struct SessionScope {
    pub(super) skills_managed: bool,
    pub(super) memory_access: meka_base::config::MemoryAccess,
    pub(super) parent_session_id: Option<Uuid>,
    pub(super) inherited_scratchpad_names: Vec<String>,
    /// The `schedule_*` tools, their ceilings and the port `schedule_cancel` cancels through;
    /// `None` leaves them out.
    pub(super) schedule: Option<(
        meka_base::config::ResolvedScheduleConfig,
        Arc<dyn schedule::Schedules>,
    )>,
    /// The dispatcher the `schedule_*` tools report gates against.
    pub(super) gate_tools: Option<Arc<dyn meka_base::schedule::GateTools>>,
    /// The `task_*` tools and the port `task_cancel` cancels through, when the registry offers
    /// `background` at all.
    pub(super) background: Option<Arc<dyn task_tools::Tasks>>,
    /// `AgentOptions::context_ceiling_percent` and `auto_compact` of the agent the registry
    /// serves, for the context gauge `scratchpad_read` sizes a whole read against.
    pub(super) context_ceiling_percent: u64,
    pub(super) auto_compact: bool,
}

#[cfg(test)]
mod tests;
