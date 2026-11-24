use meka_base::config::{McpServerConfig, McpTransport};
#[cfg(unix)]
use meka_base::error::MekaError;
use meka_mcp::{McpClientContext, ServerState, testing::pending_entry};
#[cfg(unix)]
use meka_mcp::{
    SHUTDOWN_BUDGET, ServerEntry, connector, get_prompt, read_resource, subscriptions,
    testing::AcceptingFrontend,
};
#[cfg(unix)]
use tokio_util::sync::CancellationToken;

use super::*;

/// A call in the background still names itself to the server, and shows its progress under no
/// call, its own having returned.
#[test]
fn a_call_in_the_background_names_itself_but_shows_no_progress() {
    let mut context = ToolContext::for_test(tokio_util::sync::CancellationToken::new());
    context.tool_call_id = Some("call-1".to_string());
    let inline = call_context(context.clone());
    assert_eq!(
        (
            inline.tool_call_id.as_deref(),
            inline.live_call_id.as_deref()
        ),
        (Some("call-1"), Some("call-1"))
    );
    context.task_id = Some("7f3a1c22".to_string());
    let detached = call_context(context);
    assert_eq!(
        (detached.tool_call_id.as_deref(), detached.live_call_id),
        (Some("call-1"), None)
    );
}

/// A server's structured output reaches callers as data, not only as rendered prose.
///
/// The fenced block is what the model reads and is presentational, so a schedule's gate
/// predicate has to take the field: parsing the block back out would make a format string a
/// wire format between two parts of Meka. Both halves are asserted so neither can quietly
/// stop happening.
#[test]
fn structured_content_is_carried_as_data_and_still_rendered_for_the_model() {
    let structured = serde_json::json!({ "chats": [{ "id": "a" }], "checked_at": "now" });
    let mut result = rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
        "1 unseen chat",
    )]);
    result.structured_content = Some(structured.clone());

    let output = tool_output_from_result(&result, "mcp_bridge_unseen".to_string());

    assert_eq!(
        output.structured.as_ref(),
        Some(&structured),
        "a predicate must reach the value without parsing the rendering"
    );
    let rendered = output
        .content
        .iter()
        .filter_map(|block| match block {
            meka_base::conversation::ToolResultContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert!(
        rendered.contains("**Structured content:**") && rendered.contains("\"chats\""),
        "the model still sees the fenced block: {rendered}"
    );
}

/// The specification asks a server that returns `structuredContent` to return the same JSON
/// in a text block, and the model is sent it once; a structure no text block states is still
/// rendered, as above.
#[test]
fn structured_content_a_text_block_states_is_not_rendered_again() {
    let structured = serde_json::json!({ "chats": [{ "id": "a" }], "checked_at": "now" });
    let mut result = rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
        serde_json::to_string_pretty(&structured).expect("json"),
    )]);
    result.structured_content = Some(structured.clone());

    let output = tool_output_from_result(&result, "mcp_bridge_unseen".to_string());

    let rendered = output
        .content
        .iter()
        .filter_map(|block| match block {
            meka_base::conversation::ToolResultContent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert!(!rendered.contains("Structured content"), "{rendered}");
    assert_eq!(rendered.matches("checked_at").count(), 1, "{rendered}");
    assert_eq!(output.structured.as_ref(), Some(&structured));
}

/// The common case: a server that sends only text leaves `structured` empty rather than
/// inventing a value, so a pointer predicate knows to fall back to parsing the text itself.
#[test]
fn a_text_only_result_carries_no_structured_value() {
    let result = rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(
        "{\"chats\": []}",
    )]);

    let output = tool_output_from_result(&result, "mcp_bridge_unseen".to_string());

    assert!(output.structured.is_none());
}

/// A remote server sees the model's arguments and nothing of Meka's.
///
/// `scratchpad` and `background` are accepted on every MCP tool and consumed here, so no server
/// declares them and a server validating its schema strictly rejects the call over one. A
/// server that declares either name itself owns it, and the value the model sent must reach
/// the server: `offer_background` leaves the server's parameter in the schema the model reads,
/// so stripping it here would make the call arrive missing a required argument.
#[test]
fn a_parameter_the_server_declares_is_forwarded_not_stripped() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": { "prompt": {}, "background": { "type": "string" } }
    });
    let arguments = forwarded_arguments(
        &serde_json::json!({
            "prompt": "a cat",
            "background": "transparent",
            "scratchpad": "out",
        }),
        &schema,
    )
    .expect("an object of arguments");

    assert_eq!(
        arguments.get("background").and_then(|v| v.as_str()),
        Some("transparent"),
        "the server declared `background`, so it is the server's parameter"
    );
    assert!(
        !arguments.contains_key("scratchpad"),
        "`scratchpad` is still Meka's here, and is still stripped"
    );
}

#[test]
fn meka_only_parameters_are_not_forwarded_to_the_server() {
    let arguments = forwarded_arguments(
        &serde_json::json!({
            "query": "rust",
            "limit": 10,
            "scratchpad": "results",
            "background": true,
        }),
        // A schema declaring neither name: the ordinary case, where both are Meka's.
        &serde_json::json!({"type": "object", "properties": {"query": {}, "limit": {}}}),
    )
    .expect("an object of arguments");

    assert!(!arguments.contains_key("scratchpad"));
    assert!(!arguments.contains_key("background"));
    assert_eq!(arguments.get("query"), Some(&serde_json::json!("rust")));
    assert_eq!(arguments.get("limit"), Some(&serde_json::json!(10)));
}

/// A tool taking no arguments still sends `{}` rather than nothing, and a non-object input is
/// passed through as "no arguments" the way it always was.
#[test]
fn stripping_leaves_an_argumentless_call_intact() {
    assert_eq!(
        forwarded_arguments(&serde_json::json!({}), &serde_json::json!({})),
        Some(serde_json::Map::new()),
    );
    assert_eq!(
        forwarded_arguments(&serde_json::Value::Null, &serde_json::json!({})),
        None
    );
}

/// Every MCP tool declares itself unconfinable, which is the input the `workspace` gate needs.
///
/// The gate in `crate::agent` refuses a tool at `workspace` when it both exceeds the level and
/// `runs_outside_confinement()`. The trait default is the *permissive* answer (`false`), so the
/// three-line override on `McpToolAdapter` is the only thing making a real MCP call qualify --
/// delete it and the gate never fires, and `workspace` again forwards unannotated calls to a
/// server process Meka spawns but does not sandbox.
///
/// Nothing asserted it. The agent-side test builds its own fixture tool with its own override,
/// so it exercises the gate's logic and never touches the adapter that feeds it.
#[test]
fn an_mcp_tool_reports_itself_as_running_outside_confinement() {
    use crate::tools::Tool;

    let adapter = crate::tools::mcp_adapter::McpToolAdapter::new(Arc::new(McpTool {
        namespaced_name: "mcp__demo__do_thing".to_string(),
        remote_tool_name: "do_thing".to_string(),
        description: "does a thing".to_string(),
        parameters: serde_json::json!({"type": "object"}),
        permission: Permission::Read,
        entry: pending_entry("demo", McpTransport::Stdio),
        annotations: None,
        meta: None,
        title: None,
    }));
    assert!(
        adapter.runs_outside_confinement(),
        "an MCP call runs in the server's own process, which Meka does not sandbox; the \
             `workspace` gate depends on this being true"
    );
}

/// `eager_load_tools` decides the split, against a real `tools/list`.
///
/// The sibling of `a_registry_attaching_after_discovery_still_learns_which_tools_are_deferred`,
/// which hands [`ServerTools`] its `deferred` list ready-made and so proves only that the list
/// is *carried*. This proves it is *computed*: the classification needs the raw name and the
/// server config, neither of which survives the erasure into `Arc<dyn Tool>`, so it has to
/// happen inside `from_tools` on the discovery path.
///
/// Deliberately not a `#[cfg(test)]` construction of an adapter: the thing that broke on
/// `serve` and `acp` was the *path*, so this drives `connect_one` against a live stdio peer
/// with no registry attached at discovery time, which is the ordering both hosts use.
#[cfg(unix)]
#[tokio::test]
async fn discovery_defers_every_tool_the_eager_allowlist_does_not_name() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = temp.path().join("stub.json");
    std::fs::write(&state, r#"{"tools": ["search", "create_page"]}"#)
        .expect("write the stub's state");

    let mut config = McpServerConfig::for_test("notion");
    config.transport = McpTransport::Stdio;
    config.url = None;
    config.command = Some("python3".to_string());
    config.args = Some(vec![
        format!(
            "{}/tests/fixtures/mcp_stub_server.py",
            env!("CARGO_MANIFEST_DIR")
        ),
        state.display().to_string(),
    ]);
    config.eager_load_tools = Some(vec!["search".to_string()]);

    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[config],
        None,
        None,
        Arc::clone(&context),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    context.set_manager(Arc::downgrade(&manager));
    let entry = manager.entry("notion").expect("the configured entry");

    // No registry attached yet: `build_shared_deps` starts the connector before any session
    // exists, so this is the ordering that made the marks vanish.
    connector::connect_one(
        Arc::clone(&entry),
        Arc::clone(&manager),
        std::time::Duration::from_secs(20),
    )
    .await;

    let registry = crate::tools::ToolRegistry::new();
    let _subscription =
        crate::tools::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;

    assert!(
        registry.get("mcp__notion__search").is_some()
            && registry.get("mcp__notion__create_page").is_some(),
        "both tools must arrive, or the split below means nothing: {:?}",
        entry.state().await.label()
    );
    assert!(
        !registry.is_deferred("mcp__notion__search"),
        "`eager_load_tools` names `search`, so it must ship in the cacheable prefix"
    );
    assert!(
        registry.is_deferred("mcp__notion__create_page"),
        "and everything the allowlist does not name must ship deferred"
    );
}

