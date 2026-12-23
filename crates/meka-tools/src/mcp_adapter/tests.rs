use meka_base::config::{McpServerConfig, McpTransport};
#[cfg(unix)]
use meka_mcp::testing::eventually;
use meka_mcp::{McpClientContext, ServerState, testing::pending_entry};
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

/// What a remote call tells as it runs, its progress and the notice of a prompt declined for the
/// person, goes to the events of the tool call that runs it.
#[tokio::test]
async fn a_remote_call_tells_the_events_of_the_tool_call_that_runs_it() {
    let told = Arc::new(meka_base::ports::testing::Recorder::new());
    let remote = call_context(ToolContext {
        events: told.clone(),
        ..ToolContext::for_test(tokio_util::sync::CancellationToken::new())
    });
    remote
        .events
        .emit(meka_base::ports::EngineEvent::Notice(
            meka_base::ports::Notice::info("probe"),
        ))
        .await;
    assert_eq!(told.events().len(), 1, "{:?}", told.events());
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
/// passed through as "no arguments".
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
/// The gate in `meka_agent` refuses a tool at `workspace` when it both exceeds the level and
/// `runs_outside_confinement()`. The trait default is the *permissive* answer (`false`), so the
/// three-line override on `McpToolAdapter` is the only thing making a real MCP call qualify --
/// delete it and the gate never fires, and `workspace` forwards unannotated calls to a server
/// process Meka spawns but does not sandbox.
///
/// The agent-side test builds its own fixture tool with its own override, so it exercises the
/// gate's logic and never touches the adapter that feeds it.
#[test]
fn an_mcp_tool_reports_itself_as_running_outside_confinement() {
    use crate::Tool;

    let adapter = crate::mcp_adapter::McpToolAdapter::new(Arc::new(McpTool::for_test(
        "mcp__demo__do_thing".to_string(),
        "do_thing".to_string(),
        "does a thing".to_string(),
        serde_json::json!({"type": "object"}),
        Permission::Read,
        pending_entry("demo", McpTransport::Stdio),
    )));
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
/// Deliberately not a `#[cfg(test)]` construction of an adapter: on `serve` and `acp` the *path*
/// is what can break, so this drives `connect_one` against a live stdio peer with no registry
/// attached at discovery time, which is the ordering both hosts use.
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
            "{}/../meka-mcp/tests/fixtures/mcp_stub_server.py",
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
    let entry = manager
        .server_entry("notion")
        .expect("the configured entry");

    // No registry attached yet: `Assembly::build` starts the connector before any session
    // exists, so this is the ordering in which the marks could vanish.
    meka_mcp::testing::connect_one(
        Arc::clone(&entry),
        Arc::clone(&manager),
        std::time::Duration::from_secs(20),
    )
    .await;

    let registry = crate::ToolRegistry::new();
    let _subscription =
        crate::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;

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
                "{}/../meka-mcp/tests/fixtures/mcp_stub_server.py",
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
        let entry = manager
            .server_entry("notion")
            .expect("the configured entry");
        meka_mcp::testing::connect_one(
            Arc::clone(&entry),
            Arc::clone(&manager),
            std::time::Duration::from_secs(20),
        )
        .await;
        let registry = crate::ToolRegistry::new();
        let _subscription =
            crate::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;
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
/// expected to list, so a server redeployed with a tool dropped would keep being advertised for
/// the life of the process and one added would never be learned.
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
            "{}/../meka-mcp/tests/fixtures/mcp_stub_server.py",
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
    let registry = crate::ToolRegistry::new();
    let _subscription =
        crate::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;
    let entry = manager.server_entry("stub").expect("the configured entry");

    meka_mcp::testing::connect_one(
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
        if entry.needs_reconnect_for_test().await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        entry.needs_reconnect_for_test().await,
        "the stub was supposed to exit and close the transport"
    );

    entry
        .reconnect_for_test(&tokio_util::sync::CancellationToken::new())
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
    let registry = crate::ToolRegistry::new();
    let _subscription =
        crate::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;

    // The sharing a `try_unwrap` would lose to.
    assert!(
        Arc::strong_count(&manager) > 1,
        "the manager must be shared for this test to mean anything"
    );

    // Runs anyway. That this compiles at all is half the guard: the shutdown taking `&self` is
    // what makes it reachable, and a change to `self` would fail here rather than silently
    // skipping the close at runtime.
    manager.shutdown_within(meka_mcp::SHUTDOWN_BUDGET).await;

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
    use crate::ToolRegistry;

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
    crate::mcp_adapter::install_on_worker_registry(
        &manager,
        &registry,
        &crate::ServerListings::default(),
    );

    let tool_load = registry.get("tool_load").expect("tool_load registered");
    let output = tool_load
        .execute(
            serde_json::json!({"name": "mcp__ida__decompile"}),
            crate::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
        )
        .await
        .expect("tool_load returns Ok with an error payload");
    let text = format!("{:?}", output.content);
    assert!(text.contains("ida"), "{text}");
    assert!(!text.contains("not registered"), "{text}");

    // The same reason is what the dispatch door asks the registry for when the model calls the
    // tool outright instead of loading it: a sub-agent has no manager of its own.
    let from_registry = registry.server_reason("mcp__ida__decompile").await;
    assert!(from_registry.is_some_and(|reason| reason.contains("ida")));
}

/// A server's state is told of a name that found nothing only where it is the reason. A worker
/// denied the server is not told the server exists, by `tool_load` as by the dispatch door, which
/// ask one function.
#[tokio::test]
async fn a_server_s_state_is_told_of_no_name_the_scope_denies() {
    use crate::{ToolRegistry, ToolScope};

    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("dead")],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let load = |registry: &ToolRegistry| {
        let tool_load = registry.get("tool_load").expect("tool_load registered");
        async move {
            tool_load
                .execute(
                    serde_json::json!({"name": "mcp__dead__x"}),
                    crate::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
                )
                .await
                .expect("tool_load answers")
                .text_content()
        }
    };

    let admitted = ToolRegistry::new();
    admitted.register_load_tool_for_test();
    crate::mcp_adapter::install_on_worker_registry(
        &manager,
        &admitted,
        &crate::ServerListings::default(),
    );
    assert!(
        load(&admitted).await.contains("MCP server 'dead'"),
        "the premise: a scope that admits the server is told"
    );

    let denied = ToolRegistry::new_with_filter_and_scope(
        meka_base::config::BuiltinToolFilter::default(),
        ToolScope::new(vec!["dead".to_string()], Vec::new()),
    );
    denied.register_load_tool_for_test();
    crate::mcp_adapter::install_on_worker_registry(
        &manager,
        &denied,
        &crate::ServerListings::default(),
    );
    assert_eq!(denied.server_reason("mcp__dead__x").await, None);
    let said = load(&denied).await;
    assert!(
        said.contains("'mcp__dead__x' is not registered") && !said.contains("MCP server"),
        "{said}"
    );
}

