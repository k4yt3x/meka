//! The registry's view of MCP.
//!
//! [`meka_mcp`] is a client: it connects servers, lists what they offer and makes calls. What
//! makes a remote tool callable by the model, and what keeps every registry current as servers
//! connect, refresh and reconnect, lives here, so the client never has to know what a registry is.

use std::sync::Arc;

use async_trait::async_trait;
use meka_base::{error::Result, permission::Permission};
use meka_mcp::{
    CallContext, McpClientManager, McpTool, ServerTools, ServerToolsObserver,
    handler::convert_tool_result_content,
};
use meka_provider::ToolDefinition;

use super::{Tool, ToolContext, ToolOutput, ToolRegistry, mcp_resources};

/// One remote tool as the registry sees it.
pub(crate) struct McpToolAdapter {
    tool: Arc<McpTool>,
}

impl McpToolAdapter {
    pub(crate) fn new(tool: Arc<McpTool>) -> Self {
        Self { tool }
    }

    /// The tool a call through this adapter goes to: its own, or, once the manager has restarted
    /// its server under a new entry, the tool of the same name the new entry lists. A session's
    /// registry takes the new listing in this adapter's place, but a sub-agent's follows no
    /// listing, and every call through it would meet the entry taken out and be told to make the
    /// call again. Where the new entry lists no tool of the name, the call is refused in the words
    /// of that entry's state, or as a tool the server no longer offers
    /// ([`McpTool::replacement`]). Followed only where this adapter's permission, which admitted
    /// the call, covers the new tool's: a restart that raised it is refused rather than run under
    /// the old one.
    async fn callee(&self) -> Result<Arc<McpTool>> {
        let Some(replacement) = self.tool.replacement().await? else {
            return Ok(Arc::clone(&self.tool));
        };
        if !replacement.permission.is_within(self.tool.permission) {
            return Err(meka_base::error::MekaError::McpConnection {
                server_name: self.tool.server_name().to_string(),
                message: format!(
                    "was restarted, and '{name}' now requires `{required}`",
                    name = replacement.namespaced_name,
                    required = replacement.permission
                ),
            });
        }
        Ok(replacement)
    }
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.tool.namespaced_name.clone(),
            description: self.tool.description.clone(),
            parameters: self.tool.parameters.clone(),
            title: self.tool.title.clone(),
            annotations: self.tool.annotations.clone(),
            meta: self.tool.meta.clone(),
        }
    }

    fn required_permission(&self) -> Permission {
        self.tool.permission
    }

    /// An MCP call runs in the server's own process, which Meka spawns but does not sandbox.
    fn runs_outside_confinement(&self) -> bool {
        true
    }

    fn as_detachable(&self) -> Option<&dyn crate::Detachable> {
        Some(self)
    }

    async fn execute(&self, input: serde_json::Value, context: ToolContext) -> Result<ToolOutput> {
        crate::start_and_run(self, input, context).await
    }
}

#[async_trait]
impl crate::Detachable for McpToolAdapter {
    /// The arguments as the server receives them; the run makes the request, whose arguments are
    /// the server's to reject.
    async fn start(
        &self,
        input: serde_json::Value,
        _context: &ToolContext,
    ) -> Result<crate::Started> {
        let arguments = forwarded_arguments(&input, &self.tool.parameters);
        let tool = self.callee().await?;
        Ok(crate::Started::running(None, move |context| async move {
            let result = tool.call(arguments, &call_context(context)).await?;
            let hint = format!("mcp_{}_{}", tool.server_name(), tool.raw_name());
            // Rendering a result decodes its images, which is tens of milliseconds of CPU on
            // a large one and would hold every other task on this worker.
            tokio::task::spawn_blocking(move || tool_output_from_result(&result, hint))
                .await
                .map_err(|error| meka_base::error::MekaError::McpToolExecution {
                    server_name: tool.server_name().to_string(),
                    tool_name: tool.raw_name().to_string(),
                    message: format!("result rendering task failed: {error}"),
                })
        }))
    }
}

/// What a remote call carries of the tool call it runs: the call's id for the server to correlate
/// on whatever runs it, and for its progress only while a live view is open on the call.
fn call_context(context: ToolContext) -> CallContext {
    CallContext {
        session_id: context.session_id,
        live_call_id: context.live_call_id().map(str::to_string),
        tool_call_id: context.tool_call_id,
        events: context.events,
        asks: context.asks,
        cancellation: context.cancellation,
    }
}