/// The server's `deferral` decides what `eager_load_tools` does not name, on the same discovery
/// path: `eager` declares both tools, `hidden` registers neither, and a named tool is declared
/// under either.
#[cfg(unix)]
#[tokio::test]
async fn discovery_follows_the_server_s_deferral_for_the_tools_it_does_not_name() {
    for deferral in [
        meka_base::config::Deferral::Eager,
        meka_base::config::Deferral::Hidden,
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let state = temp.path().join("stub.json");
        std::fs::write(&state, r#"{"tools": ["search", "create_page"]}"#)
            .expect("write the stub's state");
        let mut config = McpServerConfig::for_test("notion");
        config.transport = McpTransport::Stdio;
        config.url = None;
        config.command = Some("python3".to_string());
        config.args = Some(vec![
            format!(
                "{}/tests/fixtures/mcp_stub_server.py",
                env!("CARGO_MANIFEST_DIR")
            ),
            state.display().to_string(),
        ]);
        config.eager_load_tools = Some(vec!["search".to_string()]);
        config.deferral = Some(deferral);
        let context = McpClientContext::new();
        let manager = McpClientManager::prepare(
            &[config],
            None,
            None,
            Arc::clone(&context),
            meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
        )
        .await
        .expect("prepare");
        context.set_manager(Arc::downgrade(&manager));
        let entry = manager.entry("notion").expect("the configured entry");
        connector::connect_one(
            Arc::clone(&entry),
            Arc::clone(&manager),
            std::time::Duration::from_secs(20),
        )
        .await;
        let registry = crate::tools::ToolRegistry::new();
        let _subscription =
            crate::tools::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;
        assert!(
            registry.get("mcp__notion__search").is_some()
                && !registry.is_deferred("mcp__notion__search"),
            "{deferral}: the named tool is declared: {:?}",
            entry.state().await.label()
        );
        match deferral {
            meka_base::config::Deferral::Eager => assert!(
                registry.get("mcp__notion__create_page").is_some()
                    && !registry.is_deferred("mcp__notion__create_page"),
                "eager declares the unnamed tool too"
            ),
            meka_base::config::Deferral::Hidden => assert!(
                registry.get("mcp__notion__create_page").is_none(),
                "hidden registers nothing it was not named"
            ),
            meka_base::config::Deferral::Deferred => unreachable!("not in the loop"),
        }
    }
}

/// A reconnect is a new session with the server, and its tool set is only knowable by asking.
///
/// Ending the reconnect path at the transport is justified by "the tool adapters already exist
/// and resolve the live peer at dispatch time", which is true of dispatch and not of the list.
/// A fresh `initialize` produces no `tools/list_changed`, because the client is the one
/// expected to list, so a server redeployed with a tool dropped kept being advertised for the
/// life of the process and one added was never learned.
///
/// Driven against a real peer, because the whole claim is about what happens on the wire. The
/// stub serves one `tools/list` and exits, which both delivers the first tool set and closes
/// the transport under Meka, and it re-reads its state file on every request, so the second
/// connection advertises the second set.
#[cfg(unix)]
#[tokio::test]
async fn a_reconnect_re_lists_a_server_whose_tools_have_changed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = temp.path().join("stub.json");
    let write_state = |tools: &str| {
        std::fs::write(
            &state,
            format!(r#"{{"tools": [{tools}], "exit_after": 1}}"#),
        )
        .expect("write the stub's state")
    };
    write_state(r#""search""#);

    let mut config = McpServerConfig::for_test("stub");
    config.transport = McpTransport::Stdio;
    config.url = None;
    config.command = Some("python3".to_string());
    config.args = Some(vec![
        format!(
            "{}/tests/fixtures/mcp_stub_server.py",
            env!("CARGO_MANIFEST_DIR")
        ),
        state.display().to_string(),
    ]);

    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[config],
        None,
        None,
        Arc::clone(&context),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    context.set_manager(Arc::downgrade(&manager));
    let registry = crate::tools::ToolRegistry::new();
    let _subscription =
        crate::tools::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;
    let entry = manager.entry("stub").expect("the configured entry");

    connector::connect_one(
        Arc::clone(&entry),
        Arc::clone(&manager),
        std::time::Duration::from_secs(20),
    )
    .await;
    assert!(
        registry.get("mcp__stub__search").is_some(),
        "the stub's first tool set must land, or nothing below means anything: {:?}",
        entry.state().await.label()
    );

    // The stub exited after serving that list, so the transport is closing. What the *next*
    // connection advertises is written before the reconnect that spawns it.
    write_state(r#""create_page""#);
    for _ in 0..200 {
        if entry.needs_reconnect().await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        entry.needs_reconnect().await,
        "the stub was supposed to exit and close the transport"
    );

    entry
        .reconnect(&tokio_util::sync::CancellationToken::new())
        .await
        .expect("reconnect");

    assert!(
        registry.get("mcp__stub__create_page").is_some(),
        "a reconnect must learn the tool the redeployed server added"
    );
    assert!(
        registry.get("mcp__stub__search").is_none(),
        "and must stop advertising the one it dropped"
    );
}

/// Shutdown must run while the manager is still shared.
///
/// Consuming `self` would make the caller win an `Arc::try_unwrap` first, which it never can
/// while a session lives: the session's registry holds six `mcp_resource_*` / `mcp_prompt_*`
/// tools that hold the manager. Sole ownership is unreachable, so a shutdown that consumed the
/// manager would never run the close handshake on a launch with an MCP server to close.
///
/// The sharing is built here rather than described, so a future change that drops `&self` is
/// caught: attaching a session's registry puts tools holding the manager inside that registry,
/// and shutdown still has to reach the entries.
#[tokio::test]
async fn shutdown_runs_while_the_manager_is_still_shared() {
    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("probe")],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let registry = crate::tools::ToolRegistry::new();
    let _subscription =
        crate::tools::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;

    // The sharing a `try_unwrap` would lose to.
    assert!(
        Arc::strong_count(&manager) > 1,
        "the manager must be shared for this test to mean anything"
    );

    // Runs anyway. That this compiles at all is half the guard: `shutdown` taking `&self` is
    // what makes it reachable, and a change back to `self` would fail here rather than silently
    // restoring the warn-and-skip behavior at runtime.
    manager.shutdown().await;

    // A `Pending` entry has no service, so it is left as it was; only `Connected` entries carry
    // something to close, and those are left `Disabled` once their service has been taken.
    let entry = manager.server_entry("probe").expect("entry");
    assert!(matches!(entry.state().await, ServerState::Pending));
}

/// Sub-agent registries come through `install_tools_on`, not `attach_registry`, so they need
/// the manager back-reference wired there too - otherwise a sub-agent reaching for a dead
/// server's tool gets a bare "not registered" while the parent gets the reason.
#[tokio::test]
async fn subagent_registry_also_explains_an_unconnected_server() {
    use crate::tools::ToolRegistry;

    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("ida")],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");

    let registry = ToolRegistry::new();
    registry.register_load_tool_for_test();
    crate::tools::mcp_adapter::install_on_worker_registry(&manager, &registry).await;

    let tool_load = registry.get("tool_load").expect("tool_load registered");
    let output = tool_load
        .execute(
            serde_json::json!({"name": "mcp__ida__decompile"}),
            crate::tools::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
        )
        .await
        .expect("tool_load returns Ok with an error payload");
    let text = format!("{:?}", output.content);
    assert!(text.contains("ida"), "{text}");
    assert!(!text.contains("not registered"), "{text}");

    // The same back-reference is what `Agent::resolve_and_execute_tool` reads when the model
    // calls the tool outright instead of loading it: a sub-agent has no `mcp_manager` of its
    // own, so the registry is the only route to the reason.
    let from_registry = registry
        .mcp_manager()
        .expect("install_tools_on must record the manager")
        .unavailable_tool_reason("mcp__ida__decompile")
        .await;
    assert!(from_registry.is_some_and(|reason| reason.contains("ida")));
}

/// `tool_load` is the path a model actually takes: the tool is absent from its catalog, so
/// it reaches for the documented way to load a deferred tool first. Found by watching a real
/// model do exactly that and get "not registered" back.
#[tokio::test]
async fn load_tool_explains_an_unconnected_server() {
    use crate::tools::ToolRegistry;

    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("ida")],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");

    let registry = ToolRegistry::new();
    registry.register_load_tool_for_test();
    let _subscription =
        crate::tools::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;

    let tool_load = registry.get("tool_load").expect("tool_load registered");
    let output = tool_load
        .execute(
            serde_json::json!({"name": "mcp__ida__decompile"}),
            crate::tools::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
        )
        .await
        .expect("tool_load returns Ok with an error payload");

    assert!(output.is_error);
    let text = format!("{:?}", output.content);
    assert!(text.contains("ida"), "{text}");
    assert!(text.contains("still connecting"), "{text}");
    assert!(!text.contains("not registered"), "{text}");
}