/// `tool_load` is the path a model actually takes: the tool is absent from its catalog, so
/// it reaches for the documented way to load a deferred tool first.
#[tokio::test]
async fn load_tool_explains_an_unconnected_server() {
    use crate::ToolRegistry;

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
        crate::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;

    let tool_load = registry.get("tool_load").expect("tool_load registered");
    let output = tool_load
        .execute(
            serde_json::json!({"name": "mcp__ida__decompile"}),
            crate::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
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
/// server is connected yet, and its parent hands it no server's tool.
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

    let registry = crate::ToolRegistry::new();
    crate::mcp_adapter::install_on_worker_registry(
        &manager,
        &registry,
        &crate::ServerListings::default(),
    );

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

    let registry = crate::ToolRegistry::new();
    crate::mcp_adapter::install_on_worker_registry(
        &manager,
        &registry,
        &crate::ServerListings::default(),
    );

    assert!(
        registry.get("mcp_resource_list").is_none(),
        "no MCP meta-tools should land on the registry when no servers configured"
    );
}

/// A sub-agent's registry takes the servers' tools its parent's registry holds, each deferred or
/// not as there, whatever the state of their servers, and none of a server its own scope denies.
#[tokio::test]
async fn a_worker_registry_takes_the_listings_its_parent_holds() {
    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[
            McpServerConfig::for_test("notion"),
            McpServerConfig::for_test("linear"),
        ],
        None,
        None,
        Arc::clone(&context),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let adapted = |name: &str| {
        Arc::new(crate::mcp_adapter::McpToolAdapter::new(fixture_tool(name))) as Arc<dyn Tool>
    };
    let parent = crate::ToolRegistry::new();
    parent.replace_server_tools(
        "notion",
        vec![
            adapted("mcp__notion__search"),
            adapted("mcp__notion__create_page"),
        ],
        &["mcp__notion__create_page".to_string()],
    );
    parent.replace_server_tools("linear", vec![adapted("mcp__linear__search")], &[]);

    let worker = crate::ToolRegistry::scoped_for_test(crate::ToolScope::new(
        vec!["linear".to_string()],
        Vec::new(),
    ));
    crate::mcp_adapter::install_on_worker_registry(
        &manager,
        &worker,
        &parent.server_listings_for_test(),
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
    assert!(
        worker.get("mcp__linear__search").is_none(),
        "a server the worker's scope denies"
    );
}

/// A tool with a chosen name and nothing else. An empty `Vec` to `update_server_tools` is a
/// no-op and would not exercise the propagation path at all, so the fixture has to publish
/// something distinctively named.
fn fixture_tool(name: &str) -> Arc<McpTool> {
    Arc::new(McpTool::for_test(
        name.to_string(),
        name.to_string(),
        "fixture".to_string(),
        serde_json::json!({"type": "object", "properties": {}}),
        Permission::Read,
        pending_entry("fixture", McpTransport::Stdio),
    ))
}

/// Discovery happens before any session exists on `meka serve` and `meka acp` --
/// `start_connector` runs in `Assembly::build`, `attach_registry` at `session/new` -- so a
/// deferred mark that is only pushed to the registries attached *at discovery time* reaches
/// nothing on either host. Lazy MCP loading would be silently inert there: every `mcp__*`
/// schema would ship on every request, and `tool_catalog` would call them enabled.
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
    let notion = manager
        .server_entry("notion")
        .expect("the configured entry");

    manager
        .update_server_tools_for_test(&notion, ServerTools {
            tools: vec![
                fixture_tool("mcp__notion__search"),
                fixture_tool("mcp__notion__create_page"),
            ],
            deferred: vec!["mcp__notion__create_page".to_string()],
        })
        .await;

    // Attached only now, which is the ordering both long-lived hosts actually use.
    let registry = crate::ToolRegistry::new();
    let _subscription =
        crate::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;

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

/// A registry the client writes itself, every host's but the runtime's, takes a listing at once
/// and stages nothing, so the engine's take at a round's top finds nothing there.
#[tokio::test]
async fn a_registry_the_client_writes_takes_a_listing_at_once_and_stages_nothing() {
    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("notion")],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let notion = manager
        .server_entry("notion")
        .expect("the configured entry");
    let registry = crate::ToolRegistry::new();
    let _subscription =
        crate::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;

    manager
        .update_server_tools_for_test(&notion, ServerTools {
            tools: vec![fixture_tool("mcp__notion__search")],
            deferred: Vec::new(),
        })
        .await;
    assert!(registry.get("mcp__notion__search").is_some());
    assert!(meka_base::sync::lock(&registry.staged).is_empty());
}

/// A follower takes the registry's place: it is told what the client holds and every change from
/// then on, the registry no longer is, and the follower is subscribed under an identity of its own,
/// which detaching the registry leaves alone and ending the follower ends.
#[tokio::test]
async fn a_follower_takes_the_registrys_place_until_it_is_ended() {
    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("notion")],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let notion = manager
        .server_entry("notion")
        .expect("the configured entry");
    manager
        .update_server_tools_for_test(&notion, ServerTools {
            tools: vec![fixture_tool("mcp__notion__search")],
            deferred: Vec::new(),
        })
        .await;
    let registry = crate::ToolRegistry::new();
    let _attached = crate::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;
    let told = Arc::new(std::sync::Mutex::new(Vec::new()));
    let following = crate::mcp_adapter::attach_session_follower(&manager, &registry, {
        let told = Arc::clone(&told);
        move |server: &str, tools: &ServerTools| {
            let names = tools.tools.iter().map(|tool| tool.namespaced_name.clone());
            meka_base::sync::lock(&told).push((server.to_string(), names.collect::<Vec<_>>()));
        }
    })
    .await;
    assert_eq!(
        manager.observers_for_test().await,
        1,
        "the follower alone follows"
    );
    assert_eq!(*meka_base::sync::lock(&told), vec![(
        "notion".to_string(),
        vec!["mcp__notion__search".to_string()]
    )]);

    manager
        .update_server_tools_for_test(&notion, ServerTools {
            tools: vec![fixture_tool("mcp__notion__create_page")],
            deferred: Vec::new(),
        })
        .await;
    assert_eq!(
        meka_base::sync::lock(&told).len(),
        2,
        "every change is told"
    );
    assert!(
        registry.get("mcp__notion__create_page").is_none()
            && registry.get("mcp__notion__search").is_some(),
        "the client writes the registry no longer"
    );

    crate::mcp_adapter::detach_session_registry(&manager, &registry).await;
    assert_eq!(
        manager.observers_for_test().await,
        1,
        "the registry's identity is not the follower's"
    );
    following.end(&manager).await;
    assert_eq!(manager.observers_for_test().await, 0);
}