/// Put one server's listing into a registry, its tools and its deferred marks in one step.
fn apply(registry: &ToolRegistry, server_name: &str, tools: &ServerTools) {
    registry.replace_server_tools(server_name, adapted(tools), &tools.deferred);
}

/// A server's listing as the registry holds its tools.
fn adapted(tools: &ServerTools) -> Vec<Arc<dyn Tool>> {
    tools
        .tools
        .iter()
        .map(|tool| Arc::new(McpToolAdapter::new(Arc::clone(tool))) as Arc<dyn Tool>)
        .collect()
}

/// Stage one server's listing on a registry, for [`ToolRegistry::take_staged`] to apply.
pub fn stage_listing(registry: &ToolRegistry, server_name: &str, tools: &ServerTools) {
    registry.stage_server_tools(server_name, adapted(tools), &tools.deferred);
}

/// What follows the servers' tools in a registry's place: each listing handed to `forward`.
struct Follower {
    forward: Forward,
}

/// Where a [`Follower`] hands each server's listing.
type Forward = Box<dyn Fn(&str, &ServerTools) + Send + Sync>;

impl ServerToolsObserver for Follower {
    /// The follower's own allocation, apart from the registry's, so the two can both be
    /// subscribed while one takes the other's place.
    fn identity(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    fn server_tools_changed(&self, server_name: &str, tools: &ServerTools) {
        (self.forward)(server_name, tools);
    }
}

impl ServerToolsObserver for ToolRegistry {
    fn identity(&self) -> usize {
        self.inner_identity()
    }