/// Sub-agent registry inherits the parent's MCP resource / prompt meta-tools, even when no
/// server is connected yet. The per-server adapters only show up for `Connected` servers; that
/// case is covered separately by manual verification since spinning up a real stdio MCP server
/// here is heavy.
#[tokio::test]
async fn install_tools_on_registers_resource_meta_tools() {
    let mut config = McpServerConfig::for_test("subagent-fixture");
    // Disable so `prepare` skips entirely without spawning a connector. `server_names()` still
    // includes it, which is all `register_all` needs to gate on.
    config.disabled = Some(true);

    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[config],
        None,
        None,
        context,
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare should succeed for a disabled server");

    let registry = crate::tools::ToolRegistry::new();
    crate::tools::mcp_adapter::install_on_worker_registry(&manager, &registry).await;

    for name in [
        "mcp_resource_list",
        "mcp_resource_read",
        "mcp_prompt_list",
        "mcp_prompt_get",
        "mcp_resource_subscribe",
        "mcp_resource_unsubscribe",
        "mcp_resource_updates_list",
    ] {
        assert!(
            registry.get(name).is_some(),
            "expected '{name}' on sub-agent registry after install_tools_on"
        );
    }
}

/// With zero servers configured, `register_all`'s `server_names().is_empty()` guard kicks in
/// and nothing is registered.
#[tokio::test]
async fn install_tools_on_noop_without_servers() {
    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[],
        None,
        None,
        context,
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare with no servers should succeed");

    let registry = crate::tools::ToolRegistry::new();
    crate::tools::mcp_adapter::install_on_worker_registry(&manager, &registry).await;

    assert!(
        registry.get("mcp_resource_list").is_none(),
        "no MCP meta-tools should land on the registry when no servers configured"
    );
}

/// A sub-agent's registry takes its parent's tools from the listing the manager already holds:
/// a spawn costs no server a `tools/list`, each tool arrives deferred or eager as it did for
/// the parent, and neither a server the worker's scope denies nor one not connected now
/// contributes a tool.
#[cfg(unix)]
#[tokio::test]
async fn a_worker_registry_takes_the_listing_without_asking_the_server_again() {
    let temp = tempfile::tempdir().expect("tempdir");
    let log = |name: &str| temp.path().join(format!("{name}.jsonl"));
    let stub = |name: &str| {
        let state = temp.path().join(format!("{name}.json"));
        std::fs::write(
            &state,
            // A legacy server: a modern one's listing carries a time to live, inside which the
            // client answers a second `tools/list` itself, and a spawn's would never reach it.
            serde_json::json!({
                "tools": ["search", "create_page"],
                "legacy_only": true,
                "log": log(name),
            })
            .to_string(),
        )
        .expect("write the stub's state");
        let mut config = McpServerConfig::for_test(name);
        config.transport = McpTransport::Stdio;
        config.url = None;
        config.command = Some("python3".to_string());
        config.args = Some(vec![
            format!(
                "{}/tests/fixtures/mcp_stub_server.py",
                env!("CARGO_MANIFEST_DIR")
            ),
            state.display().to_string(),
        ]);
        config.eager_load_tools = Some(vec!["search".to_string()]);
        config
    };
    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[
            stub("notion"),
            stub("linear"),
            McpServerConfig::for_test("ida"),
        ],
        None,
        None,
        Arc::clone(&context),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    context.set_manager(Arc::downgrade(&manager));
    for name in ["notion", "linear"] {
        connector::connect_one(
            manager.entry(name).expect("the configured entry"),
            Arc::clone(&manager),
            std::time::Duration::from_secs(20),
        )
        .await;
    }
    // The snapshot holds a listing for a server that is not connected now, as it does for one
    // that is reconnecting.
    let ida = manager.entry("ida").expect("the configured entry");
    manager
        .update_server_tools(&ida, ServerTools {
            tools: vec![fixture_tool("mcp__ida__decompile")],
            deferred: Vec::new(),
        })
        .await;
    let parent = crate::tools::ToolRegistry::new();
    let _subscription =
        crate::tools::mcp_adapter::attach_session_registry(&manager, parent.clone()).await;
    assert!(parent.get("mcp__ida__decompile").is_some());
    let listings = || {
        ["notion", "linear"].map(|name| {
            std::fs::read_to_string(log(name))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|request| request["method"] == "tools/list")
                .count()
        })
    };
    let listed = listings();
    assert!(listed.iter().all(|count| *count >= 1), "the connects list");

    let worker = crate::tools::ToolRegistry::scoped_for_test(crate::tools::ToolScope::new(
        vec!["linear".to_string()],
        Vec::new(),
    ));
    crate::tools::mcp_adapter::install_on_worker_registry(&manager, &worker).await;

    assert_eq!(
        listings(),
        listed,
        "the spawn asked a server for its tools again"
    );
    for name in ["mcp__notion__search", "mcp__notion__create_page"] {
        assert!(worker.get(name).is_some(), "{name} reached the worker");
        assert_eq!(
            worker.is_deferred(name),
            parent.is_deferred(name),
            "{name} is deferred for the worker as for its parent"
        );
    }
    assert!(worker.is_deferred("mcp__notion__create_page"));
    assert!(parent.get("mcp__linear__search").is_some());
    assert!(
        worker.get("mcp__linear__search").is_none(),
        "a server the worker's scope denies"
    );
    assert!(
        worker.get("mcp__ida__decompile").is_none(),
        "a server that is not connected"
    );
}

/// A tool with a chosen name and nothing else. An empty `Vec` to `update_server_tools` is a
/// no-op and would not exercise the propagation path at all, so the fixture has to publish
/// something distinctively named.
fn fixture_tool(name: &str) -> Arc<McpTool> {
    Arc::new(McpTool {
        namespaced_name: name.to_string(),
        remote_tool_name: name.to_string(),
        description: "fixture".to_string(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        permission: Permission::Read,
        entry: pending_entry("fixture", McpTransport::Stdio),
        annotations: None,
        meta: None,
        title: None,
    })
}

/// Discovery happens before any session exists on `meka serve` and `meka acp` --
/// `start_connector` runs in `build_shared_deps`, `attach_registry` at `session/new` -- so a
/// deferred mark that is only pushed to the registries attached *at discovery time* reaches
/// nothing on either host. Lazy MCP loading was silently inert there: every `mcp__*` schema
/// shipped on every request, and `tool_catalog` called them enabled.
///
/// The sibling of `attach_registry_races_with_update_without_losing_tools`, which asserts the
/// tools arrive and says nothing about how they arrive marked.
#[tokio::test]
async fn a_registry_attaching_after_discovery_still_learns_which_tools_are_deferred() {
    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("notion")],
        None,
        None,
        context,
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let notion = manager.entry("notion").expect("the configured entry");

    manager
        .update_server_tools(&notion, ServerTools {
            tools: vec![
                fixture_tool("mcp__notion__search"),
                fixture_tool("mcp__notion__create_page"),
            ],
            deferred: vec!["mcp__notion__create_page".to_string()],
        })
        .await;

    // Attached only now, which is the ordering both long-lived hosts actually use.
    let registry = crate::tools::ToolRegistry::new();
    let _subscription =
        crate::tools::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;

    assert!(
        registry.get("mcp__notion__create_page").is_some(),
        "the backfill must still deliver the tool itself"
    );
    assert!(
        registry.is_deferred("mcp__notion__create_page"),
        "a tool discovered before this registry existed must still arrive deferred"
    );
    assert!(
        !registry.is_deferred("mcp__notion__search"),
        "and an eager one must not be swept up with it"
    );
}

