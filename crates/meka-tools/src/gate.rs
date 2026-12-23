//! The tool set a scheduler gate probe runs against: silent, unattended, and limited to what a
//! probe may touch.

use super::*;

/// Dispatches a scheduled gate's [`meka_base::schedule::GateProbe::Tool`] probe.
///
/// Two lookup paths because the two tool families differ in one respect that matters here. An MCP
/// adapter wraps a shared server connection and is independent of any session, so it comes straight
/// from the process-wide manager's snapshot. A built-in bakes cwd and permission in at construction
/// (`register_core_tools`), so it is built per call against the schedule's own session.
///
/// Built once per host and shared by every schedule, which is why it holds the config slice rather
/// than a prebuilt registry: the registry cannot be shared, because the cwd belongs to the
/// schedule.
///
/// So a tool the session is not shown resolves here as any other does. What the agent of a session
/// may name in a gate is its registry's to say, which `schedule_create` asks before a gate is
/// written.
pub struct GateToolset {
    pub(super) mcp: Option<std::sync::Arc<meka_mcp::McpClientManager>>,
    pub(super) core: crate::session::CoreMaterials,
    /// The read boundary and the network a root session of this process holds, which a probe
    /// holds too: a gate runs on a timer with nobody watching, so it reaches no further than the
    /// session that set it could.
    pub(super) read_boundary: meka_base::workspace::ReadBoundary,
    pub(super) network: meka_base::config::Network,
    /// The level built-ins are constructed at.
    ///
    /// Always `Read`, and not the session's level: a gate may only call a tool that resolves to
    /// `read`, so a probe that needed more than this has already been refused by
    /// `gate_probe_is_authorized`. Handing the registry a higher level would let a future
    /// write-capable probe through the door the authority check is guarding. Built on first use by
    /// [`GateToolset::resolution_registry`]; see there for why it is cached.
    pub(super) resolution: std::sync::OnceLock<Option<std::sync::Arc<ToolRegistry>>>,
}
impl std::fmt::Debug for GateToolset {
    /// Deliberately opaque. The interesting field is a live MCP manager, and the rest is a config
    /// slice already printed by whoever owns it; a scheduler log line wants to know a dispatcher
    /// exists, not to unfold one.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GateToolset")
            .field("mcp", &self.mcp.is_some())
            .finish_non_exhaustive()
    }
}
impl GateToolset {
    pub fn new(
        mcp: Option<std::sync::Arc<meka_mcp::McpClientManager>>,
        core: crate::session::CoreMaterials,
        read_boundary: meka_base::workspace::ReadBoundary,
        network: meka_base::config::Network,
    ) -> Self {
        Self {
            mcp,
            core,
            read_boundary,
            network,
            resolution: std::sync::OnceLock::new(),
        }
    }

    /// The level a gate's built-ins are constructed and dispatched at.
    ///
    /// `Read` is the only level a probe can have been admitted at, and it is also the only one that
    /// leaves `shell_execute` confined: `Confinement::resolve` spawns a bare shell only at
    /// `unrestricted`, so handing this registry that level would turn the one read-level tool that
    /// runs arbitrary code into an unsandboxed command on a timer.
    ///
    /// Derived at the point of use rather than stored on the struct: every test builds the struct
    /// by literal and supplies its own fields, so a stored value could be raised to `Unrestricted`
    /// without any test noticing.
    pub(super) fn dispatch_permission() -> meka_base::permission::SharedPermission {
        meka_base::permission::SharedPermission::new(
            meka_base::permission::Permission::Read,
            meka_base::permission::EnabledPermissions::DEFAULT,
        )
    }

    /// Build the per-call built-in registry, rooted at the schedule's directory, or at the
    /// process directory for a session that records none, which is where its shell probe runs.
    ///
    /// Only [`meka_base::schedule::GateTools::call`] needs this. Resolution goes through
    /// [`Self::resolution_registry`] instead, because what a tool *requires* does not depend on
    /// where it would run, and building one of these is not free: `register_core_tools`
    /// constructs a web client, which builds a TLS stack and reads `[web].ca_cert_file` from disk.
    pub(super) fn builtins(&self, cwd: Option<&std::path::Path>) -> Result<ToolRegistry> {
        // In its canonical spelling, the one a root is held in: a working directory spelled
        // otherwise, `.` among them, is left out of every boundary. One that cannot be read
        // stands as `.`, which then resolves to no root, as a deleted directory does.
        let directory = match cwd {
            Some(cwd) => cwd.to_path_buf(),
            None => meka_base::workspace::process_directory().unwrap_or_else(|error| {
                tracing::warn!("failed to read the process directory for a gate probe: {error}");
                std::path::PathBuf::from(".")
            }),
        };
        ToolRegistry::for_gate(
            &self.core,
            crate::session::ToolSite::detached(
                Self::dispatch_permission(),
                meka_base::workspace::SharedCwd::new(directory),
                self.read_boundary.clone(),
                self.network,
            ),
        )
    }