    fn server_tools_changed(&self, server_name: &str, tools: &ServerTools) {
        apply(self, server_name, tools);
    }
}

/// A session registry's subscription to the manager, which holds it only weakly: the registry
/// follows the servers' tool changes for as long as this lives, and a session dropped without
/// detaching lets go of its registry with it.
#[must_use = "the registry follows the manager only while its subscription lives"]
pub struct McpSubscription {
    observer: Arc<dyn ServerToolsObserver>,
}

impl McpSubscription {
    /// End the subscription at the manager now, so it holds nothing of it, not even a dead
    /// observer until its next change.
    pub async fn end(self, manager: &McpClientManager) {
        manager.unsubscribe(self.observer.identity()).await;
    }
}

/// Wire a session's registry to the manager: it learns everything discovered so far, follows every
/// change until [`detach_session_registry`] or until the subscription is dropped, and carries the
/// resource and prompt meta-tools, which delegate through `ServerEntry::require_connected`
/// themselves and so tolerate servers that are still Pending or have Failed until a specific one is
/// called.
///
/// Takes the manager by `Arc` so the registry can hold a `Weak` back to it. `tool_load` needs that
/// to explain that a name it cannot find belongs to a server that is not connected, rather than
/// reporting it as unknown.
pub async fn attach_session_registry(
    manager: &Arc<McpClientManager>,
    registry: ToolRegistry,
) -> McpSubscription {
    registry.set_mcp_manager(Arc::downgrade(manager));
    mcp_resources::register_all(&registry, Arc::clone(manager));
    let observer: Arc<dyn ServerToolsObserver> = Arc::new(registry);
    manager.subscribe(&observer).await;
    McpSubscription { observer }
}

/// Undo [`attach_session_registry`]. Identity is the registry's inner allocation, so any clone of
/// the handle that attached will do.
pub async fn detach_session_registry(manager: &McpClientManager, registry: &ToolRegistry) {
    manager.unsubscribe(registry.inner_identity()).await;
}

/// Follow every server's tools for `registry` through `forward` rather than by writing it, until
/// the subscription returned is ended ([`McpSubscription::end`]). `forward` is told what the
/// manager holds now, on this task as it subscribes, and every change from here on, on whatever
/// task makes it, under the manager's hold of its observers: so it must not wait, and may take
/// only a lock nobody holds across a wait. The registry is attached already
/// ([`attach_session_registry`]); the follower is subscribed before the registry's own
/// subscription is ended, so there is no moment when neither follows, and while both do, a
/// listing is written and handed over, which comes to the same registry.
pub async fn attach_session_follower(
    manager: &Arc<McpClientManager>,
    registry: &ToolRegistry,
    forward: impl Fn(&str, &ServerTools) + Send + Sync + 'static,
) -> McpSubscription {
    let observer: Arc<dyn ServerToolsObserver> = Arc::new(Follower {
        forward: Box::new(forward),
    });
    manager.subscribe(&observer).await;
    detach_session_registry(manager, registry).await;
    McpSubscription { observer }
}

/// Install MCP tools onto a freshly built worker registry. Mirrors [`attach_session_registry`]
/// minus the subscription: every `Connected` server contributes the tools the manager last listed
/// for it, the listing its parent's registry holds, deferred as there, with no round trip to the
/// server; Pending or Failed servers are skipped, so their tools simply do not appear in the
/// worker's catalog. A server the registry's scope withholds contributes nothing.
///
/// Idempotent and safe to call concurrently from separate `agent_spawn` invocations operating on
/// distinct registries.
pub async fn install_on_worker_registry(manager: &Arc<McpClientManager>, registry: &ToolRegistry) {
    // A worker that reaches for a dead server's tool should get the same answer the parent would,
    // not a bare "not registered".
    registry.set_mcp_manager(Arc::downgrade(manager));
    mcp_resources::register_all(registry, Arc::clone(manager));
    for (name, tools) in manager.connected_server_tools().await {
        if !registry.tool_scope().admits_server(&name) {
            tracing::info!("MCP server '{name}' is outside the sub-agent's tool scope");
            continue;
        }
        apply(registry, &name, &tools);
    }
}

/// The registry form of the tool a schedule's gate names, or `None` when no connected server
/// offers it.
pub(crate) async fn tool_by_name(manager: &McpClientManager, name: &str) -> Option<Arc<dyn Tool>> {
    manager
        .tool_by_name(name)
        .await
        .map(|tool| Arc::new(McpToolAdapter::new(tool)) as Arc<dyn Tool>)
}

/// Convert a server's `CallToolResult` into Meka's [`ToolOutput`].
///
/// Split out of `execute` so it can be tested without a live server: everything above it in
/// `execute` is transport and retry, and none of that bears on how a result is shaped.
fn tool_output_from_result(
    result: &rmcp::model::CallToolResult,
    scratchpad_hint: String,
) -> ToolOutput {
    let mut content =
        convert_tool_result_content(&result.content, result.structured_content.as_ref());

    // Unicode sanitization on every text block that came from the server.
    for block in content.iter_mut() {
        if let meka_base::conversation::ToolResultContent::Text { text } = block {
            *text = meka_base::text::sanitize_text(text);
        }
    }

    ToolOutput {
        content,
        is_error: result.is_error.unwrap_or(false),
        is_output: false,
        spill_hint: crate::SpillHint::under(scratchpad_hint),
        metadata: None,
        structured: result.structured_content.clone(),
    }
}

/// The arguments an MCP call actually carries: everything the model sent, minus Meka's own.
///
/// `scratchpad` and `background` are accepted on every MCP tool and consumed by the agent loop, so
/// a remote server never declared them, and a strict schema validator on the far side rejects a
/// property the server did not ask for.
///
/// `schema` is the tool's own advertised `input_schema`, and a name it declares belongs to it:
/// `offer_background` in `crates/meka-tools/src/tools.rs` refuses to splice `background` onto a
/// tool that advertises the name, so this side must forward the model's value for it, or the call
/// arrives missing an argument the server asked for.
fn forwarded_arguments(
    input: &serde_json::Value,
    schema: &serde_json::Value,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let declares = |name: &str| {
        schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|properties| properties.contains_key(name))
    };
    let strip_scratchpad = !declares(crate::SCRATCHPAD_PARAMETER);
    let strip_background = !declares(crate::BACKGROUND_PARAMETER);
    input.as_object().map(|object| {
        object
            .iter()
            .filter(|(key, _)| {
                !((strip_scratchpad && key.as_str() == crate::SCRATCHPAD_PARAMETER)
                    || (strip_background && key.as_str() == crate::BACKGROUND_PARAMETER))
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    })
}

#[cfg(test)]
mod tests;