/// `update_server_tools` racing against `attach_registry` must not lose updates: every
/// published tool list must reach every session that attaches before or during the publish,
/// with no silent miss window. Regression guard for the race fixed in
/// [`McpClientManager::subscribe`] where the original "read snapshot → push registry"
/// order let updates land in the gap.
#[tokio::test]
async fn attach_registry_races_with_update_without_losing_tools() {
    use std::sync::Arc;

    // Configured and never connected: the snapshot/registry plumbing is what is exercised,
    // and a publish is taken only from an entry the manager holds.
    let server_names: Vec<String> = (0..4).map(|index| format!("srv-{index}")).collect();
    let configs: Vec<McpServerConfig> = server_names
        .iter()
        .map(|name| McpServerConfig::for_test(name))
        .collect();
    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &configs,
        None,
        None,
        context,
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let registry_count = 8;
    let registries: Vec<crate::tools::ToolRegistry> = (0..registry_count)
        .map(|_| crate::tools::ToolRegistry::new())
        .collect();

    // Each updater publishes one tool named mcp__<server>__ping.
    let mut update_handles = Vec::new();
    for name in &server_names {
        let manager = Arc::clone(&manager);
        let name = name.clone();
        update_handles.push(tokio::spawn(async move {
            let entry = manager.entry(&name).expect("the configured entry");
            manager
                .update_server_tools(&entry, ServerTools {
                    tools: vec![fixture_tool(&format!("mcp__{name}__ping"))],
                    deferred: Vec::new(),
                })
                .await;
        }));
    }
    let mut attach_handles = Vec::new();
    for registry in &registries {
        let manager = Arc::clone(&manager);
        let registry = registry.clone();
        attach_handles.push(tokio::spawn(async move {
            crate::tools::mcp_adapter::attach_session_registry(&manager, registry).await
        }));
    }

    for handle in update_handles {
        handle.await.expect("update task");
    }
    let mut subscriptions = Vec::new();
    for handle in attach_handles {
        subscriptions.push(handle.await.expect("attach task"));
    }

    // The snapshot is the source of truth for "what got published".  Every server's
    // update must land there, and every registry must hold every server's tool.
    let snapshot_keys: std::collections::HashSet<String> = manager
        .tools_snapshot
        .read()
        .await
        .keys()
        .cloned()
        .collect();
    assert_eq!(
        snapshot_keys.len(),
        server_names.len(),
        "every update_server_tools call should land in the snapshot",
    );
    for registry in &registries {
        for server in &server_names {
            let tool_name = format!("mcp__{server}__ping");
            assert!(
                registry.get(&tool_name).is_some(),
                "registry missing '{tool_name}' after concurrent attach/update: race regressed",
            );
        }
    }
}

/// One stdio entry driving the stub under `tests/fixtures`, prepared and attached to a
/// registry but not connected, with the state the stub is to serve and a log of what it is
/// sent.
#[cfg(unix)]
struct StubServer {
    state: std::path::PathBuf,
    log: std::path::PathBuf,
    context: Arc<McpClientContext>,
    manager: Arc<McpClientManager>,
    entry: Arc<ServerEntry>,
    registry: crate::tools::ToolRegistry,
    _subscription: crate::tools::mcp_adapter::McpSubscription,
    _temp: tempfile::TempDir,
}

#[cfg(unix)]
impl StubServer {
    async fn prepare(state: serde_json::Value) -> Self {
        Self::prepare_timed(state, meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT).await
    }

    /// [`Self::prepare`] with the call deadline `tool_call_timeout`.
    async fn prepare_timed(
        state: serde_json::Value,
        tool_call_timeout: std::time::Duration,
    ) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("stub.json");
        let log = temp.path().join("requests.jsonl");
        let mut config = McpServerConfig::for_test("stub");
        config.transport = McpTransport::Stdio;
        config.url = None;
        config.command = Some("python3".to_string());
        config.args = Some(vec![
            format!(
                "{}/tests/fixtures/mcp_stub_server.py",
                env!("CARGO_MANIFEST_DIR")
            ),
            path.display().to_string(),
        ]);
        let context = McpClientContext::new();
        let manager = McpClientManager::prepare(
            &[config],
            None,
            None,
            Arc::clone(&context),
            tool_call_timeout,
        )
        .await
        .expect("prepare");
        context.set_manager(Arc::downgrade(&manager));
        let registry = crate::tools::ToolRegistry::new();
        let subscription =
            crate::tools::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;
        let entry = manager.entry("stub").expect("the configured entry");
        let stub = Self {
            state: path,
            log,
            context,
            manager,
            entry,
            registry,
            _subscription: subscription,
            _temp: temp,
        };
        stub.write_state(state);
        stub
    }

    /// Connect through the connector's door, as every host does.
    async fn connect(&self) {
        connector::connect_one(
            Arc::clone(&self.entry),
            Arc::clone(&self.manager),
            std::time::Duration::from_secs(20),
        )
        .await;
    }

    /// Give the stub new state. Written whole and renamed into place, so the stub's watcher
    /// never reads half a file.
    fn write_state(&self, mut state: serde_json::Value) {
        state["log"] = serde_json::Value::String(self.log.display().to_string());
        let staged = self.state.with_extension("tmp");
        std::fs::write(&staged, state.to_string()).expect("write the stub's state");
        std::fs::rename(&staged, &self.state).expect("move the stub's state into place");
    }

    /// The methods the stub has been sent so far, in order.
    fn logged_methods(&self) -> Vec<String> {
        let Ok(log) = std::fs::read_to_string(&self.log) else {
            return Vec::new();
        };
        log.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|request| request["method"].as_str().map(str::to_string))
            .collect()
    }

    fn sent(&self, method: &str) -> usize {
        self.logged_methods()
            .iter()
            .filter(|sent| *sent == method)
            .count()
    }

    async fn version(&self) -> String {
        self.entry
            .protocol_version()
            .await
            .map(|version| version.to_string())
            .unwrap_or_default()
    }

    async fn tool(&self, name: &str) -> Arc<McpTool> {
        self.manager
            .tool_by_name(&format!("mcp__stub__{name}"))
            .await
            .expect("the stub's tool is registered")
    }
}

/// Wait for `condition` to hold, up to `wait`.
#[cfg(unix)]
async fn eventually(wait: std::time::Duration, mut condition: impl AsyncFnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + wait;
    while tokio::time::Instant::now() < deadline {
        if condition().await {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    condition().await
}

#[cfg(unix)]
fn text_of(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            rmcp::model::ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The probe settles the era with each server: one that answers `server/discover` is spoken
/// to as 2026-07-28 and never sent an `initialize`, one that does not know the method gets
/// the `initialize` of 2025-11-25 on the same process. Both carry their instructions.
#[cfg(unix)]
#[tokio::test]
async fn the_probe_settles_the_era_with_each_server() {
    let modern = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "instructions": "call search first"
    }))
    .await;
    modern.connect().await;
    assert_eq!(modern.version().await, "2026-07-28");
    assert_eq!(
        modern.entry.instructions().as_deref(),
        Some("call search first")
    );
    assert!(modern.registry.get("mcp__stub__search").is_some());
    let sent = modern.logged_methods();
    assert_eq!(sent.first().map(String::as_str), Some("server/discover"));
    assert!(
        !sent.iter().any(|method| method == "initialize"),
        "{sent:?}"
    );
    assert!(
        eventually(std::time::Duration::from_secs(5), async || modern
            .sent("subscriptions/listen")
            == 1)
        .await,
        "{:?}",
        modern.logged_methods()
    );

    let legacy = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "instructions": "legacy", "legacy_only": true
    }))
    .await;
    legacy.connect().await;
    assert_eq!(legacy.version().await, "2025-11-25");
    assert_eq!(legacy.entry.instructions().as_deref(), Some("legacy"));
    assert!(legacy.registry.get("mcp__stub__search").is_some());
    assert_eq!(&legacy.logged_methods()[..2], [
        "server/discover",
        "initialize"
    ]);
    assert_eq!(legacy.sent("subscriptions/listen"), 0);
}

/// A child that exits on the probe takes the transport the fallback needed, so it is spawned
/// once more for the legacy handshake alone: the probe on one process, `initialize` first on
/// the next.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_dies_on_the_probe_is_spawned_again_as_legacy() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "exit_on_probe": true
    }))
    .await;
    stub.connect().await;
    assert_eq!(
        stub.version().await,
        "2025-11-25",
        "{:?}",
        stub.entry.state().await.label()
    );
    assert_eq!(&stub.logged_methods()[..2], [
        "server/discover",
        "initialize"
    ]);
    assert!(stub.registry.get("mcp__stub__search").is_some());
}

/// A server that swallows the probe and everything after it is taken for legacy once the
/// window passes, and spoken to on a child of its own; the verdict is kept, so the next connect
/// sends `initialize` first and pays no window.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_swallows_the_probe_is_legacy_after_the_window_and_stays_so() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "ignore_probe": true
    }))
    .await;
    // Half of this is the probe's window.
    stub.entry
        .request_timeout
        .set(std::time::Duration::from_secs(2))
        .expect("unset until now");
    let started = std::time::Instant::now();
    stub.connect().await;
    assert_eq!(
        stub.version().await,
        "2025-11-25",
        "{:?}",
        stub.entry.state().await.label()
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(1),
        "the probe is given its window before the server is taken for legacy"
    );
    assert_eq!(&stub.logged_methods()[..2], [
        "server/discover",
        "initialize"
    ]);

    let again = connector::connect_server(&stub.entry)
        .await
        .expect("the second connect");
    drop(again);
    assert_eq!(
        stub.sent("server/discover"),
        1,
        "{:?}",
        stub.logged_methods()
    );
    assert_eq!(stub.sent("initialize"), 2);
}