    /// The registry that answers what a built-in *requires*, built once and reused.
    ///
    /// Separate from [`Self::builtins`] because resolution is asked far more often than dispatch:
    /// once per gated schedule per agent turn, once per `schedule_list`, and once per scheduler
    /// sweep. Rooted at the process directory, since nothing about a permission depends on the cwd.
    pub(super) fn resolution_registry(&self) -> &ToolRegistry {
        self.resolution
            .get_or_init(|| self.builtins(None).map(std::sync::Arc::new).ok())
            .as_ref()
            .map_or(&EMPTY_GATE_REGISTRY, |registry| registry.as_ref())
    }
}
/// Stands in when the gate's resolution registry could not be built, so every built-in name
/// resolves to "unavailable" rather than to a level nothing verified. Failing closed here costs a
/// refused gate; failing open would run one on authority Meka never established.
pub(super) static EMPTY_GATE_REGISTRY: std::sync::LazyLock<ToolRegistry> =
    std::sync::LazyLock::new(ToolRegistry::new);
#[async_trait]
impl meka_base::schedule::GateTools for GateToolset {
    fn resolve(&self, name: &str) -> Option<meka_base::permission::Permission> {
        // The tool has to exist before its level means anything, and the two families are looked up
        // differently: an MCP adapter comes from the process-wide snapshot, a built-in from the
        // gate's own registry.
        //
        // The MCP read is sync, so the snapshot read runs on the caller's runtime. It is a map read
        // behind an `RwLock` whose writer never holds it across an await, so it cannot block for
        // long.
        let hardcoded = if name.starts_with("mcp__") {
            let manager = self.mcp.as_ref()?;
            futures::executor::block_on(manager.tool_by_name(name))?.permission
        } else {
            self.resolution_registry().get(name)?.required_permission()
        };
        // Then the operator's override, in the same order dispatch applies it
        // (`ToolRegistry::required_permission_for`): the tool alone answers its hardcoded level,
        // and a `tool_permissions` entry that raised a tool out of reach in conversation must not
        // leave it admitted as a gate. Applied by name rather than by family because dispatch
        // consults the map for every registered name, MCP tools included.
        //
        // Requiring the tool to exist first is what keeps this from failing open: the map alone
        // would admit a probe that matches nothing, if a stale entry happened to give it `read`.
        Some(crate::effective_permission(
            &self.core.builtin_filter.permission_overrides,
            name,
            hardcoded,
        ))
    }

    fn is_still_connecting(&self, name: &str) -> bool {
        match &self.mcp {
            Some(manager) => futures::executor::block_on(manager.server_is_still_connecting(name)),
            None => false,
        }
    }

    fn stands_for_another(&self, name: &str) -> bool {
        name == CALL_TOOL_NAME
    }

    async fn call(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        timeout: std::time::Duration,
        cwd: Option<&std::path::Path>,
        session_id: Option<uuid::Uuid>,
    ) -> std::result::Result<meka_base::schedule::ProbeOutcome, String> {
        let tool = if name.starts_with("mcp__") {
            match &self.mcp {
                Some(manager) => super::mcp_adapter::tool_by_name(manager, name).await,
                None => None,
            }
        } else {
            self.builtins(cwd)
                .map_err(|error| format!("failed to build the gate's tools: {error}"))?
                .get(name)
        }
        .ok_or_else(|| format!("gate tool '{name}' is not available"))?;
        let definition = tool.definition();
        let (arguments, _detach) =
            match crate::admit_arguments(&*tool, &definition, arguments, None) {
                Ok(admitted) => admitted,
                Err(refusal) => {
                    return Err(format!(
                        "gate tool '{}' refused its arguments: {}",
                        name,
                        flatten_tool_text(&refusal)
                    ));
                }
            };

        // The same budget a shell gate gets. A tool that hangs must not hold the sweep open, and
        // `execute` is canceled by dropping the future.
        let cancellation = tokio_util::sync::CancellationToken::new();
        // A probe has no user watching it, so its prompts, progress and output go nowhere.
        let context = crate::ToolContext {
            session_id,
            tool_call_id: None,
            prompt_id: None,
            events: std::sync::Arc::new(meka_base::ports::Unattended),
            asks: std::sync::Arc::new(meka_base::ports::Unattended),
            files: std::sync::Arc::new(meka_base::ports::Unattended),
            cancellation: cancellation.clone(),
            task_id: None,
        };
        let output = match tokio::time::timeout(timeout, tool.execute(arguments, context)).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => return Err(format!("gate tool '{name}' failed: {error}")),
            Err(_) => {
                cancellation.cancel();
                return Err(format!(
                    "gate tool '{}' exceeded its {} budget",
                    name,
                    humantime_serde::re::humantime::format_duration(timeout)
                ));
            }
        };

        // `is_error` is the tool saying "I ran and it did not work", which is a *result* a
        // predicate may legitimately watch for, not a broken gate. Only an unreachable tool
        // is an error here.
        Ok(meka_base::schedule::ProbeOutcome::new(
            &flatten_tool_text(&output),
            output.structured.clone(),
            !output.is_error,
        ))
    }
}

#[cfg(test)]
mod tests;