/// At the swap there is no moment when neither follows: the follower is subscribed, and told what
/// the client holds, while the registry's own subscription still stands, ended only after.
#[tokio::test]
async fn a_follower_is_subscribed_before_the_registrys_own_subscription_ends() {
    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("notion")],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let notion = manager
        .server_entry("notion")
        .expect("the configured entry");
    manager
        .update_server_tools_for_test(&notion, ServerTools {
            tools: vec![fixture_tool("mcp__notion__search")],
            deferred: Vec::new(),
        })
        .await;
    let registry = crate::ToolRegistry::new();
    let _attached = crate::mcp_adapter::attach_session_registry(&manager, registry.clone()).await;
    let subscribed_when_told = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _following = crate::mcp_adapter::attach_session_follower(&manager, &registry, {
        let (subscribed_when_told, manager) =
            (Arc::clone(&subscribed_when_told), Arc::clone(&manager));
        // The replay runs on this task inside `subscribe`, holding no lock of the observers, so
        // their count is read there at once: it is what stands between the swap's two steps.
        move |_: &str, _: &ServerTools| {
            let subscribed = futures::executor::block_on(manager.observers_for_test());
            meka_base::sync::lock(&subscribed_when_told).push(subscribed);
        }
    })
    .await;
    assert_eq!(
        *meka_base::sync::lock(&subscribed_when_told),
        vec![2],
        "both followed while the follower was told what the client holds"
    );
    assert_eq!(manager.observers_for_test().await, 1);
}