/// A first listing that fails is a failed connect: the entry is `Failed` with the listing's
/// cause, which the turn gates on for a `required` server, and the retry every failed connect
/// gets brings it up with its tools once the server lists them.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_first_listing_fails_the_connect_until_a_retry_lists() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "fail_list": -32603
    }))
    .await;
    let mut required = McpServerConfig::clone(&stub.entry.config());
    required.required = Some(true);
    meka_base::sync::write(&stub.entry.configs).settled = Arc::new(required);
    stub.connect().await;
    match stub.entry.state().await {
        ServerState::Failed { error, .. } => {
            assert!(error.contains("listing refused"), "{error}");
        }
        other => panic!("expected Failed, got {}", other.label()),
    }
    let not_ready = stub.manager.enabled_not_connected().await;
    assert_eq!(not_ready.len(), 1);
    assert!(not_ready[0].required, "the turn gates on a required server");
    assert!(stub.registry.get("mcp__stub__search").is_none());

    stub.write_state(serde_json::json!({"tools": ["search"]}));
    connector::retry_until_connected(
        Arc::clone(&stub.entry),
        Arc::downgrade(&stub.manager),
        std::time::Duration::from_secs(20),
        std::time::Duration::from_millis(10),
    )
    .await;
    assert!(matches!(
        stub.entry.state().await,
        ServerState::Connected { .. }
    ));
    assert!(stub.registry.get("mcp__stub__search").is_some());
    assert!(stub.manager.enabled_not_connected().await.is_empty());
}

/// A server that answers `tools/list` with "method not found" has said it has no tools,
/// which is no failure: it is connected with none, and every listing finds none.
#[cfg(unix)]
#[tokio::test]
async fn a_server_without_tools_is_connected_with_none() {
    let stub = StubServer::prepare(serde_json::json!({
        "resources": ["file:///a"], "fail_list": -32601
    }))
    .await;
    stub.connect().await;
    assert!(
        matches!(stub.entry.state().await, ServerState::Connected { .. }),
        "{}",
        stub.entry.state().await.label()
    );
    assert!(
        stub.manager
            .list_advertised_tools("stub")
            .await
            .expect("listed")
            .is_empty()
    );
}

/// A connect still in flight when the manager shuts down ends with it, and the child it was
/// spawning dies: the thread the connect runs on would otherwise be abandoned at exit with
/// the child alive and nothing left to kill it.
#[cfg(unix)]
#[tokio::test]
async fn a_shutdown_ends_a_connect_in_flight_and_its_child() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "ignore_probe": true
    }))
    .await;
    // The stub's processes are the ones whose command line names this test's state file.
    let marker = stub.state.display().to_string();
    let children = move || -> usize {
        std::process::Command::new("pgrep")
            .args(["-f", &marker])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).lines().count())
            .unwrap_or(0)
    };

    let connecting = tokio::spawn({
        let entry = Arc::clone(&stub.entry);
        let manager = Arc::clone(&stub.manager);
        async move {
            connector::connect_one(entry, manager, std::time::Duration::from_secs(60)).await;
        }
    });
    assert!(
        eventually(std::time::Duration::from_secs(5), async || children() >= 1).await,
        "the probe child was never spawned"
    );

    stub.manager.shutdown_within(SHUTDOWN_BUDGET).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), connecting)
        .await
        .expect("the connect ends with the shutdown rather than running its course")
        .expect("the connect task");
    assert!(
        eventually(std::time::Duration::from_secs(3), async || children() == 0).await,
        "the child outlived the shutdown"
    );
    assert!(
        matches!(stub.entry.state().await, ServerState::Pending),
        "nothing is recorded against a server that was never given its chance"
    );
}

/// A server that exits under a call it has received may have run it, so the call is not
/// sent to the process spawned in its place: the model is told the call may have run, and
/// the connection is mended for the next call, which goes out once.
#[cfg(unix)]
#[tokio::test]
async fn a_call_whose_answer_was_lost_is_not_sent_again() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["send"], "exit_on_call": true
    }))
    .await;
    stub.connect().await;
    let frontend: Arc<dyn meka_base::frontend::Frontend> =
        Arc::new(AcceptingFrontend(serde_json::json!({})));

    let error = stub
        .tool("send")
        .await
        .call(
            None,
            &meka_mcp::testing::call_context(Arc::clone(&frontend)),
        )
        .await
        .expect_err("the server exited without answering");
    assert!(
        error.to_string().contains("the call may have run"),
        "{error}"
    );
    assert_eq!(
        stub.sent("tools/call"),
        1,
        "a call the server received is sent once: {:?}",
        stub.logged_methods()
    );
    assert!(
        !stub.entry.needs_reconnect().await,
        "the connection is mended before the call returns"
    );

    stub.write_state(serde_json::json!({"tools": ["send"]}));
    let result = stub
        .tool("send")
        .await
        .call(None, &meka_mcp::testing::call_context(frontend))
        .await
        .expect("the next call runs on the mended connection");
    assert_eq!(text_of(&result), "send ran");
    assert_eq!(stub.sent("tools/call"), 2, "{:?}", stub.logged_methods());
    assert_eq!(
        stub.sent("server/discover"),
        2,
        "the lost answer reopened the connection, and the next call found it open: {:?}",
        stub.logged_methods()
    );
}

/// Answers an elicitation only once the server's transport has closed, so the round that
/// carries the answer finds the connection gone before it is sent.
#[cfg(unix)]
struct AnswersOnceClosed(Arc<ServerEntry>);

#[cfg(unix)]
#[async_trait::async_trait]
impl meka_base::frontend::Frontend for AnswersOnceClosed {
    async fn emit(&self, _event: meka_base::frontend::FrontendEvent) {}

    async fn request_permission(
        &self,
        _request: meka_base::frontend::PermissionRequest,
    ) -> meka_base::frontend::PermissionOutcome {
        meka_base::frontend::PermissionOutcome::Allow
    }

    async fn handle_elicitation(
        &self,
        _prompt: meka_base::frontend::ElicitationPrompt,
    ) -> meka_base::frontend::ElicitationResponse {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !self.0.needs_reconnect().await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the stub was supposed to exit after asking"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        meka_base::frontend::ElicitationResponse::Accept {
            content: Some(serde_json::json!({})),
        }
    }
}

/// A call whose first round the server answered by asking for input has been seen by the
/// server, so a later round that finds the connection closed does not start the call over
/// on a fresh one.
#[cfg(unix)]
#[tokio::test]
async fn a_call_the_server_asked_about_is_not_started_over() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["send"],
        "elicit": {"message": "Name?", "schema": {"type": "object", "properties": {}}},
        "exit_after_asking": true,
    }))
    .await;
    stub.connect().await;

    let error = stub
        .tool("send")
        .await
        .call(
            None,
            &meka_mcp::testing::call_context(Arc::new(AnswersOnceClosed(Arc::clone(&stub.entry)))),
        )
        .await
        .expect_err("the server exited before the answer could be sent");
    assert!(
        error.to_string().contains("the call may have run"),
        "{error}"
    );
    assert_eq!(
        stub.sent("tools/call"),
        1,
        "a call the server asked about is not sent from the start again: {:?}",
        stub.logged_methods()
    );
}

/// A call that finds its connection closed before anything was sent is made on a fresh
/// one: nothing reached the server, so there is nothing it could have run.
#[cfg(unix)]
#[tokio::test]
async fn a_call_that_was_never_sent_is_made_on_a_fresh_connection() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["send"], "exit_after": 1
    }))
    .await;
    stub.connect().await;
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .entry
            .needs_reconnect()
            .await)
        .await,
        "the stub was supposed to exit after its first listing"
    );
    stub.write_state(serde_json::json!({"tools": ["send"]}));

    let result = stub
        .tool("send")
        .await
        .call(
            None,
            &meka_mcp::testing::call_context(Arc::new(AcceptingFrontend(serde_json::json!({})))),
        )
        .await
        .expect("the call is made once the connection is reopened");
    assert_eq!(text_of(&result), "send ran");
    assert_eq!(stub.sent("tools/call"), 1, "{:?}", stub.logged_methods());
}

/// The manager holds the entry built under a name and not one taken out, whatever still runs
/// on it.
#[cfg(unix)]
#[tokio::test]
async fn a_removed_entry_is_no_longer_held() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    assert!(stub.manager.holds(&stub.entry));
    stub.manager.remove_server("stub").await.expect("remove");
    assert!(!stub.manager.holds(&stub.entry));
}

/// A tool is reported as still connecting only while its server's first connect is pending,
/// and never for a name Meka did not mint; and no server speaks instructions before it is
/// connected.
#[cfg(unix)]
#[tokio::test]
async fn a_pending_server_s_tools_are_still_connecting_and_say_nothing_yet() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    assert!(
        stub.manager
            .server_is_still_connecting("mcp__stub__search")
            .await
    );
    assert!(
        !stub
            .manager
            .server_is_still_connecting("mcp__other__search")
            .await
    );
    assert!(
        !stub
            .manager
            .server_is_still_connecting("shell_execute")
            .await
    );
    assert!(stub.manager.server_instructions().is_empty());
    stub.manager.remove_server("stub").await.expect("remove");
    assert!(
        !stub
            .manager
            .server_is_still_connecting("mcp__stub__search")
            .await
    );
}

/// A connect still in flight when its server is removed ends with the removal, and the child
/// it was spawning dies, rather than running to its bound on an entry nothing holds.
#[cfg(unix)]
#[tokio::test]
async fn a_removal_ends_a_connect_in_flight_and_its_child() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "ignore_probe": true
    }))
    .await;
    let marker = stub.state.display().to_string();
    let children = move || -> usize {
        std::process::Command::new("pgrep")
            .args(["-f", &marker])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).lines().count())
            .unwrap_or(0)
    };
    let connecting = tokio::spawn({
        let entry = Arc::clone(&stub.entry);
        let manager = Arc::clone(&stub.manager);
        async move {
            connector::connect_one(entry, manager, std::time::Duration::from_secs(60)).await;
        }
    });
    assert!(
        eventually(std::time::Duration::from_secs(5), async || children() >= 1).await,
        "the probe child was never spawned"
    );
    stub.manager.remove_server("stub").await.expect("remove");
    tokio::time::timeout(std::time::Duration::from_secs(5), connecting)
        .await
        .expect("the connect ends with the removal rather than running its course")
        .expect("the connect task");
    assert!(
        eventually(std::time::Duration::from_secs(3), async || children() == 0).await,
        "the child outlived the removal"
    );
    assert!(
        matches!(stub.entry.state().await, ServerState::Disabled),
        "the entry is left as a removal leaves it"
    );
}

/// A listing that a removal or a shutdown leaves unanswered records nothing against the
/// server: the entry stays as the removal or the shutdown left it.
#[cfg(unix)]
#[tokio::test]
async fn a_listing_cut_short_by_a_removal_or_a_shutdown_records_nothing() {
    for ending in ["removal", "shutdown"] {
        let stub = StubServer::prepare(serde_json::json!({
            "tools": ["search"], "list_delay_ms": 60_000
        }))
        .await;
        let connecting = tokio::spawn({
            let entry = Arc::clone(&stub.entry);
            let manager = Arc::clone(&stub.manager);
            async move {
                connector::connect_one(entry, manager, std::time::Duration::from_secs(60)).await;
            }
        });
        assert!(
            eventually(std::time::Duration::from_secs(10), async || stub
                .sent("tools/list")
                == 1)
            .await,
            "{ending}: the listing was never sent: {:?}",
            stub.logged_methods()
        );
        if ending == "removal" {
            stub.manager.remove_server("stub").await.expect("remove");
            // A removal leaves the listing its connection; the server exiting ends it.
            stub.write_state(serde_json::json!({"exit": true}));
        } else {
            stub.manager.shutdown_within(SHUTDOWN_BUDGET).await;
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), connecting)
            .await
            .expect("the listing ends with its connection")
            .expect("the connect task");
        assert!(
            matches!(stub.entry.state().await, ServerState::Disabled),
            "{ending}: {}",
            stub.entry.state().await.label()
        );
    }
}

/// A reconnect still in flight when the manager shuts down ends with it too, child included:
/// it runs on a blocking thread of its own, bounded by the request timeout, which a shutdown
/// would otherwise wait out.
#[cfg(unix)]
#[tokio::test]
async fn a_shutdown_ends_a_reconnect_in_flight_and_its_child() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "legacy_only": true, "exit_after": 1
    }))
    .await;
    let marker = stub.state.display().to_string();
    let children = move || -> usize {
        std::process::Command::new("pgrep")
            .args(["-f", &marker])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).lines().count())
            .unwrap_or(0)
    };
    stub.connect().await;
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .entry
            .needs_reconnect()
            .await)
        .await,
        "the stub was supposed to exit after its first listing"
    );
    // The process the reconnect spawns answers nothing, so the reconnect sits in its bound.
    stub.write_state(serde_json::json!({"tools": ["search"], "mute": true}));
    let reconnecting = tokio::spawn({
        let entry = Arc::clone(&stub.entry);
        async move { entry.reconnect(&CancellationToken::new()).await }
    });
    assert!(
        eventually(std::time::Duration::from_secs(5), async || children() >= 1).await,
        "the reconnect never spawned its child"
    );

    stub.manager.shutdown_within(SHUTDOWN_BUDGET).await;
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), reconnecting)
        .await
        .expect("the reconnect ends with the shutdown rather than waiting out its bound")
        .expect("the reconnect task");
    assert!(
        outcome.is_err(),
        "a reconnect the shutdown ended did not succeed"
    );
    assert!(
        eventually(std::time::Duration::from_secs(3), async || children() == 0).await,
        "the child outlived the shutdown"
    );
}

/// A frontend that never answers, as a user who has stepped away.
#[cfg(unix)]
struct AbsentFrontend;

#[cfg(unix)]
#[async_trait::async_trait]
impl meka_base::frontend::Frontend for AbsentFrontend {
    async fn emit(&self, _event: meka_base::frontend::FrontendEvent) {}

    async fn request_permission(
        &self,
        _request: meka_base::frontend::PermissionRequest,
    ) -> meka_base::frontend::PermissionOutcome {
        meka_base::frontend::PermissionOutcome::Allow
    }

    async fn handle_elicitation(
        &self,
        _prompt: meka_base::frontend::ElicitationPrompt,
    ) -> meka_base::frontend::ElicitationResponse {
        std::future::pending().await
    }
}

/// An interrupt while a modern server's question is on screen ends the call at once, as it
/// does with the request in flight; the round is not the user's wait to sit out.
#[cfg(unix)]
#[tokio::test]
async fn an_interrupt_during_a_form_ends_the_call_at_once() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"],
        "elicit": {"message": "Name?", "schema": {"type": "object", "properties": {}}}
    }))
    .await;
    stub.connect().await;
    let tool = stub.tool("search").await;
    let cancellation = CancellationToken::new();
    let calling = tokio::spawn({
        let tool = Arc::clone(&tool);
        let cancellation = cancellation.clone();
        async move {
            let context = CallContext {
                session_id: None,
                tool_call_id: Some("tu-1".to_string()),
                live_call_id: Some("tu-1".to_string()),
                frontend: Arc::new(AbsentFrontend),
                cancellation,
            };
            tool.call(None, &context).await
        }
    });
    assert!(
        eventually(std::time::Duration::from_secs(5), async || stub
            .sent("tools/call")
            == 1)
        .await,
        "the first round was never sent"
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    cancellation.cancel();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(2), calling)
        .await
        .expect("the call ends on the interrupt, not on the form's timeout")
        .expect("the call task");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "an interrupted call is interrupted: {outcome:?}"
    );
}

/// A call that outlives its deadline fails, worded by Meka, and is not taken for an
/// interrupt: the two are Meka's own stops, told apart by type rather than by a reason string.
#[cfg(unix)]
#[tokio::test]
async fn a_call_past_its_deadline_fails_and_is_not_an_interrupt() {
    let stub = StubServer::prepare_timed(
        serde_json::json!({"tools": ["search"], "call_delay_ms": 3000}),
        std::time::Duration::from_secs(1),
    )
    .await;
    stub.connect().await;
    let tool = stub.tool("search").await;
    let context = CallContext {
        session_id: None,
        tool_call_id: Some("tu-1".to_string()),
        live_call_id: Some("tu-1".to_string()),
        frontend: Arc::new(AbsentFrontend),
        cancellation: CancellationToken::new(),
    };
    let outcome = tool.call(None, &context).await;
    assert!(
        matches!(
            &outcome,
            Err(MekaError::McpToolExecution { message, .. }) if message == "timed out after 1s"
        ),
        "{outcome:?}"
    );
}