/// `update_server_tools` racing against `attach_registry` must not lose updates: every
/// published tool list must reach every session that attaches before or during the publish,
/// with no silent miss window. [`McpClientManager::subscribe`] pushes before it replays, since
/// a "read snapshot → push registry" order would let updates land in the gap.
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
    let registries: Vec<crate::ToolRegistry> = (0..registry_count)
        .map(|_| crate::ToolRegistry::new())
        .collect();

    // Each updater publishes one tool named mcp__<server>__ping.
    let mut update_handles = Vec::new();
    for name in &server_names {
        let manager = Arc::clone(&manager);
        let name = name.clone();
        update_handles.push(tokio::spawn(async move {
            let entry = manager.server_entry(&name).expect("the configured entry");
            manager
                .update_server_tools_for_test(&entry, ServerTools {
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
            crate::mcp_adapter::attach_session_registry(&manager, registry).await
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
        .tools_snapshot_for_test()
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

/// The MCP client's stub server with a registry attached, the way a session attaches one.
#[cfg(unix)]
struct StubServer {
    stub: meka_mcp::testing::StubServer,
    registry: crate::ToolRegistry,
    _subscription: crate::mcp_adapter::McpSubscription,
}

#[cfg(unix)]
impl StubServer {
    async fn prepare(state: serde_json::Value) -> Self {
        let stub = meka_mcp::testing::StubServer::prepare(state).await;
        let registry = crate::ToolRegistry::new();
        let subscription =
            crate::mcp_adapter::attach_session_registry(&stub.manager, registry.clone()).await;
        Self {
            stub,
            registry,
            _subscription: subscription,
        }
    }
}

#[cfg(unix)]
impl std::ops::Deref for StubServer {
    type Target = meka_mcp::testing::StubServer;

    fn deref(&self) -> &Self::Target {
        &self.stub
    }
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
        modern.entry.instructions_for_test().as_deref(),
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
    assert_eq!(
        legacy.entry.instructions_for_test().as_deref(),
        Some("legacy")
    );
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
    let mut required = McpServerConfig::clone(&stub.entry.config_for_test());
    required.required = Some(true);
    stub.entry.set_config_for_test(required);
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
    meka_mcp::testing::retry_until_connected(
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

    use crate::Tool;

    fn text_of(output: &crate::ToolOutput) -> String {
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
    let scope = Arc::new(crate::ToolScope::new(
        Vec::<String>::new(),
        Vec::<String>::new(),
    ));
    let arguments = serde_json::json!({"server": "stub", "uri": "file:///a"});

    let subscribe = crate::mcp_resources::SubscribeMcpResourceTool {
        manager: Arc::clone(&stub.manager),
        tool_scope: Arc::clone(&scope),
    };
    let session = uuid::Uuid::new_v4();
    let output = subscribe
        .execute(arguments.clone(), in_session(session))
        .await
        .expect("subscribed");
    assert!(
        text_of(&output).contains("subscribed to 'file:///a' on server 'stub'"),
        "{}",
        text_of(&output)
    );
    assert_eq!(stub.entry.subscribed_uris_for_test(), vec!["file:///a"]);

    let unsubscribe = crate::mcp_resources::UnsubscribeMcpResourceTool {
        manager: Arc::clone(&stub.manager),
        tool_scope: Arc::clone(&scope),
    };
    let output = unsubscribe
        .execute(arguments, in_session(session))
        .await
        .expect("unsubscribed");
    assert!(
        text_of(&output).contains("unsubscribed from 'file:///a' on server 'stub'"),
        "{}",
        text_of(&output)
    );
    assert!(stub.entry.subscribed_uris_for_test().is_empty());
    assert!(
        eventually(std::time::Duration::from_secs(5), async || stub
            .sent("subscriptions/listen")
            == 3)
        .await,
        "one stream at connect and one per change: {:?}",
        stub.logged_methods()
    );
}

/// A call made in `session`, with nobody attending.
#[cfg(unix)]
fn in_session(session: uuid::Uuid) -> ToolContext {
    ToolContext {
        session_id: Some(session),
        ..ToolContext::for_test(CancellationToken::new())
    }
}

/// An unsubscribe from a session that holds no subscription to the resource is refused naming
/// it, and the session that holds it keeps it: one session cannot end another's.
#[cfg(unix)]
#[tokio::test]
async fn an_unsubscribe_from_a_session_that_holds_nothing_is_refused_naming_the_resource() {
    use crate::Tool;

    let stub = StubServer::prepare(serde_json::json!({
        "tools": [], "resources": ["file:///a"]
    }))
    .await;
    stub.connect().await;
    let scope = Arc::new(crate::ToolScope::new(
        Vec::<String>::new(),
        Vec::<String>::new(),
    ));
    let arguments = serde_json::json!({"server": "stub", "uri": "file:///a"});
    let holder = uuid::Uuid::new_v4();
    crate::mcp_resources::SubscribeMcpResourceTool {
        manager: Arc::clone(&stub.manager),
        tool_scope: Arc::clone(&scope),
    }
    .execute(arguments.clone(), in_session(holder))
    .await
    .expect("subscribed");

    let refused = crate::mcp_resources::UnsubscribeMcpResourceTool {
        manager: Arc::clone(&stub.manager),
        tool_scope: Arc::clone(&scope),
    }
    .execute(arguments, in_session(uuid::Uuid::new_v4()))
    .await
    .expect_err("refused");
    assert_eq!(
        refused.to_string(),
        "tool execution error: mcp_resource_unsubscribe: this session holds no subscription to \
         'file:///a' on server 'stub'"
    );
    assert_eq!(stub.entry.subscribed_uris_for_test(), vec!["file:///a"]);
    assert_eq!(
        stub.manager.subscription_holders(),
        std::collections::BTreeSet::from([holder])
    );
}

/// A call through an adapter that still holds a server's entry once the server is taken out, as a
/// call in the round in flight or a detached one does, is told what took it out: a removal from the
/// configuration, a restart under a new entry, Meka shutting down. "Disabled in config" would name
/// a setting the configuration does not have.
#[cfg(unix)]
#[tokio::test]
async fn a_call_on_a_server_taken_out_is_told_what_took_it_out() {
    for (ending, told) in [
        ("removal", "was removed from the configuration"),
        ("restart", "was restarted; make the call again"),
        ("shutdown", "is shutting down"),
    ] {
        let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
        stub.connect().await;
        let adapter = stub
            .registry
            .get("mcp__stub__search")
            .expect("the server's tool");
        // A restarted server that has listed its tools takes the call made again, so the one
        // restarted here answers nothing and lists nothing.
        stub.write_state(serde_json::json!({"tools": ["search"], "mute": true}));
        match ending {
            "removal" => stub.manager.remove_server("stub").await.expect("removed"),
            "restart" => {
                let config = McpServerConfig::clone(&stub.entry.configured());
                stub.manager
                    .replace_server(&config, stub.entry.credential_generation)
                    .await
                    .expect("restarted");
            }
            _ => {
                stub.manager
                    .shutdown_within(meka_mcp::SHUTDOWN_BUDGET)
                    .await
            }
        }
        let refused = adapter
            .execute(
                serde_json::json!({}),
                ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect_err("refused");
        assert_eq!(
            refused.to_string(),
            format!("MCP connection error: stub: {told}"),
            "{ending}"
        );
        stub.manager
            .shutdown_within(meka_mcp::SHUTDOWN_BUDGET)
            .await;
    }
}

/// A sub-agent's registry follows no listing, and its call once the server has been restarted
/// goes to the tool the restarted server lists under the same name, where the level that admitted
/// it covers that tool's: so the call made again, as the refusal of a restart says to, reaches the
/// server, and one whose restart raised the tool's permission is refused without reaching it.
#[cfg(unix)]
#[tokio::test]
async fn a_worker_s_call_made_again_after_its_server_restarts_reaches_the_restarted_server() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    stub.connect().await;
    let restart = async |permission: Permission| {
        let mut config = McpServerConfig::clone(
            &stub
                .manager
                .server_entry("stub")
                .expect("held")
                .configured(),
        );
        config.permission = Some(permission);
        let fresh = stub
            .manager
            .replace_server(&config, stub.entry.credential_generation)
            .await
            .expect("restarted");
        assert!(
            eventually(std::time::Duration::from_secs(20), async || matches!(
                fresh.state().await,
                ServerState::Connected { .. }
            ) && stub
                .registry
                .get("mcp__stub__search")
                .is_some())
            .await,
            "the restarted server never listed its tools"
        );
    };
    restart(Permission::Read).await;
    let worker = crate::ToolRegistry::new();
    crate::mcp_adapter::install_on_worker_registry(
        &stub.manager,
        &worker,
        &stub.registry.server_listings_for_test(),
    );
    let adapter = worker.get("mcp__stub__search").expect("the worker's tool");
    assert_eq!(adapter.required_permission(), Permission::Read);
    let call = async || {
        adapter
            .execute(
                serde_json::json!({}),
                ToolContext::for_test(CancellationToken::new()),
            )
            .await
    };

    restart(Permission::Read).await;
    let made_again = call()
        .await
        .expect("the call made again reaches the restarted server");
    assert_eq!(
        made_again.text_content(),
        "search ran",
        "{:?}",
        stub.logged_methods()
    );
    assert_eq!(stub.sent("tools/call"), 1);

    restart(Permission::Unrestricted).await;
    let refused = call()
        .await
        .expect_err("a restart that raised the tool's level is refused");
    assert_eq!(
        refused.to_string(),
        "MCP connection error: stub: was restarted, and 'mcp__stub__search' now requires \
         `unrestricted`"
    );
    assert_eq!(
        stub.sent("tools/call"),
        1,
        "the refused call reached the server"
    );
    stub.manager
        .shutdown_within(meka_mcp::SHUTDOWN_BUDGET)
        .await;
}

/// A call through a tool its server has listed again since meets the listing as it stands, the
/// server's entry still the one held: a policy put in place on the running server reaches a
/// registry that follows no listing at its next call. The call goes on where the tool is listed no
/// higher, admitted at the level the registry holds it at, and is refused by its start step,
/// without reaching the server, once the tool needs more than that level, and once the server
/// offers it no longer.
#[cfg(unix)]
#[tokio::test]
async fn a_call_through_a_tool_listed_again_since_meets_the_listing_as_it_stands() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    stub.connect().await;
    let configured = McpServerConfig::clone(
        &stub
            .manager
            .server_entry("stub")
            .expect("held")
            .configured(),
    );
    let relist = async |change: fn(&mut McpServerConfig)| {
        let mut config = configured.clone();
        change(&mut config);
        let kept = stub
            .manager
            .reconfigure_server(&config)
            .await
            .expect("reconfigured");
        assert!(kept, "the premise: the server's entry stands");
    };
    relist(|config| config.permission = Some(Permission::Read)).await;
    let worker = crate::ToolRegistry::new();
    crate::mcp_adapter::install_on_worker_registry(
        &stub.manager,
        &worker,
        &stub.registry.server_listings_for_test(),
    );
    let adapter = worker.get("mcp__stub__search").expect("the worker's tool");
    let call = async || match adapter
        .execute(
            serde_json::json!({}),
            ToolContext::for_test(CancellationToken::new()),
        )
        .await
    {
        Ok(output) => output.text_content(),
        Err(error) => error.to_string(),
    };

    relist(|config| config.permission = Some(Permission::None)).await;
    assert_eq!(call().await, "search ran");
    assert_eq!(adapter.required_permission(), Permission::Read);

    relist(|config| config.permission = Some(Permission::Unrestricted)).await;
    assert_eq!(
        call().await,
        "MCP connection error: stub: 'mcp__stub__search' now requires `unrestricted`"
    );
    let started = adapter
        .as_detachable()
        .expect("an MCP tool's call can run in the background")
        .start(
            serde_json::json!({}),
            &ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert_eq!(
        started.err().map(|refusal| refusal.to_string()).as_deref(),
        Some("MCP connection error: stub: 'mcp__stub__search' now requires `unrestricted`"),
        "the refusal is the start's, so a call in the background leaves no task"
    );

    relist(|config| {
        config.permission = Some(Permission::Read);
        config.disabled_tools = Some(vec!["search".to_string()]);
    })
    .await;
    assert_eq!(
        call().await,
        "MCP connection error: stub: no longer offers 'mcp__stub__search'"
    );
    assert_eq!(
        stub.sent("tools/call"),
        1,
        "a refused call reached the server"
    );
    stub.manager
        .shutdown_within(meka_mcp::SHUTDOWN_BUDGET)
        .await;
}

/// A sub-agent's call once a restart has left no tool of its name is told why in the words of the
/// server as it now stands, a listing without the tool, the state it was restarted into or its
/// removal, never to make the call again: the call made again would meet the same entry taken
/// out, every time.
#[cfg(unix)]
#[tokio::test]
async fn a_worker_s_call_after_a_restart_that_left_no_tool_of_its_name_says_why() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    stub.connect().await;
    let worker = crate::ToolRegistry::new();
    crate::mcp_adapter::install_on_worker_registry(
        &stub.manager,
        &worker,
        &stub.registry.server_listings_for_test(),
    );
    let adapter = worker.get("mcp__stub__search").expect("the worker's tool");
    let call = async || match adapter
        .execute(
            serde_json::json!({}),
            ToolContext::for_test(CancellationToken::new()),
        )
        .await
    {
        Ok(output) => output.text_content(),
        Err(error) => error.to_string(),
    };
    let configured = McpServerConfig::clone(
        &stub
            .manager
            .server_entry("stub")
            .expect("held")
            .configured(),
    );

    // Restarted under a policy that lists the tool no longer.
    let fresh = stub
        .manager
        .replace_server(
            &McpServerConfig {
                disabled_tools: Some(vec!["search".to_string()]),
                ..configured.clone()
            },
            stub.entry.credential_generation,
        )
        .await
        .expect("restarted");
    assert!(
        eventually(std::time::Duration::from_secs(20), async || matches!(
            fresh.state().await,
            ServerState::Connected { .. }
        ) && stub
            .manager
            .tools_snapshot_for_test()
            .read()
            .await
            .contains_key("stub"))
        .await,
        "the restarted server never listed its tools"
    );
    assert_eq!(
        call().await,
        "MCP connection error: stub: was restarted, and no longer offers 'mcp__stub__search'"
    );

    // Restarted disabled.
    let disabled = stub
        .manager
        .replace_server(
            &McpServerConfig {
                disabled: Some(true),
                ..configured
            },
            stub.entry.credential_generation,
        )
        .await
        .expect("restarted");
    assert!(matches!(disabled.state().await, ServerState::Disabled));
    assert_eq!(
        call().await,
        "MCP connection error: stub: is disabled in config"
    );

    // Removed.
    stub.manager.remove_server("stub").await.expect("removed");
    assert_eq!(
        call().await,
        "MCP connection error: stub: was removed from the configuration"
    );
    assert_eq!(stub.sent("tools/call"), 0, "no call reached the server");
    stub.manager
        .shutdown_within(meka_mcp::SHUTDOWN_BUDGET)
        .await;
}

/// A sub-agent's call once a restart lists another tool of the server under its tool's name is
/// refused without reaching the server: the two share only the name Meka makes of theirs, and the
/// call was made for the one offered no longer.
#[cfg(unix)]
#[tokio::test]
async fn a_worker_s_call_after_a_restart_reaches_no_other_tool_listed_under_its_name() {
    // Both sanitize to `do_it`, which the first listed takes.
    let stub = StubServer::prepare(serde_json::json!({"tools": ["do it", "do.it"]})).await;
    stub.connect().await;
    let worker = crate::ToolRegistry::new();
    crate::mcp_adapter::install_on_worker_registry(
        &stub.manager,
        &worker,
        &stub.registry.server_listings_for_test(),
    );
    let adapter = worker.get("mcp__stub__do_it").expect("the worker's tool");
    let configured = McpServerConfig::clone(
        &stub
            .manager
            .server_entry("stub")
            .expect("held")
            .configured(),
    );

    stub.manager
        .replace_server(
            &McpServerConfig {
                disabled_tools: Some(vec!["do it".to_string()]),
                ..configured
            },
            stub.entry.credential_generation,
        )
        .await
        .expect("restarted");
    assert!(
        eventually(std::time::Duration::from_secs(20), async || stub
            .manager
            .tool_by_name("mcp__stub__do_it")
            .await
            .is_some_and(|tool| tool.raw_name() == "do.it"))
        .await,
        "the premise: the restarted server lists another tool under the name"
    );
    let refused = adapter
        .execute(
            serde_json::json!({}),
            ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a call made for a tool offered no longer");
    assert_eq!(
        refused.to_string(),
        "MCP connection error: stub: was restarted, and no longer offers 'mcp__stub__do_it'"
    );
    assert_eq!(stub.sent("tools/call"), 0, "the call reached the server");
    stub.manager
        .shutdown_within(meka_mcp::SHUTDOWN_BUDGET)
        .await;
}