/// A resource read and a prompt render take the rounds a modern server asks for too, with no
/// one to ask: the elicitation is declined and the server answers the retry.
#[cfg(unix)]
#[tokio::test]
async fn a_resource_read_and_a_prompt_render_take_the_rounds_a_modern_server_asks_for() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": [], "resources": ["file:///a"], "prompts": ["p"],
        "elicit_reads": true, "elicit_prompts": true,
        "elicit": {"message": "Name?", "schema": {"type": "object", "properties": {}}}
    }))
    .await;
    stub.connect().await;
    let cancellation = CancellationToken::new();

    let read = read_resource(&stub.entry, "file:///a".to_string(), &cancellation)
        .await
        .expect("the read completes on the second round");
    let text = match &read.contents[0] {
        rmcp::model::ResourceContents::TextResourceContents { text, .. } => text.clone(),
        other => panic!("text was expected: {other:?}"),
    };
    assert!(
        text.contains(r#""action": "decline""#) && text.contains("after round-1"),
        "{text}"
    );
    assert_eq!(stub.sent("resources/read"), 2);

    let rendered = get_prompt(&stub.entry, "p".to_string(), None, &cancellation)
        .await
        .expect("the render completes on the second round");
    let text = match &rendered.messages[0].content {
        rmcp::model::ContentBlock::Text(text) => text.text.clone(),
        other => panic!("text was expected: {other:?}"),
    };
    assert!(
        text.contains(r#""action": "decline""#) && text.contains("after round-1"),
        "{text}"
    );
    assert_eq!(stub.sent("prompts/get"), 2);
}

/// A modern server pushes nothing on its own: its tool changes arrive on the stream Meka
/// opened at connect, and reach the registry the way a legacy server's notification does.
#[cfg(unix)]
#[tokio::test]
async fn a_modern_server_s_tool_changes_arrive_on_its_stream() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    stub.connect().await;
    assert!(stub.registry.get("mcp__stub__search").is_some());
    assert!(
        eventually(std::time::Duration::from_secs(5), async || stub
            .sent("subscriptions/listen")
            == 1)
        .await,
        "{:?}",
        stub.logged_methods()
    );

    stub.write_state(serde_json::json!({
        "tools": ["search", "create_page"],
        "notify": {"seq": 1, "tools_list_changed": true}
    }));
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .registry
            .get("mcp__stub__create_page")
            .is_some())
        .await,
        "the tool the server added never reached the registry: {:?}",
        stub.logged_methods()
    );
}

/// On a modern server a subscription is the stream's filter: accepted when the acknowledgment
/// names the URI, refused when it leaves it out. The set keeps only what was accepted, so the
/// updates arrive for the one and the other is not asked for again; every change re-issues
/// the stream.
#[cfg(unix)]
#[tokio::test]
async fn a_modern_subscription_is_the_stream_s_filter() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": [], "resources": ["file:///a"]
    }))
    .await;
    stub.connect().await;
    let cancellation = CancellationToken::new();

    subscriptions::subscribe(&stub.entry, "file:///a".to_string(), &cancellation)
        .await
        .expect("a URI the server offers is accepted");
    let refused = subscriptions::subscribe(&stub.entry, "file:///nope".to_string(), &cancellation)
        .await
        .expect_err("a URI the server does not offer is refused");
    assert!(
        refused
            .to_string()
            .contains("does not accept a subscription to 'file:///nope'"),
        "{refused}"
    );
    assert_eq!(stub.entry.subscriptions.uris(), vec!["file:///a"]);

    stub.write_state(serde_json::json!({
        "tools": [], "resources": ["file:///a"],
        "notify": {"seq": 1, "resources_updated": ["file:///a"]}
    }));
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .context
            .resource_updates
            .snapshot()
            .iter()
            .any(|(server, uri, _)| server == "stub" && uri == "file:///a"))
        .await,
        "the update never reached the ledger: {:?}",
        stub.logged_methods()
    );

    subscriptions::unsubscribe(&stub.entry, "file:///a".to_string(), &cancellation)
        .await
        .expect("unsubscribed");
    assert!(stub.entry.subscriptions.uris().is_empty());
    assert!(
        eventually(std::time::Duration::from_secs(5), async || stub
            .sent("subscriptions/listen")
            == 4)
        .await,
        "one stream at connect and one per change: {:?}",
        stub.logged_methods()
    );
    assert_eq!(stub.sent("resources/subscribe"), 0);
}

/// A modern subscription that meets a connection whose transport has closed reconnects, as any
/// request does, and asks for its stream on the new connection.
#[cfg(unix)]
#[tokio::test]
async fn a_modern_subscription_reconnects_a_closed_transport() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": [], "resources": ["file:///a"], "exit_after": 1
    }))
    .await;
    stub.connect().await;
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .entry
            .live_connection()
            .await
            .is_ok_and(|connection| connection.peer.is_transport_closed()))
        .await,
        "the stub exits after its first listing: {:?}",
        stub.logged_methods()
    );
    stub.write_state(serde_json::json!({"tools": [], "resources": ["file:///a"]}));

    subscriptions::subscribe(
        &stub.entry,
        "file:///a".to_string(),
        &CancellationToken::new(),
    )
    .await
    .expect("subscribed on a new connection");
    assert_eq!(stub.entry.subscriptions.uris(), vec!["file:///a"]);
}

/// A legacy subscription is a request the server forgets with the connection, so the set is
/// asked for again on the next one and the updates keep coming.
#[cfg(unix)]
#[tokio::test]
async fn a_legacy_subscription_is_made_again_on_the_next_connection() {
    let state = serde_json::json!({
        "tools": ["search"], "resources": ["file:///a"], "legacy_only": true, "exit_after": 2
    });
    let stub = StubServer::prepare(state.clone()).await;
    stub.connect().await;
    assert_eq!(stub.version().await, "2025-11-25");
    subscriptions::subscribe(
        &stub.entry,
        "file:///a".to_string(),
        &CancellationToken::new(),
    )
    .await
    .expect("subscribed");
    assert_eq!(stub.sent("resources/subscribe"), 1);

    // A second listing is the stub's cue to exit, which closes the transport under Meka.
    let _closing = stub
        .entry
        .list_tools_bounded(std::time::Duration::from_secs(5))
        .await;
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .entry
            .needs_reconnect()
            .await)
        .await,
        "the stub was supposed to exit and close the transport"
    );
    stub.entry
        .reconnect(&CancellationToken::new())
        .await
        .expect("reconnect");

    assert!(
        eventually(std::time::Duration::from_secs(5), async || stub
            .sent("resources/subscribe")
            == 2)
        .await,
        "the new connection was not asked for the subscription: {:?}",
        stub.logged_methods()
    );
    assert_eq!(stub.entry.subscriptions.uris(), vec!["file:///a"]);

    let mut notifying = state;
    notifying["notify"] = serde_json::json!({"seq": 1, "resources_updated": ["file:///a"]});
    stub.write_state(notifying);
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .context
            .resource_updates
            .snapshot()
            .iter()
            .any(|(server, uri, _)| server == "stub" && uri == "file:///a"))
        .await,
        "the update never reached the ledger on the new connection"
    );

    subscriptions::unsubscribe(
        &stub.entry,
        "file:///a".to_string(),
        &CancellationToken::new(),
    )
    .await
    .expect("unsubscribed");
    assert_eq!(
        stub.sent("resources/unsubscribe"),
        1,
        "a legacy server is told the subscription is over: {:?}",
        stub.logged_methods()
    );
    assert!(stub.entry.subscriptions.uris().is_empty());
}

/// A modern server asks for input in its answer rather than with a request of its own, and
/// the call's own frontend answers: an accepting one puts the content in the retry, a
/// declining one its decline, and the server's state goes back as it came.
#[cfg(unix)]
#[tokio::test]
async fn an_input_required_answer_is_fulfilled_through_the_call_s_frontend() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"],
        "elicit": {"message": "Name?", "schema": {
            "type": "object", "properties": {"name": {"type": "string"}}
        }}
    }))
    .await;
    stub.connect().await;
    let tool = stub.tool("search").await;

    let accepting = Arc::new(AcceptingFrontend(serde_json::json!({"name": "octocat"})));
    let result = tool
        .call(None, &meka_mcp::testing::call_context(accepting))
        .await
        .expect("the call completes on the second round");
    let text = text_of(&result);
    assert!(
        text.contains(r#""name": "octocat""#) && text.contains("after round-1"),
        "{text}"
    );
    assert_eq!(stub.sent("tools/call"), 2);

    let declining = Arc::new(meka_base::frontend::testing::RecordingFrontend::new());
    let text = text_of(
        &tool
            .call(None, &meka_mcp::testing::call_context(declining))
            .await
            .expect("a decline is an answer too"),
    );
    assert!(text.contains(r#""action": "decline""#), "{text}");
}

/// A server that asks on every round is cut off at the cap rather than asked forever.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_never_stops_asking_is_cut_off_at_the_round_cap() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"],
        "elicit": {"message": "Again?", "repeat": true, "schema": {
            "type": "object", "properties": {}
        }}
    }))
    .await;
    stub.connect().await;
    let tool = stub.tool("search").await;
    let accepting = Arc::new(AcceptingFrontend(serde_json::json!({})));
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tool.call(None, &meka_mcp::testing::call_context(accepting)),
    )
    .await
    .expect("the cap ends the call long before the tool's timeout would")
    .expect_err("the cap ends the call");
    assert!(error.to_string().contains("round"), "{error}");
    assert_eq!(
        stub.sent("tools/call"),
        rmcp::model::DEFAULT_MRTR_MAX_ROUNDS,
        "{:?}",
        stub.logged_methods()
    );
}

/// Progress is found by the token rmcp mints, the one the server echoes: a token chosen here
/// matches no notification, and the frontend never sees the line.
#[cfg(unix)]
#[tokio::test]
async fn a_progress_notification_reaches_the_call_s_frontend() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "progress": true
    }))
    .await;
    stub.connect().await;
    let tool = stub.tool("search").await;
    let recorder = Arc::new(meka_base::frontend::testing::RecordingFrontend::new());
    tool.call(
        None,
        &meka_mcp::testing::call_context(
            Arc::clone(&recorder) as Arc<dyn meka_base::frontend::Frontend>
        ),
    )
    .await
    .expect("the call completes");
    assert!(
        eventually(std::time::Duration::from_secs(5), async || recorder
            .events()
            .iter()
            .any(|event| matches!(
                event,
                meka_base::frontend::FrontendEvent::McpProgress(update)
                    if update.message.as_deref() == Some("halfway")
                        && update.tool_use_id == "tu-1"
            )))
        .await,
        "no progress reached the frontend: {:?}",
        recorder.events()
    );
}

/// A call with no live view open on it, one in the background, is still named to the server but
/// shows its progress under no call. rmcp handles a notification on a task of its own,
/// unordered against the call's answer, so the test waits for the log line that says the
/// progress was handled for this call before it looks for what the frontend got.
#[cfg(unix)]
#[tokio::test]
async fn a_call_with_no_live_view_shows_no_progress() {
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::INFO);
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "progress": true
    }))
    .await;
    stub.connect().await;
    let tool = stub.tool("search").await;
    let recorder = Arc::new(meka_base::frontend::testing::RecordingFrontend::new());
    let context = CallContext {
        live_call_id: None,
        ..meka_mcp::testing::call_context(
            Arc::clone(&recorder) as Arc<dyn meka_base::frontend::Frontend>
        )
    };
    tool.call(None, &context).await.expect("the call completes");
    assert!(
        eventually(std::time::Duration::from_secs(5), async || logs
            .logged()
            .contains("search progress: "))
        .await,
        "the progress was handled while the call was in flight: {}",
        logs.logged()
    );
    assert!(
        !recorder
            .events()
            .iter()
            .any(|event| matches!(event, meka_base::frontend::FrontendEvent::McpProgress(_))),
        "{:?}",
        recorder.events()
    );
}

/// A connect that lands once the shutdown has begun is refused at the one door onto
/// `Connected`, and the child it brought up dies with its service: the shutdown's own loop
/// may already have passed the entry, and a server brought up behind it would outlive Meka.
#[cfg(unix)]
#[tokio::test]
async fn a_connect_that_lands_after_the_shutdown_began_is_refused() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    let marker = stub.state.display().to_string();
    let children = move || -> usize {
        std::process::Command::new("pgrep")
            .args(["-f", &marker])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).lines().count())
            .unwrap_or(0)
    };
    let service = connector::connect_server(&stub.entry)
        .await
        .expect("the connect itself succeeds");
    assert!(children() >= 1, "the connected child is alive");

    stub.entry.connects.stopping().cancel();
    let refused = stub.entry.adopt_connection(service).await;
    assert!(
        matches!(
            refused,
            Err(MekaError::McpConnection { ref message, .. }) if message == "is shutting down"
        ),
        "{refused:?}"
    );
    assert!(
        matches!(stub.entry.state().await, ServerState::Pending),
        "the entry stays as the shutdown found it"
    );
    assert!(
        eventually(std::time::Duration::from_secs(3), async || children() == 0).await,
        "the child outlived the refused connect"
    );
}

/// A connect bound that cuts the legacy handshake leaves no verdict: the next connect probes
/// again, so a server that was only slow once, or that speaks only 2026-07-28, is not sent
/// `initialize` first for the rest of the process.
#[cfg(unix)]
#[tokio::test]
async fn a_bound_that_cuts_the_legacy_handshake_leaves_no_verdict() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"], "mute": true})).await;
    // Half of this is the probe's window, which the second connect below has to answer the
    // probe within; the bound cuts the handshake that follows the first probe.
    stub.entry
        .request_timeout
        .set(std::time::Duration::from_secs(6))
        .expect("unset until now");
    connector::connect_one(
        Arc::clone(&stub.entry),
        Arc::clone(&stub.manager),
        std::time::Duration::from_secs(7),
    )
    .await;
    assert!(
        matches!(stub.entry.state().await, ServerState::Failed { .. }),
        "{:?}",
        stub.entry.state().await.label()
    );
    assert!(
        !stub
            .entry
            .legacy_era
            .load(std::sync::atomic::Ordering::Relaxed),
        "a handshake the bound cut is no verdict"
    );

    stub.write_state(serde_json::json!({"tools": ["search"]}));
    let service = connector::connect_server(&stub.entry)
        .await
        .expect("the next connect");
    assert_eq!(
        service
            .peer()
            .peer_info()
            .map(|info| info.protocol_version.to_string())
            .as_deref(),
        Some("2026-07-28"),
        "the next connect probed again and found a modern server"
    );
    assert_eq!(
        stub.sent("server/discover"),
        2,
        "{:?}",
        stub.logged_methods()
    );
    drop(service);
}

/// A modern server may end the stream it was asked for, as one about to restart does, and a
/// proxy may cut the long request it rides on; the connection stands either way, and the
/// server sends nothing again until asked, so Meka asks again and the changes keep arriving.
#[cfg(unix)]
#[tokio::test]
async fn a_stream_the_server_ends_is_opened_again_while_the_connection_lives() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    stub.connect().await;
    assert!(
        eventually(std::time::Duration::from_secs(5), async || stub
            .sent("subscriptions/listen")
            == 1)
        .await,
        "{:?}",
        stub.logged_methods()
    );

    stub.write_state(serde_json::json!({
        "tools": ["search"],
        "notify": {"seq": 1, "end_streams": true}
    }));
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .sent("subscriptions/listen")
            == 2)
        .await,
        "no stream was opened in place of the one the server ended: {:?}",
        stub.logged_methods()
    );

    stub.write_state(serde_json::json!({
        "tools": ["search", "create_page"],
        "notify": {"seq": 2, "tools_list_changed": true}
    }));
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .registry
            .get("mcp__stub__create_page")
            .is_some())
        .await,
        "the change after the server's end never arrived: {:?}",
        stub.logged_methods()
    );
    assert!(
        matches!(stub.entry.state().await, ServerState::Connected { .. }),
        "the connection stood throughout"
    );
}

/// The subscribe and unsubscribe tools reach the server the model named through its entry:
/// each changes the set, sends what the era calls for, and answers in its own words.
#[cfg(unix)]
#[tokio::test]
async fn the_subscription_tools_reach_the_server_the_model_named() {
    use meka_base::conversation::ToolResultContent;

    use crate::tools::{Tool, ToolContext};

    fn text_of(output: &crate::tools::ToolOutput) -> String {
        output
            .content
            .iter()
            .filter_map(|block| match block {
                ToolResultContent::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    let stub = StubServer::prepare(serde_json::json!({
        "tools": [], "resources": ["file:///a"]
    }))
    .await;
    stub.connect().await;
    let scope = Arc::new(crate::tools::ToolScope::new(
        Vec::<String>::new(),
        Vec::<String>::new(),
    ));
    let arguments = serde_json::json!({"server": "stub", "uri": "file:///a"});

    let subscribe = crate::tools::mcp_resources::SubscribeMcpResourceTool {
        manager: Arc::clone(&stub.manager),
        tool_scope: Arc::clone(&scope),
    };
    let output = subscribe
        .execute(
            arguments.clone(),
            ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("subscribed");
    assert!(
        text_of(&output).contains("subscribed to 'file:///a' on server 'stub'"),
        "{}",
        text_of(&output)
    );
    assert_eq!(stub.entry.subscriptions.uris(), vec!["file:///a"]);

    let unsubscribe = crate::tools::mcp_resources::UnsubscribeMcpResourceTool {
        manager: Arc::clone(&stub.manager),
        tool_scope: Arc::clone(&scope),
    };
    let output = unsubscribe
        .execute(arguments, ToolContext::for_test(CancellationToken::new()))
        .await
        .expect("unsubscribed");
    assert!(
        text_of(&output).contains("unsubscribed from 'file:///a' on server 'stub'"),
        "{}",
        text_of(&output)
    );
    assert!(stub.entry.subscriptions.uris().is_empty());
    assert!(
        eventually(std::time::Duration::from_secs(5), async || stub
            .sent("subscriptions/listen")
            == 3)
        .await,
        "one stream at connect and one per change: {:?}",
        stub.logged_methods()
    );
}
