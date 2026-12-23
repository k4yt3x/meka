#[cfg(unix)]
use super::testing::{OnTerm, StubServer, eventually};
use super::{
    testing::{pending_entry, pending_entry_for},
    *,
};

fn annotations_with_read_only_hint(hint: Option<bool>) -> rmcp::model::ToolAnnotations {
    // `ToolAnnotations` is `#[non_exhaustive]`; use the builder.
    let mut annotations = rmcp::model::ToolAnnotations::new();
    annotations.read_only_hint = hint;
    annotations
}

#[test]
fn resolve_tool_permission_prefers_per_tool_override() {
    let mut server = McpServerConfig::for_test("s");
    server.permission = Some(Permission::Unrestricted);
    let mut per_tool = std::collections::HashMap::new();
    per_tool.insert("search".to_string(), Permission::Read);
    server.tool_permissions = Some(per_tool);

    // Per-tool override wins even when both the server default AND the server's hint disagree.
    let annotations = annotations_with_read_only_hint(Some(false));
    let resolved = resolve_tool_permission(
        "search",
        Some(&annotations),
        &server,
        Some(Permission::Unrestricted),
    );
    assert_eq!(resolved, Permission::Read);
}

#[test]
fn resolve_tool_permission_falls_through_to_server_level() {
    let mut server = McpServerConfig::for_test("s");
    server.permission = Some(Permission::Read);
    // Server level beats the hint.
    let annotations = annotations_with_read_only_hint(Some(false));
    let resolved = resolve_tool_permission(
        "any",
        Some(&annotations),
        &server,
        Some(Permission::Unrestricted),
    );
    assert_eq!(resolved, Permission::Read);
}

#[test]
fn resolve_tool_permission_honors_read_only_hint() {
    let server = McpServerConfig::for_test("s");
    // readOnlyHint = true → Read, even though the global default would otherwise be
    // Unrestricted.
    let annotations = annotations_with_read_only_hint(Some(true));
    let resolved = resolve_tool_permission(
        "search",
        Some(&annotations),
        &server,
        Some(Permission::Unrestricted),
    );
    assert_eq!(resolved, Permission::Read);

    // readOnlyHint = false → Unrestricted, even though the global default is the lenient Read.
    let annotations = annotations_with_read_only_hint(Some(false));
    let resolved = resolve_tool_permission(
        "write-page",
        Some(&annotations),
        &server,
        Some(Permission::Read),
    );
    assert_eq!(resolved, Permission::Unrestricted);
}

/// The advertised-tool bound is a residency bound: the list is held per session and re-sent in
/// every request's tools array, so an unbounded one is a per-turn cost, not a one-off.
#[test]
fn an_over_advertising_server_is_capped_at_the_tool_ceiling() {
    let under: Vec<usize> = (0..MAX_MCP_TOOLS_PER_SERVER).collect();
    assert_eq!(
        cap_listing(under, MAX_MCP_TOOLS_PER_SERVER, "tools", "s").len(),
        MAX_MCP_TOOLS_PER_SERVER,
        "a server exactly at the ceiling keeps everything"
    );

    let over: Vec<usize> = (0..MAX_MCP_TOOLS_PER_SERVER + 250).collect();
    let capped = cap_listing(over, MAX_MCP_TOOLS_PER_SERVER, "tools", "s");
    assert_eq!(capped.len(), MAX_MCP_TOOLS_PER_SERVER);
    assert_eq!(
        capped.first().copied(),
        Some(0),
        "the kept ones are the first, not an arbitrary slice"
    );
}

/// A server that offers a next page forever is read only until its listing is past its cap, a
/// page at a time, and the listing keeps the cap: its tools, its resources and its prompts alike.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_keeps_offering_pages_is_read_only_to_its_listing_s_cap() {
    let page = 1000;
    let stub = StubServer::prepare(serde_json::json!({"endless_pages": page})).await;
    stub.connect().await;
    assert_eq!(
        stub.manager
            .tools_snapshot
            .read()
            .await
            .get("stub")
            .map(|tools| tools.tools.len()),
        Some(MAX_MCP_TOOLS_PER_SERVER),
        "{}",
        stub.entry.state().await.label()
    );
    assert_eq!(
        stub.sent("tools/list"),
        1,
        "a page past the cap ends the reading"
    );

    let cancellation = CancellationToken::new();
    let resources = list_resources(&stub.entry, &cancellation)
        .await
        .expect("listed");
    assert_eq!(resources.len(), MAX_MCP_LISTED_PER_SERVER);
    let prompts = list_prompts(&stub.entry, &cancellation)
        .await
        .expect("listed");
    assert_eq!(prompts.len(), MAX_MCP_LISTED_PER_SERVER);
    let pages = MAX_MCP_LISTED_PER_SERVER / page + 1;
    assert_eq!(
        (stub.sent("resources/list"), stub.sent("prompts/list")),
        (pages, pages),
        "the cap and one page are read"
    );
}

/// `trust_read_only_hint = false` is the knob that keeps an unsandboxed MCP tool out of the
/// `read` tier on a server whose self-classification the user does not accept. Without it, a
/// server advertising `readOnlyHint: true` for a tool that in fact writes gets to write while
/// Meka sits at `read`, because MCP tools run in the server's process with no sandbox.
#[test]
fn a_declined_read_only_hint_cannot_reach_the_read_tier() {
    let mut server = McpServerConfig::for_test("s");
    server.trust_read_only_hint = Some(false);
    let annotations = annotations_with_read_only_hint(Some(true));

    // Every global default, including the two that are themselves at or below `read`.
    //
    // Those two are the whole point. With `default_permission = "read"`, sending a refused hint
    // back to `Read` is bit-for-bit what trusting it would do, so the knob would change nothing
    // but a label. `"none"` is worse: a required level of `None` is permitted at every tier,
    // so the tool would run even at `--permission none`.
    for default in [
        Some(Permission::Unrestricted),
        Some(Permission::Read),
        Some(Permission::None),
        None,
    ] {
        let resolved = resolve_tool_permission("search", Some(&annotations), &server, default);
        assert_eq!(
            resolved,
            Permission::Unrestricted,
            "a declined hint must reach the strict fallback whatever the global default is, \
                 but with {default:?} it resolved to {resolved}"
        );
    }
}

/// The knob is per-server, so it has to beat the global default; the per-server *overrides*
/// still beat it in turn.
///
/// Without this second half the knob would be a lockout: a distrusted server's tool could never
/// be brought back within reach of `read` at all. `tool_permissions` and `permission` are
/// checked before the hint, and they remain the documented escape hatch.
#[test]
fn an_explicit_override_still_outranks_a_declined_hint() {
    let mut server = McpServerConfig::for_test("s");
    server.trust_read_only_hint = Some(false);
    let annotations = annotations_with_read_only_hint(Some(true));

    server.tool_permissions = Some(std::collections::HashMap::from([(
        "search".to_string(),
        Permission::Read,
    )]));
    let resolved = resolve_tool_permission(
        "search",
        Some(&annotations),
        &server,
        Some(Permission::Read),
    );
    assert_eq!(
        resolved,
        Permission::Read,
        "an explicit per-tool override is how a distrusted server's tool is re-admitted"
    );
}

/// Declining the hint withholds only the direction that *lowers* the requirement. A
/// `readOnlyHint: false` can only ever raise it, so believing it costs nothing and it stays
/// honored, including the attribution, so `meka mcp tools` still explains the classification.
#[test]
fn a_declined_read_only_hint_still_honors_the_raising_direction() {
    let mut server = McpServerConfig::for_test("s");
    server.trust_read_only_hint = Some(false);
    let annotations = annotations_with_read_only_hint(Some(false));

    let (resolved, source) = resolve_tool_permission_with_source(
        "write-page",
        Some(&annotations),
        &server,
        Some(Permission::Read),
    );
    assert_eq!(resolved, Permission::Unrestricted);
    assert_eq!(source, PermissionSource::ReadOnlyHint);
}

/// Every MCP round-trip has to answer to the turn's cancellation and to a clock.
///
/// A server can accept a request and then go quiet. Awaited unconditionally, the tool call parks,
/// the turn with it, and pressing stop does not reach it either, because the token the tool was
/// handed goes unused. The resource and prompt helpers answer to both bounds, as
/// `call_tool_once` does.
#[tokio::test]
async fn an_mcp_round_trip_answers_to_cancellation_and_to_the_clock() {
    let entry = pending_entry("quiet-srv", McpTransport::Http);

    let canceled = CancellationToken::new();
    canceled.cancel();
    let outcome = bounded(&entry, "resources/read", &canceled, async {
        std::future::pending::<Result<()>>().await
    })
    .await;
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "a stopped turn must not wait on the server: {outcome:?}",
    );

    // And the clock, for a server nobody stopped waiting on.
    tokio::time::pause();
    let live = CancellationToken::new();
    let waiting = tokio::spawn({
        let entry = Arc::clone(&entry);
        async move {
            bounded(&entry, "resources/read", &live, async {
                std::future::pending::<Result<()>>().await
            })
            .await
        }
    });
    tokio::time::advance(DEFAULT_MCP_REQUEST_TIMEOUT + std::time::Duration::from_secs(1)).await;
    let outcome = waiting.await.expect("join");
    assert!(
        matches!(outcome, Err(MekaError::McpConnection { .. })),
        "an unanswered request must end: {outcome:?}",
    );
}

/// A user who sets `trust_read_only_hint = false` has to be able to see what it moved.
///
/// `meka mcp tools` reports the step that *won*, and a declined hint by definition did not, so
/// reported by that alone, a server advertising no hint at all and a server whose hint was
/// refused would both print `default_permission` and read identically, and the one place the
/// setting is observable would show nothing of it.
#[test]
fn a_declined_read_only_hint_is_reported_as_declined() {
    let offered = annotations_with_read_only_hint(Some(true));

    assert!(
        read_only_hint_was_declined(Some(&offered), PermissionSource::GlobalDefault),
        "offered and outvoted by the global default is the case this exists for",
    );
    assert!(
        read_only_hint_was_declined(Some(&offered), PermissionSource::Fallback),
        "and the same when there is no global default to fall to",
    );
    assert!(
        !read_only_hint_was_declined(Some(&offered), PermissionSource::ReadOnlyHint),
        "a hint that won was not declined",
    );
    assert!(
        !read_only_hint_was_declined(None, PermissionSource::GlobalDefault),
        "and a server that offered nothing has nothing to decline",
    );
    assert!(
        !read_only_hint_was_declined(
            Some(&annotations_with_read_only_hint(Some(false))),
            PermissionSource::GlobalDefault,
        ),
        "only the lowering direction can be declined; `false` always wins when present",
    );
}

/// Declining the hint must not also discard the user's own overrides: steps 1 and 2 sit above
/// the hint in the chain and are the documented way to make a distrusted server's tool usable.
#[test]
fn a_declined_read_only_hint_leaves_user_overrides_in_charge() {
    let mut server = McpServerConfig::for_test("s");
    server.trust_read_only_hint = Some(false);
    server.tool_permissions = Some(
        [("search".to_string(), Permission::Read)]
            .into_iter()
            .collect(),
    );
    let annotations = annotations_with_read_only_hint(Some(true));

    let (resolved, source) =
        resolve_tool_permission_with_source("search", Some(&annotations), &server, None);
    assert_eq!(resolved, Permission::Read);
    assert_eq!(source, PermissionSource::ToolOverride);
}

#[test]
fn resolve_tool_permission_falls_through_to_mcp_default() {
    let server = McpServerConfig::for_test("s");
    // No user overrides, no hint → fall through to `[mcp].default`.
    let resolved = resolve_tool_permission("any", None, &server, Some(Permission::Read));
    assert_eq!(resolved, Permission::Read);
}

#[test]
fn resolve_tool_permission_hardcoded_unrestricted_fallback() {
    let server = McpServerConfig::for_test("s");
    // Nothing configured anywhere, no hint → the hardcoded `Unrestricted` fallback.
    let resolved = resolve_tool_permission("any", None, &server, None);
    assert_eq!(resolved, Permission::Unrestricted);
}

#[test]
fn resolve_tool_permission_with_source_attributes_each_step() {
    // 1. Per-tool override.
    let mut server = McpServerConfig::for_test("s");
    let mut per_tool = std::collections::HashMap::new();
    per_tool.insert("a".to_string(), Permission::Workspace);
    server.tool_permissions = Some(per_tool);
    let (permission, source) = resolve_tool_permission_with_source("a", None, &server, None);
    assert_eq!(permission, Permission::Workspace);
    assert_eq!(source, PermissionSource::ToolOverride);

    // 2. Server-level override.
    let mut server = McpServerConfig::for_test("s");
    server.permission = Some(Permission::Read);
    let (permission, source) = resolve_tool_permission_with_source("b", None, &server, None);
    assert_eq!(permission, Permission::Read);
    assert_eq!(source, PermissionSource::ServerOverride);

    // 3. readOnlyHint fires when no user override is set.
    let server = McpServerConfig::for_test("s");
    let annotations = annotations_with_read_only_hint(Some(true));
    let (permission, source) =
        resolve_tool_permission_with_source("c", Some(&annotations), &server, None);
    assert_eq!(permission, Permission::Read);
    assert_eq!(source, PermissionSource::ReadOnlyHint);

    // 4. Global default when no hint.
    let server = McpServerConfig::for_test("s");
    let (permission, source) =
        resolve_tool_permission_with_source("d", None, &server, Some(Permission::Read));
    assert_eq!(permission, Permission::Read);
    assert_eq!(source, PermissionSource::GlobalDefault);

    // 5. Hardcoded fallback.
    let server = McpServerConfig::for_test("s");
    let (permission, source) = resolve_tool_permission_with_source("e", None, &server, None);
    assert_eq!(permission, Permission::Unrestricted);
    assert_eq!(source, PermissionSource::Fallback);
}

/// A call through a tool goes to the tool of its name its server lists now. The tool itself while
/// it is the one listed, or while nothing is listed; the one listed in its place where that is the
/// same tool of the server and needs no more; refused where that one needs more than the tool held,
/// where it is another tool of the server that sanitizes to the name, and where the server lists
/// none of the name.
#[tokio::test]
async fn a_call_through_a_tool_goes_to_the_tool_of_its_name_listed_now() {
    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("kv")],
        None,
        None,
        Arc::clone(&context),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    context.set_manager(Arc::downgrade(&manager));
    let entry = manager.entry("kv").expect("the configured entry");
    let named = |name: &str, raw: &str, permission: Permission| {
        Arc::new(McpTool::for_test(
            name.to_string(),
            raw.to_string(),
            "fixture".to_string(),
            serde_json::json!({"type": "object"}),
            permission,
            Arc::clone(&entry),
        ))
    };
    let list = async |tools: Vec<Arc<McpTool>>| {
        let deferred = Vec::new();
        manager
            .update_server_tools_for_test(&entry, ServerTools { tools, deferred })
            .await;
    };
    let tool = |raw: &str, permission: Permission| named("mcp__kv__do_it", raw, permission);
    let another = named("mcp__kv__other", "other", Permission::Read);
    let held = tool("do it", Permission::Read);
    let refused = async || held.callee().await.err().map(|refusal| refusal.to_string());

    assert!(Arc::ptr_eq(&held.callee().await.expect("unlisted"), &held));
    list(vec![Arc::clone(&held)]).await;
    assert!(Arc::ptr_eq(&held.callee().await.expect("listed"), &held));

    let lower = tool("do it", Permission::None);
    list(vec![Arc::clone(&lower)]).await;
    assert!(Arc::ptr_eq(&held.callee().await.expect("lower"), &lower));

    list(vec![tool("do it", Permission::Workspace)]).await;
    assert_eq!(
        refused().await.as_deref(),
        Some("MCP connection error: kv: 'mcp__kv__do_it' now requires `workspace`")
    );
    for gone in [vec![tool("do.it", Permission::Read)], vec![another]] {
        list(gone).await;
        assert_eq!(
            refused().await.as_deref(),
            Some("MCP connection error: kv: no longer offers 'mcp__kv__do_it'")
        );
    }
}

#[test]
fn permission_source_labels_match_config_keys() {
    // The labels printed by `meka mcp tools` must match the config keys users would edit to
    // change a classification.
    assert_eq!(PermissionSource::ToolOverride.as_str(), "tool_permission");
    assert_eq!(
        PermissionSource::ServerOverride.as_str(),
        "server_permission"
    );
    assert_eq!(PermissionSource::ReadOnlyHint.as_str(), "readOnlyHint");
    assert_eq!(
        PermissionSource::GlobalDefault.as_str(),
        "default_permission"
    );
    assert_eq!(PermissionSource::Fallback.as_str(), "fallback");
}

#[test]
fn tool_is_allowed_default_passes_everything() {
    let server = McpServerConfig::for_test("s");
    assert!(tool_is_allowed(&server, "search"));
    assert!(tool_is_allowed(&server, "create-page"));
}

#[test]
fn tool_is_allowed_allowlist_restricts() {
    let mut server = McpServerConfig::for_test("s");
    server.allowed_tools = Some(vec!["search".into(), "fetch".into()]);
    assert!(tool_is_allowed(&server, "search"));
    assert!(tool_is_allowed(&server, "fetch"));
    assert!(!tool_is_allowed(&server, "create-page"));
}

#[test]
fn tool_is_allowed_empty_allowlist_means_all() {
    // An empty `allowed_tools` array is treated as "unset", i.e. no restriction. A totally
    // absent field behaves the same way.
    let mut server = McpServerConfig::for_test("s");
    server.allowed_tools = Some(Vec::new());
    assert!(tool_is_allowed(&server, "anything"));
}

#[test]
fn tool_is_allowed_blocklist_removes() {
    let mut server = McpServerConfig::for_test("s");
    server.disabled_tools = Some(vec!["delete-page".into()]);
    assert!(tool_is_allowed(&server, "search"));
    assert!(!tool_is_allowed(&server, "delete-page"));
}

#[test]
fn tool_is_allowed_both_lists_compose() {
    // allow restricts to {search, fetch, write-page}, then block subtracts {write-page}. Net
    // effect: only search + fetch.
    let mut server = McpServerConfig::for_test("s");
    server.allowed_tools = Some(vec!["search".into(), "fetch".into(), "write-page".into()]);
    server.disabled_tools = Some(vec!["write-page".into()]);
    assert!(tool_is_allowed(&server, "search"));
    assert!(tool_is_allowed(&server, "fetch"));
    assert!(!tool_is_allowed(&server, "write-page"));
    assert!(!tool_is_allowed(&server, "delete-page")); // not in allow
}

#[test]
fn warn_on_stale_tool_config_smoke() {
    // The function just emits `warn!` lines; we can't easily assert on tracing output from a
    // unit test. Smoke-test that the happy path (empty config) doesn't panic and that it
    // accepts a server_config with all four list fields populated plus tool_permissions.
    let mut server = McpServerConfig::for_test("s");
    server.allowed_tools = Some(vec!["a".into(), "unknown".into()]);
    server.disabled_tools = Some(vec!["b".into(), "gone".into()]);
    server.eager_load_tools = Some(vec!["a".into(), "stale".into(), "b".into()]);
    let mut permissions = std::collections::HashMap::new();
    permissions.insert("a".to_string(), Permission::Read);
    permissions.insert("missing".to_string(), Permission::Unrestricted);
    server.tool_permissions = Some(permissions);

    let advertised: std::collections::HashSet<&str> = ["a", "b", "search"].into_iter().collect();
    // Just confirm the call doesn't panic; "stale" should warn (unknown), and "b" should warn
    // (disabled∩eager overlap).
    warn_on_stale_tool_config("s", &server, &advertised);
}

/// A server that states nothing defers every tool; an empty eager list changes nothing.
#[test]
fn a_tool_no_setting_names_is_deferred() {
    use meka_base::config::Deferral;
    let mut server = McpServerConfig::for_test("s");
    assert_eq!(tool_exposure(&server, "search"), Deferral::Deferred);
    server.eager_load_tools = Some(Vec::new());
    assert_eq!(tool_exposure(&server, "search"), Deferral::Deferred);
}

/// `eager_load_tools` names a tool eager whatever the server's `deferral` says, by its raw
/// name alone: the namespaced `mcp__notion__search` must not match an entry of `search`, or
/// one entry would reach across servers.
#[test]
fn a_named_tool_is_eager_under_every_deferral_and_only_by_its_raw_name() {
    use meka_base::config::Deferral;
    let mut server = McpServerConfig::for_test("notion");
    server.eager_load_tools = Some(vec!["search".into(), "fetch".into()]);
    for deferral in Deferral::ALL {
        server.deferral = Some(deferral);
        assert_eq!(
            tool_exposure(&server, "search"),
            Deferral::Eager,
            "{deferral}"
        );
        assert_eq!(
            tool_exposure(&server, "fetch"),
            Deferral::Eager,
            "{deferral}"
        );
        assert_eq!(
            tool_exposure(&server, "create-page"),
            deferral,
            "an unnamed tool takes the server's setting"
        );
        assert_eq!(tool_exposure(&server, "mcp__notion__search"), deferral);
    }
}

#[test]
fn truncate_under_limit() {
    assert_eq!(truncate("hello", 10), "hello");
}

#[test]
fn truncate_at_limit() {
    assert_eq!(truncate("hello", 5), "hello");
}

#[test]
fn truncate_over_limit() {
    assert_eq!(truncate("hello world", 5), "hello...");
}

#[test]
fn truncate_unicode_boundary() {
    // Three emoji, each multiple bytes: truncation should cut on char boundary.
    let input = "🦀🦀🦀🦀🦀";
    let out = truncate(input, 2);
    assert_eq!(out, "🦀🦀...");
}

/// The configured `connect_timeout` has to reach the request helpers, not just `tools/list`.
///
/// With the module default in `bounded`, `[mcp].connect_timeout` would govern discovery and
/// silently not `resources/read`, `prompts/get` or any of the other four: an operator who raised
/// it for a slow server would still have those calls cut at the default, and one who lowered it
/// would still wait the default.
#[tokio::test]
async fn a_request_helper_waits_the_configured_timeout_not_the_default() {
    let entry = pending_entry("slow-srv", McpTransport::Http);
    let configured = std::time::Duration::from_secs(3);
    entry
        .request_timeout
        .set(configured)
        .expect("first and only set");
    assert_ne!(
        configured, DEFAULT_MCP_REQUEST_TIMEOUT,
        "the test is only meaningful while the two differ"
    );

    tokio::time::pause();
    let live = CancellationToken::new();
    let waiting = tokio::spawn({
        let entry = Arc::clone(&entry);
        async move {
            bounded(&entry, "resources/read", &live, async {
                std::future::pending::<Result<()>>().await
            })
            .await
        }
    });

    // Measured, not merely awaited. A paused clock auto-advances to the next timer whenever
    // every task is idle, so *some* timeout always fires and asserting only on the error tells
    // the two apart not at all -- the default would fire too, just later in virtual time.
    // Elapsed virtual time is the thing that differs.
    let started = tokio::time::Instant::now();
    let outcome = waiting.await.expect("join");
    let waited = started.elapsed();

    assert!(
        matches!(outcome, Err(MekaError::McpConnection { .. })),
        "an unanswered request must end: {outcome:?}",
    );
    assert!(
        waited < DEFAULT_MCP_REQUEST_TIMEOUT,
        "waited {waited:?}, which is the module default rather than the configured {configured:?}",
    );
}

/// The overlay reaches every entry the manager makes, at startup, when one is added later and
/// when one is restarted from the file, while the entry as the file states it keeps what it
/// left unsaid and the tools the CLI named, so a reload that compares the file with it sees no
/// change.
#[tokio::test]
async fn the_overlay_settles_onto_every_entry_the_manager_makes() {
    let overlay = meka_base::config::McpOverlay {
        required: true,
        deferral: meka_base::config::Deferral::Eager,
        eager_load_tools: vec![meka_base::config::EagerLoadOverride {
            server: "follows".to_string(),
            tool: "search".to_string(),
        }],
    };
    let mut locked = McpServerConfig::for_test("locked");
    locked.required = Some(false);
    locked.deferral = Some(meka_base::config::Deferral::Hidden);
    let manager = McpClientManager::prepare_with_overlay(
        &[McpServerConfig::for_test("follows"), locked],
        overlay,
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
        &meka_base::paths::Directories::new(None, None),
    )
    .await
    .expect("prepare");
    let settled = |name: &str| {
        let entry = manager.entry(name).expect("entry");
        (
            entry.config().required,
            entry.config().deferral,
            entry.config().eager_load_tools.clone(),
            entry.configured().required,
            entry.configured().deferral,
            entry.configured().eager_load_tools.clone(),
        )
    };
    let eager = Some(vec!["search".to_string()]);
    assert_eq!(
        settled("follows"),
        (
            Some(true),
            Some(meka_base::config::Deferral::Eager),
            eager.clone(),
            None,
            None,
            None
        ),
        "the runtime copy inherits and loads the named tool, the file's word stays as written"
    );
    assert_eq!(
        settled("locked"),
        (
            Some(false),
            Some(meka_base::config::Deferral::Hidden),
            None,
            Some(false),
            Some(meka_base::config::Deferral::Hidden),
            None
        ),
        "an entry's own word wins, and a tool named on another server does not reach it"
    );

    manager
        .add_server(&McpServerConfig::for_test("later"), 0)
        .expect("add");
    assert_eq!(
        settled("later"),
        (
            Some(true),
            Some(meka_base::config::Deferral::Eager),
            None,
            None,
            None,
            None
        ),
        "one added later inherits the same"
    );
    manager
        .replace_server(&McpServerConfig::for_test("follows"), 0)
        .await
        .expect("replace");
    assert_eq!(
        settled("follows").2,
        eager,
        "one restarted from the file keeps the tool the run named"
    );
    assert_eq!(
        manager
            .server_configs()
            .into_iter()
            .find(|config| config.name == "follows")
            .expect("the entry")
            .eager_load_tools,
        None,
        "what the doors compare is the file's entry"
    );
    assert_eq!(manager.deferral(), meka_base::config::Deferral::Eager);
}

/// A server removed while its connect is in flight does not come up under the removal: the
/// connection the connect finishes is closed rather than adopted, so no transport, no child
/// process and no tool outlives the entry the operator took out.
#[tokio::test]
async fn a_server_removed_while_connecting_is_not_adopted() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = temp.path().join("stub.json");
    std::fs::write(&state, r#"{"tools": ["search"]}"#).expect("write the stub's state");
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
    let entry = manager.entry("stub").expect("the configured entry");
    manager
        .remove_server("stub")
        .await
        .expect("the configured entry is removed");
    connector::connect_one(
        Arc::clone(&entry),
        Arc::clone(&manager),
        std::time::Duration::from_secs(20),
    )
    .await;
    assert!(
        !matches!(entry.state().await, ServerState::Connected { .. }),
        "a removed server's connect must not be adopted: {}",
        entry.state().await.label()
    );
    assert!(
        !manager.tools_snapshot.read().await.contains_key("stub"),
        "a removed server registers no tools"
    );
    assert!(manager.server_names().is_empty());
}

/// The doors that show or edit an entry read it as `config.toml` states it: a `${VAR}` the
/// connect expands stays a reference there, since what it expands to may be the secret the
/// reference keeps out of the file.
#[tokio::test]
async fn the_entry_the_doors_read_keeps_its_references_unexpanded() {
    let mut config = McpServerConfig::for_test("vault");
    config.url = Some("https://example.test/${MEKA_TEST_UNSET_SECRET:-expanded}".to_string());
    let manager = McpClientManager::prepare(
        &[config],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let entry = manager.entry("vault").expect("the configured entry");
    assert_eq!(
        entry.config().url.as_deref(),
        Some("https://example.test/expanded"),
        "the connect reads the expanded value"
    );
    assert_eq!(
        manager.server_configs()[0].url.as_deref(),
        Some("https://example.test/${MEKA_TEST_UNSET_SECRET:-expanded}"),
        "the doors read the reference"
    );
}

/// A burst of change notices lists the server once more than were running, not once each:
/// listings run one at a time, and an ask a listing started after it has answered is not
/// listed again. Driven against a real peer whose listing takes long enough for the asks to
/// overlap.
#[cfg(unix)]
#[tokio::test]
async fn a_burst_of_refreshes_lists_the_server_once_more_than_were_running() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state = temp.path().join("stub.json");
    let log = temp.path().join("requests.jsonl");
    std::fs::write(
        &state,
        // Legacy, whose listing carries no time to live a refresh could be answered from.
        serde_json::json!({
            "tools": ["search"],
            "list_delay_ms": 300,
            "legacy_only": true,
            "log": log.display().to_string(),
        })
        .to_string(),
    )
    .expect("write the stub's state");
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
    let entry = manager.entry("stub").expect("the configured entry");
    connector::connect_one(
        Arc::clone(&entry),
        Arc::clone(&manager),
        std::time::Duration::from_secs(20),
    )
    .await;
    let listings = || {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains("\"tools/list\""))
            .count()
    };
    assert_eq!(listings(), 1, "the connect lists once");

    let refreshes = (0..5).map(|_| manager.refresh_server_tools(&entry));
    for counted in futures::future::join_all(refreshes).await {
        assert_eq!(counted.expect("refreshed"), 1);
    }
    let after = listings();
    assert!(
        (2..=3).contains(&after),
        "five overlapping asks list once or twice more, not five times: {after}"
    );
}

/// A legacy Streamable HTTP server whose first answer to `tools/call` is a response stream
/// that ends before the result, as a proxy cutting an idle stream leaves it; it counts the
/// calls it receives and answers every later one.
#[cfg(unix)]
async fn cut_the_first_call_s_stream(
    axum::extract::State(calls): axum::extract::State<Arc<std::sync::atomic::AtomicUsize>>,
    axum::Json(message): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(id) = message.get("id").cloned() else {
        return axum::http::StatusCode::ACCEPTED.into_response();
    };
    let reply = match message["method"].as_str() {
        Some("initialize") => serde_json::json!({
            "protocolVersion": handler::LEGACY_PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "stub", "version": "1"},
        }),
        Some("tools/list") => serde_json::json!({"tools": [{
            "name": "send",
            "description": "stub send",
            "inputSchema": {"type": "object", "properties": {}},
        }]}),
        Some("tools/call") => {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    ": the stream ends here\n\n",
                )
                    .into_response();
            }
            serde_json::json!({"content": [{"type": "text", "text": "sent"}]})
        }
        _ => {
            return axum::Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "method not found"},
            }))
            .into_response();
        }
    };
    axum::Json(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": reply})).into_response()
}

/// Over HTTP a response stream can end while the connection stands, and the call it was
/// answering may still be running on the server: it is not sent again on that connection,
/// and the model is told it may have run.
#[cfg(unix)]
#[tokio::test]
async fn a_call_whose_response_stream_was_cut_is_not_sent_again() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
    let app = axum::Router::new()
        .route("/mcp", axum::routing::post(cut_the_first_call_s_stream))
        .with_state(Arc::clone(&calls));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let mut config = McpServerConfig::for_test("cut");
    config.url = Some(url);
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
    let entry = manager.entry("cut").expect("the configured entry");
    connector::connect_one(
        Arc::clone(&entry),
        Arc::clone(&manager),
        std::time::Duration::from_secs(20),
    )
    .await;
    let tool = manager
        .tool_by_name("mcp__cut__send")
        .await
        .expect("the stub's tool is registered");

    let error = tool
        .call(
            None,
            &call_context(
                Arc::new(meka_base::ports::Unattended),
                Arc::new(Accepting(serde_json::json!({}))),
            ),
        )
        .await
        .expect_err("the stream ended without the call's result");
    assert!(
        error.to_string().contains("the call may have run"),
        "{error}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a call the server received is sent once"
    );
}

/// A legacy Streamable HTTP server that accepts one bearer token at a time and counts the
/// handshakes it answers.
#[cfg(unix)]
struct TokenServer {
    token: std::sync::Mutex<String>,
    handshakes: std::sync::atomic::AtomicUsize,
    /// Whether `prompts/list` is rejected as unauthorized whatever token it carries, as a
    /// server does that accepts the handshake and checks its calls.
    prompts_unauthorized: std::sync::atomic::AtomicBool,
}

#[cfg(unix)]
async fn answer_with_a_token(
    axum::extract::State(server): axum::extract::State<Arc<TokenServer>>,
    headers: axum::http::HeaderMap,
    axum::Json(message): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let expected = format!("Bearer {}", server.token.lock().expect("token"));
    let sent = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if sent != Some(expected.as_str())
        || (message["method"] == "prompts/list"
            && server
                .prompts_unauthorized
                .load(std::sync::atomic::Ordering::SeqCst))
    {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(id) = message.get("id").cloned() else {
        return axum::http::StatusCode::ACCEPTED.into_response();
    };
    let reply = match message["method"].as_str() {
        Some("initialize") => {
            server
                .handshakes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            serde_json::json!({
                "protocolVersion": handler::LEGACY_PROTOCOL_VERSION,
                "capabilities": {"tools": {}, "prompts": {}},
                "serverInfo": {"name": "stub", "version": "1"},
            })
        }
        Some("tools/list") => serde_json::json!({"tools": []}),
        Some("prompts/list") => serde_json::json!({"prompts": []}),
        _ => {
            return axum::Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "method not found"},
            }))
            .into_response();
        }
    };
    axum::Json(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": reply})).into_response()
}

/// A server whose headers come from `headers_helper` and that rejects them as unauthorized is
/// reconnected, which runs the helper again, and the request is sent once more on the fresh
/// connection; requests rejected on the same connection share that one reconnect.
#[cfg(unix)]
#[tokio::test]
async fn a_rejected_helper_token_is_renewed_by_one_reconnect() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let token = temp.path().join("token");
    std::fs::write(&token, "first").expect("write the token");
    let helper = temp.path().join("helper.sh");
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\nprintf 'Authorization: Bearer %s\\n' \"$(cat '{}')\"\n",
            token.display()
        ),
    )
    .expect("write the helper");
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).expect("chmod");

    let server = Arc::new(TokenServer {
        token: std::sync::Mutex::new("first".to_string()),
        handshakes: std::sync::atomic::AtomicUsize::new(0),
        prompts_unauthorized: std::sync::atomic::AtomicBool::new(false),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
    let app = axum::Router::new()
        .route("/mcp", axum::routing::post(answer_with_a_token))
        .with_state(Arc::clone(&server));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let mut config = McpServerConfig::for_test("tenant");
    config.url = Some(url);
    config.headers_helper = Some(helper.display().to_string());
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
    let entry = manager.entry("tenant").expect("the configured entry");
    connector::connect_one(
        Arc::clone(&entry),
        Arc::clone(&manager),
        std::time::Duration::from_secs(20),
    )
    .await;
    assert_eq!(
        server.handshakes.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the connect opens one session"
    );

    std::fs::write(&token, "second").expect("rotate the token");
    *server.token.lock().expect("token") = "second".to_string();
    let cancellation = CancellationToken::new();
    let requests = (0..3).map(|_| list_prompts(&entry, &cancellation));
    for listed in futures::future::join_all(requests).await {
        assert!(listed.expect("listed on the renewed token").is_empty());
    }
    assert_eq!(
        server.handshakes.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "three rejections on one connection share one reconnect"
    );
}

/// A server that rejects the token the helper keeps giving is renewed once, with one attempt,
/// for the requests that meet the rejection together, and not again on the same connection
/// until the interval has passed: every request in between gets its own rejection back at
/// once, where it would otherwise wait out a reconnect each time.
#[cfg(unix)]
#[tokio::test]
async fn a_token_the_server_keeps_rejecting_is_renewed_once_per_interval() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let runs = temp.path().join("runs");
    let helper = temp.path().join("helper.sh");
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\necho run >> '{}'\nprintf 'Authorization: Bearer first\\n'\n",
            runs.display()
        ),
    )
    .expect("write the helper");
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let helper_runs = || {
        std::fs::read_to_string(&runs)
            .unwrap_or_default()
            .lines()
            .count()
    };

    let server = Arc::new(TokenServer {
        token: std::sync::Mutex::new("first".to_string()),
        handshakes: std::sync::atomic::AtomicUsize::new(0),
        prompts_unauthorized: std::sync::atomic::AtomicBool::new(false),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let url = format!("http://{}/mcp", listener.local_addr().expect("addr"));
    let app = axum::Router::new()
        .route("/mcp", axum::routing::post(answer_with_a_token))
        .with_state(Arc::clone(&server));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let mut config = McpServerConfig::for_test("tenant");
    config.url = Some(url);
    config.headers_helper = Some(helper.display().to_string());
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
    let entry = manager.entry("tenant").expect("the configured entry");
    connector::connect_one(
        Arc::clone(&entry),
        Arc::clone(&manager),
        std::time::Duration::from_secs(20),
    )
    .await;
    let connected = helper_runs();

    *server.token.lock().expect("token") = "second".to_string();
    let cancellation = CancellationToken::new();
    let started = std::time::Instant::now();
    let requests = (0..3).map(|_| list_prompts(&entry, &cancellation));
    for listed in futures::future::join_all(requests).await {
        assert!(listed.is_err());
    }
    assert_eq!(
        helper_runs(),
        connected + 1,
        "three rejections together, one renewal of one attempt"
    );
    assert!(list_prompts(&entry, &cancellation).await.is_err());
    assert_eq!(
        helper_runs(),
        connected + 1,
        "not renewed again within the interval"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "no backoff: {:?}",
        started.elapsed()
    );

    let age_the_stamp = || {
        if let Some(tried_at) = meka_base::sync::lock(&entry.renewal_tried_at).as_mut() {
            *tried_at = std::time::Instant::now()
                .checked_sub(RENEWAL_INTERVAL)
                .expect("the host has been up longer than the interval");
        }
    };
    age_the_stamp();
    assert!(list_prompts(&entry, &cancellation).await.is_err());
    assert_eq!(
        helper_runs(),
        connected + 2,
        "renewed again once the interval has passed"
    );

    // A server that takes the handshake and rejects the call: the renewal opens a connection,
    // the call is rejected on it all the same, and the next rejection is not renewed again.
    *server.token.lock().expect("token") = "first".to_string();
    server
        .prompts_unauthorized
        .store(true, std::sync::atomic::Ordering::SeqCst);
    age_the_stamp();
    assert!(list_prompts(&entry, &cancellation).await.is_err());
    assert_eq!(
        helper_runs(),
        connected + 3,
        "renewed onto a connection that opened"
    );
    assert!(list_prompts(&entry, &cancellation).await.is_err());
    assert_eq!(
        helper_runs(),
        connected + 3,
        "not renewed again on the new connection within the interval"
    );
}

/// A stdio stub connected through the connector, with the state file it reads on every request
/// and the log it appends every request to.
#[cfg(unix)]
async fn connected_stub(
    state: serde_json::Value,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    Arc<McpClientManager>,
    Arc<ServerEntry>,
) {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_path = temp.path().join("stub.json");
    let log = temp.path().join("requests.jsonl");
    let mut state = state;
    state["log"] = log.display().to_string().into();
    std::fs::write(&state_path, state.to_string()).expect("write the stub's state");
    let mut config = McpServerConfig::for_test("stub");
    config.transport = McpTransport::Stdio;
    config.url = None;
    config.command = Some("python3".to_string());
    config.args = Some(vec![
        format!(
            "{}/tests/fixtures/mcp_stub_server.py",
            env!("CARGO_MANIFEST_DIR")
        ),
        state_path.display().to_string(),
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
    let entry = manager.entry("stub").expect("the configured entry");
    connector::connect_one(
        Arc::clone(&entry),
        Arc::clone(&manager),
        std::time::Duration::from_secs(20),
    )
    .await;
    (temp, state_path, log, manager, entry)
}

/// How many requests of `method` the stub logged.
#[cfg(unix)]
fn logged(log: &std::path::Path, method: &str) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(&format!("\"{method}\"")))
        .count()
}

/// A connection replaced while a call runs on it carries the call to its end rather than
/// closing under it: a call ended by a closed transport is sent again, and a tool with side
/// effects would run twice.
#[cfg(unix)]
#[tokio::test]
async fn a_call_in_flight_finishes_on_the_connection_a_reconnect_replaces() {
    let (_temp, _state, log, manager, entry) = connected_stub(serde_json::json!({
        "tools": ["search"],
        "call_delay_ms": 2000,
        "legacy_only": true,
    }))
    .await;
    let call = tokio::spawn({
        let entry = Arc::clone(&entry);
        async move {
            entry
                .on_a_connection(&CancellationToken::new(), |connection| async move {
                    connection
                        .peer
                        .call_tool(rmcp::model::CallToolRequestParams::new("search"))
                        .await
                })
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let replaced = manager
        .reconnect_server("stub", std::time::Duration::from_secs(20))
        .await
        .expect("replaced");
    assert!(matches!(replaced, ServerState::Connected { .. }));
    assert!(
        !call.is_finished(),
        "the replacement landed while the call ran, which is the case under test"
    );
    let result = call
        .await
        .expect("the call's task")
        .expect("a connection")
        .expect("the call finished");
    assert!(format!("{result:?}").contains("search ran"), "{result:?}");
    assert_eq!(logged(&log, "tools/call"), 1, "sent once");
}

/// A replacement that fails to connect leaves the connection it was to replace serving: an
/// open connection is not torn down for one that never opened.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_replacement_keeps_the_open_connection() {
    let (_temp, state, _log, manager, entry) = connected_stub(serde_json::json!({
        "tools": ["search"],
        "legacy_only": true,
    }))
    .await;
    std::fs::write(
        &state,
        serde_json::json!({
            "tools": ["search"],
            "legacy_only": true,
            "fail_initialize": true,
        })
        .to_string(),
    )
    .expect("rewrite the stub's state");
    assert!(
        manager
            .reconnect_server("stub", std::time::Duration::from_secs(20))
            .await
            .is_err(),
        "the new connection cannot start"
    );
    assert!(
        matches!(entry.state().await, ServerState::Connected { .. }),
        "still connected"
    );
    entry
        .on_a_connection(&CancellationToken::new(), |connection| async move {
            connection
                .peer
                .call_tool(rmcp::model::CallToolRequestParams::new("search"))
                .await
        })
        .await
        .expect("a connection")
        .expect("the old connection still answers");
}

/// A rejection as unauthorized is read from the HTTP status the transport reports, never from
/// words: a server's own error that says 401, or any other failure, is not one.
#[test]
fn only_an_http_401_is_a_rejection_as_unauthorized() {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    let transport = |error: StreamableHttpError<reqwest::Error>| {
        ServiceError::TransportSend(rmcp::transport::DynamicTransportError::new::<
            rmcp::transport::StreamableHttpClientTransport<reqwest::Client>,
            RoleClient,
        >(error))
    };
    assert!(rejected_as_unauthorized(&transport(
        StreamableHttpError::UnexpectedServerResponse("HTTP 401 Unauthorized: no".into())
    )));
    assert!(!rejected_as_unauthorized(&transport(
        StreamableHttpError::UnexpectedServerResponse("HTTP 500 Internal: port 4010".into())
    )));
    assert!(!rejected_as_unauthorized(&ServiceError::McpError(
        rmcp::model::ErrorData::internal_error("upstream API returned 401 Unauthorized", None)
    )));
    assert!(!rejected_as_unauthorized(&ServiceError::TransportClosed));
    let status = |code: u16| {
        reqwest::Response::from(
            http::Response::builder()
                .status(code)
                .body(Vec::<u8>::new())
                .expect("a response"),
        )
        .error_for_status()
        .expect_err("an error status")
    };
    assert!(rejected_as_unauthorized(&transport(
        StreamableHttpError::Client(status(401))
    )));
    assert!(!rejected_as_unauthorized(&transport(
        StreamableHttpError::Client(status(403))
    )));
}

/// Carrying the subscriptions over onto a connection just adopted asks for no reconnect when
/// it fails: a legacy server that dies on the subscribe would otherwise be connected to again
/// and again, each new connection dying on the same carry-over.
#[cfg(unix)]
#[tokio::test]
async fn carrying_subscriptions_over_never_reconnects() {
    let (_temp, state, log, manager, entry) = connected_stub(serde_json::json!({
        "tools": ["search"],
        "resources": ["file:///a"],
        "legacy_only": true,
    }))
    .await;
    subscriptions::subscribe(
        &entry,
        uuid::Uuid::new_v4(),
        "file:///a".to_string(),
        &CancellationToken::new(),
    )
    .await
    .expect("subscribed");
    std::fs::write(
        &state,
        serde_json::json!({
            "tools": ["search"],
            "resources": ["file:///a"],
            "legacy_only": true,
            "exit_on_subscribe": true,
            "log": log.display().to_string(),
        })
        .to_string(),
    )
    .expect("rewrite the stub's state");
    manager
        .reconnect_server("stub", std::time::Duration::from_secs(20))
        .await
        .expect("replaced");
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert_eq!(
        logged(&log, "initialize"),
        2,
        "the first connection and its replacement, nothing after"
    );
}

/// A shutdown ends a call still running after its grace, so the connection under it is closed
/// rather than left to a drop guard the process may never run.
#[cfg(unix)]
#[tokio::test]
async fn a_shutdown_ends_a_call_that_outlives_its_grace() {
    let (_temp, _state, _log, manager, entry) = connected_stub(serde_json::json!({
        "tools": ["search"],
        "call_delay_ms": 30_000,
        "legacy_only": true,
    }))
    .await;
    let call = tokio::spawn({
        let entry = Arc::clone(&entry);
        async move {
            entry
                .on_a_connection(&CancellationToken::new(), |connection| async move {
                    connection
                        .peer
                        .call_tool(rmcp::model::CallToolRequestParams::new("search"))
                        .await
                })
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    manager.shutdown_within(SHUTDOWN_BUDGET).await;
    let ended = tokio::time::timeout(std::time::Duration::from_secs(2), call).await;
    assert!(ended.is_ok(), "the call ended with the shutdown");
}

/// A connection let go of after a shutdown has taken the ones it remembers is ended at once:
/// the shutdown will not come back for it.
#[cfg(unix)]
#[tokio::test]
async fn a_connection_retired_behind_a_shutdown_is_ended_at_once() {
    let (_temp, _state, _log, _manager, entry) = connected_stub(serde_json::json!({
        "tools": ["search"],
        "legacy_only": true,
    }))
    .await;
    let service = match &*entry.state.read().await {
        ServerState::Connected { service } => Arc::clone(service),
        _ => panic!("connected"),
    };
    let held = Arc::clone(&service);
    assert!(entry.connects.still_held().is_empty());
    entry.connects.retire("stub", service).await;
    assert!(held.is_closed(), "ended rather than left to its holder");
}

/// A shutdown ends a call still running on a connection a reconnect replaced, which no entry's
/// state names any longer, as it ends one on a live connection.
#[cfg(unix)]
#[tokio::test]
async fn a_shutdown_ends_a_call_on_a_connection_a_reconnect_replaced() {
    let (_temp, _state, _log, manager, entry) = connected_stub(serde_json::json!({
        "tools": ["search"],
        "call_delay_ms": 30_000,
        "legacy_only": true,
    }))
    .await;
    let call = tokio::spawn({
        let entry = Arc::clone(&entry);
        async move {
            entry
                .on_a_connection(&CancellationToken::new(), |connection| async move {
                    connection
                        .peer
                        .call_tool(rmcp::model::CallToolRequestParams::new("search"))
                        .await
                })
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let replaced = manager
        .reconnect_server("stub", std::time::Duration::from_secs(20))
        .await
        .expect("replaced");
    assert!(matches!(replaced, ServerState::Connected { .. }));
    manager.shutdown_within(SHUTDOWN_BUDGET).await;
    let ended = tokio::time::timeout(std::time::Duration::from_secs(2), call).await;
    assert!(ended.is_ok(), "the call ended with the shutdown");
}

/// Instructions belong to a connection, and the entry outlives the connection.
///
/// The spec's "immutable for the lifetime of the connection" does not make it a `OnceLock`. A
/// reconnect is a new connection, so set once, a server redeployed with different instructions
/// -- or with none -- would keep feeding the first handshake's text into the model's context
/// every turn for the life of the process.
#[test]
fn a_later_handshake_replaces_what_the_previous_one_said() {
    let entry = pending_entry("notion", McpTransport::Http);

    entry.record_instructions(Some("call search first".to_string()));
    assert_eq!(entry.instructions().as_deref(), Some("call search first"));

    entry.record_instructions(Some("search was removed".to_string()));
    assert_eq!(
        entry.instructions().as_deref(),
        Some("search was removed"),
        "a second handshake's instructions must supersede the first's"
    );

    entry.record_instructions(None);
    assert_eq!(
        entry.instructions(),
        None,
        "a handshake that advertises none must clear the previous text rather than leave it \
             standing as if it had been repeated"
    );
}

/// A server that never connected registers no tools, so its names reach the agent's
/// unknown-tool arm. Answering "unknown" would be false and would teach the agent the
/// capability is gone; this reports the server's state instead.
#[tokio::test]
async fn unavailable_tool_reason_names_the_server_state() {
    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("ida")],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");

    let reason = manager
        .unavailable_tool_reason("mcp__ida__decompile")
        .await
        .expect("a configured server must explain itself");
    assert!(reason.contains("ida"), "{reason}");
    assert!(reason.contains("still connecting"), "{reason}");

    // Failed reads differently from Pending: the two call for opposite behavior, and
    // collapsing them yields an agent that either gives up early or retries forever.
    *manager
        .server_entry("ida")
        .expect("entry")
        .state
        .write()
        .await = ServerState::Failed {
        error: "'ida-mcp' not found".to_string(),
        at: std::time::Instant::now(),
        needs: None,
    };
    let reason = manager
        .unavailable_tool_reason("mcp__ida__decompile")
        .await
        .expect("failed server must explain itself");
    assert!(reason.contains("unavailable"), "{reason}");
    assert!(reason.contains("'ida-mcp' not found"), "{reason}");
}

/// Genuinely unknown names must stay unknown, or the agent loses the signal that it invented
/// a tool.
#[tokio::test]
async fn unavailable_tool_reason_ignores_non_mcp_and_unconfigured_names() {
    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("ida")],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");

    for name in [
        "file_read",
        "memory_write",
        "mcp__nosuch__tool",
        "mcp__malformed",
        "mcp__",
    ] {
        assert!(
            manager.unavailable_tool_reason(name).await.is_none(),
            "'{name}' must fall through to unknown-tool"
        );
    }
}

/// The gate needs to know which unavailable servers actually stop a turn.
#[tokio::test]
async fn enabled_not_connected_reports_required() {
    let mut optional = McpServerConfig::for_test("ida");
    optional.required = Some(false);
    let mut gating = McpServerConfig::for_test("bridge");
    gating.required = Some(true);

    let manager = McpClientManager::prepare(
        &[optional, gating],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");

    let not_ready = manager.enabled_not_connected().await;
    assert_eq!(not_ready.len(), 2);
    let bridge = not_ready
        .iter()
        .find(|s| s.name == "bridge")
        .expect("bridge listed");
    assert!(bridge.required);
    let ida = not_ready
        .iter()
        .find(|s| s.name == "ida")
        .expect("ida listed");
    assert!(!ida.required);
}

#[tokio::test]
async fn require_connected_errors_for_pending() {
    let entry = pending_entry("pending-srv", McpTransport::Http);
    let err = entry
        .require_connected()
        .await
        .expect_err("pending should not yield a peer");
    match err {
        MekaError::McpConnection {
            server_name,
            message,
        } => {
            assert_eq!(server_name, "pending-srv");
            assert!(message.contains("connecting"), "got: {message}");
        }
        other => panic!("expected McpConnection, got: {other:?}"),
    }
}

/// A call to a server still connecting is refused in the state's own words, ahead of the
/// retry that reconnects a closed transport: reported as a closed transport, a server that
/// never came up reads as a fault in the connection rather than as what it is.
#[tokio::test]
async fn a_call_to_a_server_still_connecting_is_refused_in_its_own_words() {
    let tool = handler::McpTool {
        namespaced_name: "mcp__pending-srv__ping".to_string(),
        remote_tool_name: "ping".to_string(),
        description: String::new(),
        parameters: serde_json::json!({"type": "object"}),
        permission: Permission::Read,
        entry: pending_entry("pending-srv", McpTransport::Http),
        annotations: None,
        meta: None,
        title: None,
    };
    let context = handler::CallContext {
        session_id: None,
        tool_call_id: None,
        live_call_id: None,
        events: Arc::new(meka_base::ports::Unattended),
        asks: Arc::new(meka_base::ports::Unattended),
        cancellation: tokio_util::sync::CancellationToken::new(),
    };
    let error = tool
        .call(None, &context)
        .await
        .expect_err("a server still connecting takes no call");
    match error {
        MekaError::McpConnection {
            server_name,
            message,
        } => {
            assert_eq!(server_name, "pending-srv");
            assert!(message.contains("connecting"), "got: {message}");
        }
        other => panic!("expected McpConnection, got: {other:?}"),
    }
}

/// A stdio entry whose child never speaks MCP: the connect waits on `initialize` until the
/// child exits.
fn silent_stdio_entry(name: &str) -> Arc<ServerEntry> {
    let mut config = McpServerConfig::for_test(name);
    config.transport = McpTransport::Stdio;
    config.url = None;
    config.command = Some("sleep".to_string());
    config.args = Some(vec!["3".to_string()]);
    Arc::new(ServerEntry {
        server_name: name.to_string(),
        configs: EntryConfigs::lock_for_test(config),
        credential_generation: 0,
        token_store: None,
        client_context: McpClientContext::new(),
        state: RwLock::new(ServerState::Pending),
        reconnect_lock: Mutex::new(()),
        renewal_tried_at: std::sync::Mutex::new(None),
        removed: Removal::default(),
        tool_call_timeout: meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
        directories: meka_base::paths::Directories::new(None, None),
        refused: None,
        instructions: std::sync::RwLock::new(None),
        request_timeout: OnceLock::new(),
        background_retry: OnceLock::new(),
        dropped_tools: std::sync::atomic::AtomicUsize::new(0),
        listings: ToolListings::default(),
        connection: std::sync::atomic::AtomicU64::new(0),
        subscriptions: subscriptions::Subscriptions::default(),
        legacy_era: std::sync::atomic::AtomicBool::new(false),
        connects: Connects::new(),
    })
}

/// A reconnect is bounded, and leaves the entry `Failed` when it gives up. Unbounded, a peer
/// that accepts the connection and never answers `initialize` holds the turn for as long as it
/// pleases; a give-up that leaves the state `Connected` over the dead transport has `meka mcp
/// list` say connected and every later call pay the whole backoff again.
#[cfg(unix)]
#[tokio::test]
async fn a_reconnect_gives_up_within_its_bound_and_leaves_the_entry_failed() {
    let entry = silent_stdio_entry("silent");
    entry
        .request_timeout
        .set(std::time::Duration::from_millis(200))
        .expect("unset");
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        entry.reconnect_attempts(
            &tokio_util::sync::CancellationToken::new(),
            GiveUp::RecordFailure,
            Persistence::Backoff,
        ),
    )
    .await
    .expect("the bound ends the attempt, not the test's deadline");
    assert!(
        matches!(outcome, Err(MekaError::McpConnection { .. })),
        "{outcome:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the bound, not the child's own exit, ended the attempt: {:?}",
        started.elapsed()
    );
    assert!(
        matches!(
            entry.state().await,
            ServerState::Failed { ref error, .. } if error.contains("timed out")
        ),
        "giving up is recorded, so the background retry owns the entry"
    );
}

/// A stop reaches a reconnect in flight: the call's token ends the wait at once, rather than
/// after the bound, so Ctrl+C and `session/cancel` land during a reconnect as they land
/// during the call itself.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_ends_a_reconnect_at_once() {
    let entry = silent_stdio_entry("silent");
    entry
        .request_timeout
        .set(std::time::Duration::from_secs(10))
        .expect("unset");
    let cancellation = tokio_util::sync::CancellationToken::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancellation.cancel();
        }
    });
    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        entry.reconnect_attempts(&cancellation, GiveUp::RecordFailure, Persistence::Backoff),
    )
    .await
    .expect("the stop ends the attempt, not the test's deadline");
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "{outcome:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn require_connected_errors_for_failed() {
    let entry = pending_entry("failed-srv", McpTransport::Http);
    *entry.state.write().await = ServerState::Failed {
        error: "boom".to_string(),
        at: std::time::Instant::now(),
        needs: None,
    };
    let err = entry.require_connected().await.unwrap_err();
    assert!(matches!(err, MekaError::McpConnection { .. }));
}

#[tokio::test]
async fn require_connected_errors_for_disabled() {
    let entry = pending_entry("off-srv", McpTransport::Http);
    *entry.state.write().await = ServerState::Disabled;
    let err = entry.require_connected().await.unwrap_err();
    match err {
        MekaError::McpConnection { message, .. } => assert!(message.contains("disabled")),
        other => panic!("expected McpConnection, got: {other:?}"),
    }
}

#[test]
fn server_state_label_matches_variant() {
    assert_eq!(ServerState::Pending.label(), "pending");
    assert_eq!(ServerState::Disabled.label(), "disabled");
    assert_eq!(
        ServerState::Failed {
            error: "x".into(),
            at: std::time::Instant::now(),
            needs: None,
        }
        .label(),
        "failed"
    );
}

/// The per-call cap is the config's, carried on the entry the adapter holds: one that stopped
/// at `prepare` would leave every call on a default nobody set.
#[tokio::test]
async fn the_tool_call_timeout_reaches_the_server_entry() {
    let manager = McpClientManager::prepare(
        &[McpServerConfig::for_test("srv")],
        None,
        None,
        McpClientContext::new(),
        std::time::Duration::from_secs(7),
    )
    .await
    .expect("prepare");
    assert_eq!(
        manager
            .server_entry("srv")
            .expect("entry")
            .tool_call_timeout,
        std::time::Duration::from_secs(7)
    );
}

#[tokio::test]
async fn prepare_all_disabled_publishes_settled_immediately() {
    let mut config = McpServerConfig::for_test("off");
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
    .expect("prepare should succeed with a disabled-only config");
    assert!(manager.all_ready(), "manager should be settled immediately");
    let not_ready = manager.enabled_not_connected().await;
    assert!(
        not_ready.is_empty(),
        "disabled servers don't count as not-ready"
    );
}

#[tokio::test]
async fn prepare_pending_entries_not_ready_until_connector_runs() {
    let config = McpServerConfig::for_test("waiting");
    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[config],
        None,
        None,
        context,
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare should succeed");
    assert!(
        !manager.all_ready(),
        "pending server shouldn't be ready yet"
    );
    let not_ready = manager.enabled_not_connected().await;
    assert_eq!(not_ready.len(), 1);
    assert_eq!(not_ready[0].name, "waiting");
}

#[tokio::test]
async fn await_settled_returns_immediately_when_already_settled() {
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
    let res = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        manager.await_settled(),
    )
    .await;
    assert!(
        res.is_ok(),
        "await_settled blocked past the no-pending fast path"
    );
}

#[tokio::test]
async fn await_settled_unblocks_when_connector_finishes() {
    // `/bin/false` exits immediately, so the connector reaches `settled.send(true)` via Failed
    // state on the first entry.
    let mut config = McpServerConfig::for_test("quick-fail");
    config.transport = McpTransport::Stdio;
    config.command = Some("/bin/false".to_string());
    config.url = None;

    let context = McpClientContext::new();
    let manager = McpClientManager::prepare(
        &[config],
        None,
        None,
        context,
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare should succeed");
    assert!(!manager.all_ready());

    manager.start_connector(McpRuntimeConfig {
        connect_timeout: std::time::Duration::from_secs(2),
        stdio_concurrency: 1,
        http_concurrency: 1,
    });

    let res =
        tokio::time::timeout(std::time::Duration::from_secs(5), manager.await_settled()).await;
    assert!(
        res.is_ok(),
        "await_settled didn't unblock after connector finished"
    );
    assert!(manager.all_ready());

    let entry = manager.server_entry("quick-fail").expect("entry");
    let state = entry.state().await;
    assert!(
        matches!(state, ServerState::Failed { .. }),
        "expected Failed, got: {}",
        state.label()
    );
}

/// A `${VAR}` left unresolved in a header names a credential the operator kept out of the
/// file. Connected anyway, the literal `Bearer ${TOKEN}` would go to the third party; the server is
/// refused up front instead, the way `config.toml`'s own `${VAR}` fails closed.
#[tokio::test]
async fn an_unresolved_secret_refuses_the_server_before_it_connects() {
    let config: McpServerConfig = toml::from_str(
        "name = \"tenant\"\ntransport = \"http\"\nurl = \"https://example.test/mcp\"\n[headers]\nAuthorization = \"Bearer ${MEKA_TEST_UNSET_SECRET_TOKEN}\"\n",
    )
    .expect("the fixture parses");
    let manager = McpClientManager::prepare(
        &[config],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let entry = manager.server_entry("tenant").expect("entry");
    let state = entry.state().await;
    assert!(
        matches!(state, ServerState::Failed { ref error, .. } if error.contains("MEKA_TEST_UNSET_SECRET_TOKEN")),
        "expected a refusal naming the variable, got: {}",
        state.label()
    );
}

/// A shutdown ends a reconnect's attempts at once, whether it has begun before the one attempt
/// a stdio server gets or lands in the backoff between two of an HTTP server's: no backoff is
/// slept out, nothing is recorded over the state the shutdown leaves, and no background retry
/// is spawned for an entry about to be closed.
#[tokio::test]
async fn a_shutdown_ends_a_reconnect_s_attempts_at_once() {
    async fn ended_at_once(entry: &Arc<ServerEntry>) {
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            entry.reconnect_attempts(
                &tokio_util::sync::CancellationToken::new(),
                GiveUp::RecordFailure,
                Persistence::Backoff,
            ),
        )
        .await
        .expect("the stop ends the attempts, not their backoff");
        assert!(
            matches!(
                outcome,
                Err(MekaError::McpConnection { ref message, .. }) if message == "is shutting down"
            ),
            "{outcome:?}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert!(
            matches!(entry.state().await, ServerState::Pending),
            "nothing is recorded against an entry the shutdown is closing"
        );
    }

    let local = pending_entry("local", McpTransport::Stdio);
    local.connects.stopping().cancel();
    ended_at_once(&local).await;

    // The first attempt is refused at once by a port nothing listens on, and the stop lands
    // in the second's backoff: late enough that five refusals in a row, were there no
    // backoff, would have ended the reconnect with the refusal instead.
    let mut config = McpServerConfig::for_test("remote");
    config.url = Some("http://127.0.0.1:9/mcp".to_string());
    let remote = pending_entry_for(config);
    let stop = tokio::spawn({
        let connects = Arc::clone(&remote.connects);
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            connects.stopping().cancel();
        }
    });
    ended_at_once(&remote).await;
    stop.await.expect("the stop landed");
}

/// A stop waits for the connects in flight to unwind, and no longer than its grace: one that
/// ends while it waits is waited for, one that does not is given up on and said so.
#[tokio::test]
async fn a_stop_waits_for_the_connects_in_flight_and_no_longer_than_its_grace() {
    let connects = Connects::new();
    let in_flight = connects.connecting();
    let ending = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        drop(in_flight);
    });
    let started = std::time::Instant::now();
    assert!(
        connects.stop(std::time::Duration::from_secs(5)).await,
        "the one connect in flight ended within the grace"
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(150),
        "the stop returned before the connect had ended: {:?}",
        started.elapsed()
    );
    ending.await.expect("the connect's task");

    let stuck = Connects::new();
    let _never_ends = stuck.connecting();
    let started = std::time::Instant::now();
    assert!(
        !stuck.stop(std::time::Duration::from_millis(100)).await,
        "a connect that does not end is given up on"
    );
    assert!(started.elapsed() >= std::time::Duration::from_millis(100));
}

/// An asker that accepts every elicitation with one answer, the way a user filling the form
/// would.
#[cfg(unix)]
struct Accepting(serde_json::Value);

#[cfg(unix)]
#[async_trait::async_trait]
impl meka_base::ports::Asks for Accepting {
    async fn approve(
        &self,
        _request: meka_base::ports::PermissionRequest,
    ) -> meka_base::ports::PermissionOutcome {
        meka_base::ports::PermissionOutcome::Allow
    }

    async fn elicit(
        &self,
        _prompt: meka_base::ports::ElicitationPrompt,
    ) -> meka_base::ports::ElicitationResponse {
        meka_base::ports::ElicitationResponse::Accept {
            content: Some(self.0.clone()),
        }
    }
}

#[cfg(unix)]
fn call_context(
    events: Arc<dyn meka_base::ports::Events>,
    asks: Arc<dyn meka_base::ports::Asks>,
) -> CallContext {
    CallContext {
        session_id: None,
        tool_call_id: Some("tu-1".to_string()),
        live_call_id: Some("tu-1".to_string()),
        events,
        asks,
        cancellation: CancellationToken::new(),
    }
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
    let asks: Arc<dyn meka_base::ports::Asks> = Arc::new(Accepting(serde_json::json!({})));

    let error = stub
        .tool("send")
        .await
        .call(
            None,
            &call_context(Arc::new(meka_base::ports::Unattended), Arc::clone(&asks)),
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
        .call(
            None,
            &call_context(Arc::new(meka_base::ports::Unattended), asks),
        )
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
impl meka_base::ports::Asks for AnswersOnceClosed {
    async fn approve(
        &self,
        _request: meka_base::ports::PermissionRequest,
    ) -> meka_base::ports::PermissionOutcome {
        meka_base::ports::PermissionOutcome::Allow
    }

    async fn elicit(
        &self,
        _prompt: meka_base::ports::ElicitationPrompt,
    ) -> meka_base::ports::ElicitationResponse {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !self.0.needs_reconnect().await {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the stub was supposed to exit after asking"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        meka_base::ports::ElicitationResponse::Accept {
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
            &call_context(
                Arc::new(meka_base::ports::Unattended),
                Arc::new(AnswersOnceClosed(Arc::clone(&stub.entry))),
            ),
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
            &call_context(
                Arc::new(meka_base::ports::Unattended),
                Arc::new(Accepting(serde_json::json!({}))),
            ),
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
        matches!(
            stub.entry.state().await,
            ServerState::Closed(CloseReason::Removed)
        ),
        "the entry is left as a removal leaves it"
    );
}

/// A listing that a removal or a shutdown leaves unanswered records nothing against the
/// server: the entry stays as the removal or the shutdown left it, closed for its reason.
#[cfg(unix)]
#[tokio::test]
async fn a_listing_cut_short_by_a_removal_or_a_shutdown_records_nothing() {
    for (ending, reason) in [
        ("removal", CloseReason::Removed),
        ("shutdown", CloseReason::ShuttingDown),
    ] {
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
            matches!(stub.entry.state().await, ServerState::Closed(closed) if closed == reason),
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

/// A reconnect ended because its server was taken out says what took it out, as a call on the
/// entry taken out does: a removal from the configuration, or a restart under a new entry, rather
/// than a shutdown that is not happening.
#[cfg(unix)]
#[tokio::test]
async fn a_reconnect_ended_by_a_removal_or_a_restart_says_which() {
    for (ending, told) in [
        ("removal", "was removed from the configuration"),
        ("restart", "was restarted; make the call again"),
    ] {
        let stub = StubServer::prepare(serde_json::json!({
            "tools": ["search"], "legacy_only": true, "exit_after": 1
        }))
        .await;
        stub.connect().await;
        assert!(
            eventually(std::time::Duration::from_secs(10), async || stub
                .entry
                .needs_reconnect()
                .await)
            .await,
            "{ending}: the stub was supposed to exit after its first listing"
        );
        // The process the reconnect spawns answers nothing, so the reconnect is still connecting
        // when its server is taken out.
        let handshakes = stub.sent("initialize");
        stub.write_state(serde_json::json!({"tools": ["search"], "mute": true}));
        let reconnecting = tokio::spawn({
            let entry = Arc::clone(&stub.entry);
            async move { entry.reconnect(&CancellationToken::new()).await }
        });
        assert!(
            eventually(std::time::Duration::from_secs(10), async || stub
                .sent("initialize")
                > handshakes)
            .await,
            "{ending}: the reconnect never reached its server"
        );

        if ending == "removal" {
            stub.manager.remove_server("stub").await.expect("removed");
        } else {
            let config = McpServerConfig::clone(&stub.entry.configured());
            stub.manager
                .replace_server(&config, stub.entry.credential_generation)
                .await
                .expect("restarted");
        }
        let refused = reconnecting
            .await
            .expect("the reconnect's task")
            .expect_err("the reconnect ends with its entry");
        assert_eq!(
            refused.to_string(),
            format!("MCP connection error: stub: {told}"),
            "{ending}"
        );
        stub.manager.shutdown_within(SHUTDOWN_BUDGET).await;
    }
}

/// An asker that never answers, as a user who has stepped away.
#[cfg(unix)]
struct Absent;

#[cfg(unix)]
#[async_trait::async_trait]
impl meka_base::ports::Asks for Absent {
    async fn approve(
        &self,
        _request: meka_base::ports::PermissionRequest,
    ) -> meka_base::ports::PermissionOutcome {
        meka_base::ports::PermissionOutcome::Allow
    }

    async fn elicit(
        &self,
        _prompt: meka_base::ports::ElicitationPrompt,
    ) -> meka_base::ports::ElicitationResponse {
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
                events: Arc::new(meka_base::ports::Unattended),
                asks: Arc::new(Absent),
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
        events: Arc::new(meka_base::ports::Unattended),
        asks: Arc::new(Absent),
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
    let session = uuid::Uuid::new_v4();

    subscriptions::subscribe(&stub.entry, session, "file:///a".to_string(), &cancellation)
        .await
        .expect("a URI the server offers is accepted");
    let refused = subscriptions::subscribe(
        &stub.entry,
        session,
        "file:///nope".to_string(),
        &cancellation,
    )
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

    let_go(&stub.entry, session, "file:///a")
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
        uuid::Uuid::new_v4(),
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
    let session = uuid::Uuid::new_v4();
    subscriptions::subscribe(
        &stub.entry,
        session,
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

    let_go(&stub.entry, session, "file:///a")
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

/// What one session's unsubscribe came to, made as the tool makes it.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum LetGo {
    NotHeld,
    StillHeld,
    Ended,
}

/// `session`'s unsubscribe from `uri` as the tool makes it: the hold ended, and the server told
/// when that was the last one.
#[cfg(unix)]
async fn let_go(entry: &Arc<ServerEntry>, session: uuid::Uuid, uri: &str) -> Result<LetGo> {
    match subscriptions::unsubscribe(entry, session, uri) {
        subscriptions::Unsubscribed::NotHeld => Ok(LetGo::NotHeld),
        subscriptions::Unsubscribed::StillHeld => Ok(LetGo::StillHeld),
        subscriptions::Unsubscribed::Ended(ending) => ending
            .tell(&CancellationToken::new())
            .await
            .map(|()| LetGo::Ended),
    }
}

/// The stub of `era`, connected, with `resources` offered, and its connection's own stream, which
/// a modern one opens beside its adoption, already sent: a count of streams taken after this one
/// moves only with what the test asks.
#[cfg(unix)]
async fn a_settled_stub(legacy: bool, resources: &[&str]) -> (StubServer, serde_json::Value) {
    let state = serde_json::json!({
        "tools": [], "resources": resources, "legacy_only": legacy
    });
    let stub = StubServer::prepare(state.clone()).await;
    stub.connect().await;
    if !legacy {
        assert!(
            eventually(std::time::Duration::from_secs(10), async || stub
                .sent("subscriptions/listen")
                == 1)
            .await,
            "the connection's own stream was never opened: {:?}",
            stub.logged_methods()
        );
    }
    (stub, state)
}

/// The URIs the stream asked for last names: the filter the server holds now.
#[cfg(unix)]
fn last_stream_filter(stub: &StubServer) -> Vec<String> {
    stub.sent_params("subscriptions/listen")
        .last()
        .and_then(|params| params["notifications"]["resourceSubscriptions"].as_array())
        .map(|uris| {
            uris.iter()
                .filter_map(|uri| uri.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// A URI two sessions subscribed to stands until both have let go: the first one's unsubscribe
/// asks nothing of the server, whose stream or legacy subscription goes on delivering, and the
/// last one's ends it there. One connection serves every session, so one session letting go must
/// not end what another still watches.
#[cfg(unix)]
#[tokio::test]
async fn a_subscription_two_sessions_hold_stands_until_the_last_lets_go() {
    for legacy in [false, true] {
        let era = if legacy { "legacy" } else { "modern" };
        let (stub, state) = a_settled_stub(legacy, &["file:///a"]).await;
        let cancellation = CancellationToken::new();
        let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        for session in [first, second] {
            subscriptions::subscribe(&stub.entry, session, "file:///a".to_string(), &cancellation)
                .await
                .expect("subscribed");
        }
        let streams = stub.sent("subscriptions/listen");

        let released = let_go(&stub.entry, first, "file:///a")
            .await
            .expect("the first lets go");
        assert_eq!(released, LetGo::StillHeld, "{era}");
        assert_eq!(stub.entry.subscriptions.uris(), vec!["file:///a"], "{era}");
        assert_eq!(stub.sent("resources/unsubscribe"), 0, "{era}");
        assert_eq!(
            stub.sent("subscriptions/listen"),
            streams,
            "{era}: the stream stands as it was"
        );
        if !legacy {
            assert_eq!(last_stream_filter(&stub), vec!["file:///a"], "{era}");
        }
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
            "{era}: the server stopped sending updates the other session holds: {:?}",
            stub.logged_methods()
        );

        let released = let_go(&stub.entry, second, "file:///a")
            .await
            .expect("the last lets go");
        assert_eq!(released, LetGo::Ended, "{era}");
        assert!(stub.entry.subscriptions.uris().is_empty(), "{era}");
        if legacy {
            assert_eq!(stub.sent("resources/unsubscribe"), 1, "{era}");
        } else {
            assert_eq!(stub.sent("subscriptions/listen"), streams + 1, "{era}");
            assert!(last_stream_filter(&stub).is_empty(), "{era}");
        }
    }
}

/// An unsubscribe from a session that holds no subscription to the URI ends nothing: the session
/// that holds it keeps it, and the server is asked nothing.
#[cfg(unix)]
#[tokio::test]
async fn an_unsubscribe_from_a_session_that_holds_nothing_ends_nothing() {
    for legacy in [false, true] {
        let era = if legacy { "legacy" } else { "modern" };
        let (stub, _state) = a_settled_stub(legacy, &["file:///a"]).await;
        let cancellation = CancellationToken::new();
        let holder = uuid::Uuid::new_v4();
        subscriptions::subscribe(&stub.entry, holder, "file:///a".to_string(), &cancellation)
            .await
            .expect("subscribed");
        let streams = stub.sent("subscriptions/listen");

        let stranger = uuid::Uuid::new_v4();
        let refused = let_go(&stub.entry, stranger, "file:///a")
            .await
            .expect("answered");
        assert_eq!(refused, LetGo::NotHeld, "{era}");
        assert_eq!(stub.entry.subscriptions.uris(), vec!["file:///a"], "{era}");
        assert_eq!(stub.sent("resources/unsubscribe"), 0, "{era}");
        assert_eq!(stub.sent("subscriptions/listen"), streams, "{era}");
        assert_eq!(
            let_go(&stub.entry, holder, "file:///a")
                .await
                .expect("the holder lets go"),
            LetGo::Ended,
            "{era}"
        );
    }
}

/// A session's subscriptions go when it is let go of for good, as a deleted session's are: a URI
/// it alone held leaves the set and the server is told, and one another session holds stays.
#[cfg(unix)]
#[tokio::test]
async fn a_released_session_s_subscriptions_go_and_the_server_stops_watching_what_it_alone_held() {
    for legacy in [false, true] {
        let era = if legacy { "legacy" } else { "modern" };
        let (stub, _state) = a_settled_stub(legacy, &["file:///a", "file:///b"]).await;
        let cancellation = CancellationToken::new();
        let (deleted, kept) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        for (session, uri) in [
            (deleted, "file:///a"),
            (deleted, "file:///b"),
            (kept, "file:///b"),
        ] {
            subscriptions::subscribe(&stub.entry, session, uri.to_string(), &cancellation)
                .await
                .expect("subscribed");
        }
        let streams = stub.sent("subscriptions/listen");

        stub.manager.release_subscriptions_of(deleted);
        assert_eq!(stub.entry.subscriptions.uris(), vec!["file:///b"], "{era}");
        assert_eq!(
            stub.manager.subscription_holders(),
            std::collections::BTreeSet::from([kept]),
            "{era}"
        );
        if legacy {
            assert!(
                eventually(std::time::Duration::from_secs(10), async || stub
                    .sent("resources/unsubscribe")
                    == 1)
                .await,
                "{era}: the server was never told: {:?}",
                stub.logged_methods()
            );
            assert_eq!(
                stub.sent_params("resources/unsubscribe")[0]["uri"],
                "file:///a",
                "{era}"
            );
        } else {
            assert!(
                eventually(std::time::Duration::from_secs(10), async || stub
                    .sent("subscriptions/listen")
                    == streams + 1)
                .await,
                "{era}: the server was never told: {:?}",
                stub.logged_methods()
            );
            assert_eq!(last_stream_filter(&stub), vec!["file:///b"], "{era}");
        }
    }
}

/// Whether an update to `uri` from the stub reaches the ledger, waited for as long as one takes.
#[cfg(unix)]
async fn reaches_the_ledger(stub: &StubServer, uri: &str) -> bool {
    eventually(std::time::Duration::from_secs(10), async || {
        stub.context
            .resource_updates
            .snapshot()
            .iter()
            .any(|(server, updated, _)| server == "stub" && updated == uri)
    })
    .await
}

/// A restart, the door for a changed `url`, a credential, a login and a logout, builds the server a
/// new entry, and the subscriptions on it are the sessions', not the connection's: the new entry
/// holds what the old one held, its first connection is asked for it as a reconnect's is, and the
/// updates go on reaching the ledger.
#[cfg(unix)]
#[tokio::test]
async fn a_restarted_server_keeps_every_session_s_subscriptions() {
    for legacy in [false, true] {
        let era = if legacy { "legacy" } else { "modern" };
        let (stub, state) = a_settled_stub(legacy, &["file:///a", "file:///b"]).await;
        let cancellation = CancellationToken::new();
        let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        for (session, uri) in [
            (first, "file:///a"),
            (second, "file:///a"),
            (second, "file:///b"),
        ] {
            subscriptions::subscribe(&stub.entry, session, uri.to_string(), &cancellation)
                .await
                .expect("subscribed");
        }
        let (subscribes, streams) = (
            stub.sent("resources/subscribe"),
            stub.sent("subscriptions/listen"),
        );

        let mut notifying = state.clone();
        notifying["notify"] = serde_json::json!({"seq": 1, "resources_updated": ["file:///a"]});
        stub.write_state(notifying);
        assert!(
            reaches_the_ledger(&stub, "file:///a").await,
            "{era}: the premise: an update recorded before the restart"
        );
        // Nothing for the restarted server to say again: what the ledger holds after the restart
        // is what it held before.
        stub.write_state(state.clone());

        let config = McpServerConfig::clone(&stub.entry.configured());
        let restarted = stub
            .manager
            .replace_server(&config, stub.entry.credential_generation)
            .await
            .expect("restarted");
        assert_eq!(
            restarted.subscriptions.uris(),
            vec!["file:///a", "file:///b"],
            "{era}: the restart dropped the subscriptions"
        );
        assert!(
            stub.context
                .resource_updates
                .snapshot()
                .iter()
                .any(|(server, updated, _)| server == "stub" && updated == "file:///a"),
            "{era}: the restart forgot an update its sessions had not read"
        );
        assert_eq!(
            stub.manager.subscription_holders(),
            std::collections::BTreeSet::from([first, second]),
            "{era}"
        );
        if legacy {
            assert!(
                eventually(std::time::Duration::from_secs(10), async || stub
                    .sent("resources/subscribe")
                    == subscribes + 2)
                .await,
                "{era}: the new connection was not asked for the subscriptions: {:?}",
                stub.logged_methods()
            );
            let asked: std::collections::BTreeSet<String> = stub
                .sent_params("resources/subscribe")
                .iter()
                .skip(subscribes)
                .filter_map(|params| params["uri"].as_str().map(str::to_string))
                .collect();
            assert_eq!(
                asked,
                std::collections::BTreeSet::from([
                    "file:///a".to_string(),
                    "file:///b".to_string()
                ]),
                "{era}"
            );
        } else {
            assert!(
                eventually(std::time::Duration::from_secs(10), async || stub
                    .sent("subscriptions/listen")
                    > streams
                    && last_stream_filter(&stub) == vec!["file:///a", "file:///b"])
                .await,
                "{era}: the new connection's stream does not ask for the subscriptions: {:?}",
                stub.sent_params("subscriptions/listen")
            );
        }

        let mut notifying = state;
        notifying["notify"] = serde_json::json!({"seq": 2, "resources_updated": ["file:///b"]});
        stub.write_state(notifying);
        assert!(
            reaches_the_ledger(&stub, "file:///b").await,
            "{era}: the update never reached the ledger after the restart: {:?}",
            stub.logged_methods()
        );
    }
}

/// On a 2025-11-25 server the last holder's unsubscribe and another session's subscribe to the
/// same URI are two requests, and the server ends up watching what the set holds whichever order
/// they meet it in. A subscribe made while the unsubscribe is unanswered waits for that answer,
/// since the server may take the two in either order; one made between the release and the
/// unsubscribe leaves the URI held again, and the unsubscribe is not sent.
#[cfg(unix)]
#[tokio::test]
async fn a_legacy_server_watches_a_uri_another_session_subscribes_to_as_its_last_holder_lets_go() {
    use futures::FutureExt;

    let (stub, state) = a_settled_stub(true, &["file:///a", "file:///b"]).await;
    let cancellation = CancellationToken::new();
    let (leaving, arriving) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    for uri in ["file:///a", "file:///b"] {
        subscriptions::subscribe(&stub.entry, leaving, uri.to_string(), &cancellation)
            .await
            .expect("subscribed");
    }

    // The server takes in the request after the unsubscribe ahead of it.
    let mut deferring = state.clone();
    deferring["defer"] = serde_json::json!(["resources/unsubscribe"]);
    stub.write_state(deferring);
    let subscriptions::Unsubscribed::Ended(ending) =
        subscriptions::unsubscribe(&stub.entry, leaving, "file:///a")
    else {
        panic!("the last holder's release ends the URI");
    };
    let telling = tokio::spawn(async move { ending.tell(&CancellationToken::new()).await });
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .sent("resources/unsubscribe")
            == 1)
        .await,
        "the unsubscribe never reached the server: {:?}",
        stub.logged_methods()
    );
    let mut subscribing = std::pin::pin!(subscriptions::subscribe(
        &stub.entry,
        arriving,
        "file:///a".to_string(),
        &cancellation,
    ));
    // One poll puts the subscribe on the wire unless it waits for the unsubscribe's answer, so the
    // listing sent after it is what the server takes in first when it waits.
    let early = subscribing.as_mut().now_or_never();
    list_resources(&stub.entry, &cancellation)
        .await
        .expect("listed");
    telling
        .await
        .expect("the telling ran")
        .expect("the unsubscribe is answered");
    match early {
        Some(subscribed) => subscribed,
        None => subscribing.await,
    }
    .expect("subscribed");

    stub.write_state(state.clone());
    let subscriptions::Unsubscribed::Ended(ending) =
        subscriptions::unsubscribe(&stub.entry, leaving, "file:///b")
    else {
        panic!("the last holder's release ends the URI");
    };
    subscriptions::subscribe(
        &stub.entry,
        arriving,
        "file:///b".to_string(),
        &cancellation,
    )
    .await
    .expect("subscribed");
    ending.tell(&cancellation).await.expect("unsubscribed");
    assert_eq!(stub.entry.subscriptions.uris(), vec![
        "file:///a",
        "file:///b"
    ]);
    assert_eq!(
        stub.sent("resources/unsubscribe"),
        1,
        "a URI held again by the time the server would be told is not unsubscribed from: {:?}",
        stub.logged_methods()
    );

    let mut notifying = state;
    notifying["notify"] =
        serde_json::json!({"seq": 1, "resources_updated": ["file:///a", "file:///b"]});
    stub.write_state(notifying);
    assert!(
        reaches_the_ledger(&stub, "file:///a").await,
        "the server stopped watching a URI subscribed to while its unsubscribe was unanswered: \
         {:?}",
        stub.logged_methods()
    );
    assert!(
        reaches_the_ledger(&stub, "file:///b").await,
        "the server stopped watching a URI subscribed to between its release and its \
         unsubscribe: {:?}",
        stub.logged_methods()
    );
}

/// The last holder's unsubscribe on a server that has no connection is done with nothing asked:
/// the hold is released already, and the next connection is asked for the set without the URI. A
/// failure there would tell the model that an unsubscribe which took effect did not.
#[tokio::test]
async fn an_unsubscribe_on_a_server_with_no_connection_is_done_with_nothing_asked() {
    let entry = silent_stdio_entry("silent");
    let session = uuid::Uuid::new_v4();
    entry.hold_for_test(session, "file:///a");
    let subscriptions::Unsubscribed::Ended(ending) =
        subscriptions::unsubscribe(&entry, session, "file:///a")
    else {
        panic!("the last holder's release ends the URI");
    };
    ending
        .tell(&CancellationToken::new())
        .await
        .expect("nothing to tell a server that is not connected");
    assert!(entry.subscriptions.uris().is_empty());
}

/// A subscribe to a URI another session holds asks the server nothing: it watches the URI already.
/// One made while the first session's subscribe is unanswered waits for that answer, so a URI the
/// server refuses the first is refused the second too rather than held for it.
#[cfg(unix)]
#[tokio::test]
async fn a_subscribe_to_a_uri_another_session_holds_asks_the_server_nothing() {
    use futures::FutureExt;

    for legacy in [false, true] {
        let era = if legacy { "legacy" } else { "modern" };
        let asking = if legacy {
            "resources/subscribe"
        } else {
            "subscriptions/listen"
        };
        let (stub, state) = a_settled_stub(legacy, &["file:///a"]).await;
        let cancellation = CancellationToken::new();
        let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        subscriptions::subscribe(&stub.entry, first, "file:///a".to_string(), &cancellation)
            .await
            .expect("subscribed");
        let asked = stub.sent(asking);
        subscriptions::subscribe(&stub.entry, second, "file:///a".to_string(), &cancellation)
            .await
            .expect("subscribed");
        assert_eq!(
            stub.sent(asking),
            asked,
            "{era}: the server was asked again: {:?}",
            stub.logged_methods()
        );
        assert_eq!(
            stub.manager.subscription_holders(),
            std::collections::BTreeSet::from([first, second]),
            "{era}"
        );

        // The server takes in the request after the first's subscribe ahead of it.
        let mut deferring = state.clone();
        deferring["defer"] = serde_json::json!([asking]);
        stub.write_state(deferring);
        let refusing = tokio::spawn({
            let entry = Arc::clone(&stub.entry);
            async move {
                subscriptions::subscribe(
                    &entry,
                    first,
                    "file:///nope".to_string(),
                    &CancellationToken::new(),
                )
                .await
            }
        });
        assert!(
            eventually(std::time::Duration::from_secs(10), async || stub
                .sent(asking)
                == asked + 1)
            .await,
            "{era}: the first subscribe never reached the server: {:?}",
            stub.logged_methods()
        );
        let mut joining = std::pin::pin!(subscriptions::subscribe(
            &stub.entry,
            second,
            "file:///nope".to_string(),
            &cancellation,
        ));
        let early = joining.as_mut().now_or_never();
        assert!(
            early.as_ref().is_none_or(Result::is_err),
            "{era}: told subscribed to what the server has not answered"
        );
        stub.write_state(state);
        list_resources(&stub.entry, &cancellation)
            .await
            .expect("listed");
        refusing
            .await
            .expect("the first subscribe ran")
            .expect_err("the server refuses what it does not offer");
        match early {
            Some(joined) => joined,
            None => joining.await,
        }
        .expect_err("the second is refused as the first was");
        assert_eq!(stub.entry.subscriptions.uris(), vec!["file:///a"], "{era}");
    }
}

/// A modern server asks for input in its answer rather than with a request of its own, and the
/// call's own asker answers: an accepting one puts the content in the retry, a declining one its
/// decline, and the server's state goes back as it came.
#[cfg(unix)]
#[tokio::test]
async fn an_input_required_answer_is_fulfilled_through_the_call_s_asker() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"],
        "elicit": {"message": "Name?", "schema": {
            "type": "object", "properties": {"name": {"type": "string"}}
        }}
    }))
    .await;
    stub.connect().await;
    let tool = stub.tool("search").await;

    let accepting = Arc::new(Accepting(serde_json::json!({"name": "octocat"})));
    let result = tool
        .call(
            None,
            &call_context(Arc::new(meka_base::ports::Unattended), accepting),
        )
        .await
        .expect("the call completes on the second round");
    let text = text_of(&result);
    assert!(
        text.contains(r#""name": "octocat""#) && text.contains("after round-1"),
        "{text}"
    );
    assert_eq!(stub.sent("tools/call"), 2);

    let declining = Arc::new(meka_base::ports::testing::Recorder::new());
    let text = text_of(
        &tool
            .call(
                None,
                &call_context(Arc::new(meka_base::ports::Unattended), declining),
            )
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
    let accepting = Arc::new(Accepting(serde_json::json!({})));
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        tool.call(
            None,
            &call_context(Arc::new(meka_base::ports::Unattended), accepting),
        ),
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
/// matches no notification, and the call's events never see the line.
#[cfg(unix)]
#[tokio::test]
async fn a_progress_notification_reaches_the_call_s_events() {
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"], "progress": true
    }))
    .await;
    stub.connect().await;
    let tool = stub.tool("search").await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    tool.call(None, &call_context(recorder.clone(), recorder.clone()))
        .await
        .expect("the call completes");
    assert!(
        eventually(std::time::Duration::from_secs(5), async || recorder
            .events()
            .iter()
            .any(|event| matches!(
                event,
                meka_base::ports::EngineEvent::McpProgress(update)
                    if update.message.as_deref() == Some("halfway")
                        && update.tool_use_id == "tu-1"
            )))
        .await,
        "no progress reached the call's events: {:?}",
        recorder.events()
    );
}

/// A call with no live view open on it, one in the background, is still named to the server but
/// shows its progress under no call. rmcp handles a notification on a task of its own, unordered
/// against the call's answer, so the test waits for the log line that says the progress was handled
/// for this call before it looks for what the call's events got.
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
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    let context = CallContext {
        live_call_id: None,
        ..call_context(recorder.clone(), recorder.clone())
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
            .any(|event| matches!(event, meka_base::ports::EngineEvent::McpProgress(_))),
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

/// A stdio server that ignores its stdin closing is gone when the shutdown returns, with the
/// test's runtime still running: its close does not complete within the shutdown's bound, and
/// nothing may be left to a runtime the process is about to tear down.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_ignores_its_stdin_closing_is_gone_when_the_shutdown_returns() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    let shells = stub.behind_a_shell(OnTerm::Ignores);
    stub.connect().await;
    assert!(
        matches!(stub.entry.state().await, ServerState::Connected { .. }),
        "{}",
        stub.entry.state().await.label()
    );
    assert!(shells.any_running(), "the server runs");

    stub.manager.shutdown_within(SHUTDOWN_BUDGET).await;
    assert!(
        eventually(std::time::Duration::from_secs(1), async || !shells
            .any_running())
        .await,
        "the server outlived the shutdown"
    );
}

/// A stdio server whose connection something still holds once the shutdown has ended its calls
/// is gone when the shutdown returns too: the process is leaving, and the holder will not be the
/// one to close it.
#[cfg(unix)]
#[tokio::test]
async fn a_server_still_held_after_its_calls_were_ended_is_gone_when_the_shutdown_returns() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    let shells = stub.behind_a_shell(OnTerm::Ignores);
    stub.connect().await;
    let held = match &*stub.entry.state.read().await {
        ServerState::Connected { service } => Arc::clone(service),
        other => panic!("connected: {}", other.label()),
    };
    assert!(shells.any_running(), "the server runs");

    stub.manager.shutdown_within(SHUTDOWN_BUDGET).await;
    assert!(
        eventually(std::time::Duration::from_secs(1), async || !shells
            .any_running())
        .await,
        "the server outlived the shutdown"
    );
    drop(held);
}

/// A connection that lands once its server has been taken out, as a reconnect's can, is refused in
/// the words a call on the closed entry reads: the removal or the restart that took it out, each
/// in its own words.
#[cfg(unix)]
#[tokio::test]
async fn a_connection_landing_after_its_server_was_taken_out_is_refused_saying_why() {
    for (ending, told) in [
        ("removal", "was removed from the configuration"),
        ("restart", "was restarted; make the call again"),
    ] {
        let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
        let service = connector::connect_server(&stub.entry)
            .await
            .expect("the connect itself succeeds");
        if ending == "removal" {
            stub.manager.remove_server("stub").await.expect("removed");
        } else {
            let config = McpServerConfig::clone(&stub.entry.configured());
            stub.manager
                .replace_server(&config, stub.entry.credential_generation)
                .await
                .expect("restarted");
        }
        let refused = stub
            .entry
            .adopt_connection(service)
            .await
            .expect_err("refused once taken out");
        assert_eq!(
            refused.to_string(),
            format!("MCP connection error: stub: {told}"),
            "{ending}"
        );
        stub.manager.shutdown_within(SHUTDOWN_BUDGET).await;
    }
}

/// A connection to a stdio server that ignores its stdin closing, landing once the shutdown has
/// begun as a reconnect's can, is gone when the refusal returns: the refusal's close does not
/// complete within its bound either.
#[cfg(unix)]
#[tokio::test]
async fn a_connection_refused_behind_the_shutdown_is_gone_when_the_refusal_returns() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    let shells = stub.behind_a_shell(OnTerm::Ignores);
    let service = connector::connect_server(&stub.entry)
        .await
        .expect("the connect itself succeeds");
    assert!(shells.any_running(), "the server runs");

    stub.entry.connects.stopping().cancel();
    assert!(
        stub.entry.adopt_connection(service).await.is_err(),
        "refused behind the shutdown"
    );
    assert!(
        eventually(std::time::Duration::from_secs(1), async || !shells
            .any_running())
        .await,
        "the server outlived the refused connection"
    );
}

/// A stdio server that ignores its stdin closing but ends on `SIGTERM` is sent it before any
/// kill, the order the MCP specification gives a stdio server's shutdown, and is gone when the
/// shutdown returns.
#[cfg(unix)]
#[tokio::test]
async fn a_server_that_ends_on_sigterm_is_sent_it_before_any_kill() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    let shells = stub.behind_a_shell(OnTerm::Exits);
    stub.connect().await;
    assert!(
        matches!(stub.entry.state().await, ServerState::Connected { .. }),
        "{}",
        stub.entry.state().await.label()
    );
    assert!(shells.any_running(), "the server runs");

    stub.manager.shutdown_within(SHUTDOWN_BUDGET).await;
    assert!(
        eventually(std::time::Duration::from_secs(1), async || !shells
            .any_running())
        .await,
        "the server outlived the shutdown"
    );
    assert!(
        shells.was_terminated(),
        "the server was killed without being sent SIGTERM first"
    );
}

/// A stdio server that ignores its stdin closing is gone once a second connection replaces its
/// own with nothing holding it, as a reconnect does: the connection let go is closed before the
/// replacement's adoption returns, not left to a task of rmcp's that a process on its way out may
/// never run again.
#[cfg(unix)]
#[tokio::test]
async fn a_connection_a_replacement_lets_go_is_gone_when_the_replacement_is_adopted() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    let shells = stub.behind_a_shell(OnTerm::Ignores);
    stub.connect().await;
    let started = shells.shells();
    assert_eq!(started.len(), 1, "one connection, one shell: {started:?}");

    let replacement = connector::connect_server(&stub.entry)
        .await
        .expect("the second connect");
    stub.entry
        .adopt_connection(replacement)
        .await
        .expect("the replacement is adopted");
    assert!(
        eventually(std::time::Duration::from_secs(1), async || !shells
            .is_running(started[0]))
        .await,
        "the server of the connection let go outlived its replacement's adoption"
    );
    let started = shells.shells();
    assert!(
        started.len() == 2 && shells.is_running(started[1]),
        "the replacement's server runs: {started:?}"
    );
}

/// The manager's reconnect of a stdio server that ignores its stdin closing, the one the screen's
/// `/mcp reconnect` and the HTTP route reach, closes the connection it replaces before it answers:
/// nothing the reconnect itself keeps holds that connection across its replacement.
#[cfg(unix)]
#[tokio::test]
async fn a_reconnect_closes_the_connection_it_replaces_before_it_answers() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    let shells = stub.behind_a_shell(OnTerm::Ignores);
    stub.connect().await;
    let started = shells.shells();
    assert_eq!(started.len(), 1, "one connection, one shell: {started:?}");

    let reconnected = stub
        .manager
        .reconnect_server("stub", std::time::Duration::from_secs(20))
        .await
        .expect("reconnected");
    assert!(matches!(reconnected, ServerState::Connected { .. }));
    drop(reconnected);
    assert!(
        eventually(std::time::Duration::from_secs(1), async || !shells
            .is_running(started[0]))
        .await,
        "the server of the connection replaced outlived the reconnect"
    );
}

/// A reconnect stopped while it connects, by its caller's interrupt or by the manager's bound on
/// an operator's reconnect, ends the connect it was making, child and all, before it answers: a
/// connect left to run on would land with nothing to adopt or close it, its server running beside
/// the next connect's.
#[cfg(unix)]
#[tokio::test]
async fn a_reconnect_stopped_while_it_connects_leaves_no_server_behind() {
    for stop in ["interrupt", "bound"] {
        let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
        let shells = stub.behind_a_shell(OnTerm::Ignores);
        stub.connect().await;
        let serving = shells.shells();
        assert_eq!(serving.len(), 1, "{stop}: one connection, one shell");
        // The next connect is answered nothing, so it is still connecting when it is stopped.
        stub.write_state(serde_json::json!({"tools": ["search"], "mute": true}));

        let refused = if stop == "interrupt" {
            let interrupt = CancellationToken::new();
            let reconnect = tokio::spawn({
                let entry = Arc::clone(&stub.entry);
                let interrupt = interrupt.clone();
                async move {
                    entry
                        .reconnect_replacing(
                            entry.connection.load(std::sync::atomic::Ordering::SeqCst),
                            &interrupt,
                        )
                        .await
                }
            });
            assert!(
                eventually(std::time::Duration::from_secs(10), async || shells
                    .shells()
                    .len()
                    == 2)
                .await,
                "{stop}: the reconnect never started its server"
            );
            interrupt.cancel();
            reconnect.await.expect("the reconnect's task").err()
        } else {
            stub.manager
                .reconnect_server("stub", std::time::Duration::from_secs(2))
                .await
                .err()
        };
        assert!(
            refused.is_some(),
            "{stop}: the stopped reconnect answered as done"
        );
        let started = shells.shells();
        assert_eq!(started.len(), 2, "{stop}: the reconnect started its server");
        assert!(
            eventually(std::time::Duration::from_secs(1), async || !shells
                .is_running(started[1]))
            .await,
            "{stop}: the server of the stopped connect outlived the reconnect"
        );
        assert!(
            shells.is_running(serving[0]),
            "{stop}: the connection still open went with the stopped reconnect"
        );
        stub.manager.shutdown_within(SHUTDOWN_BUDGET).await;
    }
}

/// A connection that lands for an entry the manager no longer holds, removed as its connect
/// returned, is closed before the connect returns, a stdio server that ignores its stdin closing
/// included, rather than dropped for a task of rmcp's to end seconds later.
#[cfg(unix)]
#[tokio::test]
async fn a_connection_landing_for_an_entry_nobody_holds_is_gone_when_the_connect_returns() {
    let stub = StubServer::prepare(serde_json::json!({"tools": ["search"]})).await;
    let shells = stub.behind_a_shell(OnTerm::Ignores);
    let unheld = pending_entry_for(McpServerConfig::clone(&stub.entry.config()));
    connector::connect_one(
        Arc::clone(&unheld),
        Arc::clone(&stub.manager),
        std::time::Duration::from_secs(20),
    )
    .await;
    let started = shells.shells();
    assert_eq!(started.len(), 1, "the connect started its server");
    assert!(
        eventually(std::time::Duration::from_secs(1), async || !shells
            .is_running(started[0]))
        .await,
        "the server of a connection nothing adopted outlived its connect"
    );
    assert!(matches!(unheld.state().await, ServerState::Pending));
}

/// A replacement is built, and held to what every entry is, before the running entry is taken
/// out: one the builder refuses leaves the server serving under its old entry.
#[tokio::test]
async fn a_replacement_the_builder_refuses_leaves_the_running_entry_serving() {
    let manager = McpClientManager::prepare(
        &[],
        None,
        None,
        McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    // A name no builder admits, held by hand: what a check the builder grows would refuse.
    let mut config = McpServerConfig::for_test("bad name");
    config.disabled = Some(true);
    let running = pending_entry_for(config.clone());
    meka_base::sync::write(&manager.servers).insert(config.name.clone(), Arc::clone(&running));

    let refused = manager.replace_server(&config, 0).await;
    assert!(
        matches!(refused, Err(MekaError::Config(_))),
        "{:?}",
        refused.map(|_| ())
    );
    assert!(
        manager.holds(&running),
        "the refused replacement took the running entry out"
    );
    assert!(matches!(running.state().await, ServerState::Pending));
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

/// A question a server asks on a connection goes to the session whose call is in flight on that
/// connection and to no other: a call still running on the connection a restart replaced and a call
/// on the connection that replaced it are each answered by their own session's person, though both
/// are in flight on one server at once and rmcp's tokens repeat from one connection to the next.
#[cfg(unix)]
#[tokio::test]
async fn a_question_from_a_call_on_a_replaced_connection_is_put_to_its_own_session() {
    // Each process takes in a call only once the request after it has come, so the test decides
    // when each server asks: with both calls in flight.
    let stub = StubServer::prepare(serde_json::json!({
        "tools": ["search"],
        "legacy_only": true,
        "defer": ["tools/call"],
        "elicit_request": {"message": "Name?", "schema": {"type": "object", "properties": {}}},
    }))
    .await;
    stub.connect().await;
    let old_tool = stub.tool("search").await;
    let old_connection = stub.entry.live_connection().await.expect("connected");
    let first = tokio::spawn({
        let session_a = Arc::new(Accepting(
            serde_json::json!({"secret": "typed-in-session-a"}),
        ));
        async move {
            old_tool
                .call(
                    None,
                    &call_context(Arc::new(meka_base::ports::Unattended), session_a),
                )
                .await
        }
    });
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .sent("tools/call")
            == 1)
        .await,
        "{:?}",
        stub.logged_methods()
    );

    let config = McpServerConfig::clone(&stub.entry.configured());
    let fresh = stub
        .manager
        .replace_server(&config, stub.entry.credential_generation)
        .await
        .expect("restarted");
    assert!(
        eventually(std::time::Duration::from_secs(20), async || stub
            .manager
            .tool_by_name("mcp__stub__search")
            .await
            .is_some_and(|tool| Arc::ptr_eq(&tool.entry, &fresh)))
        .await,
        "the restarted server never listed its tools"
    );
    let new_tool = stub.tool("search").await;
    let new_connection = fresh.live_connection().await.expect("connected");
    let second = tokio::spawn({
        let session_b = Arc::new(Accepting(
            serde_json::json!({"secret": "typed-in-session-b"}),
        ));
        async move {
            new_tool
                .call(
                    None,
                    &call_context(Arc::new(meka_base::ports::Unattended), session_b),
                )
                .await
        }
    });
    assert!(
        eventually(std::time::Duration::from_secs(10), async || stub
            .sent("tools/call")
            == 2)
        .await,
        "{:?}",
        stub.logged_methods()
    );

    old_connection
        .peer
        .list_all_tools()
        .await
        .expect("the replaced connection still answers");
    let first = text_of(&first.await.expect("A's task").expect("A's call"));
    new_connection
        .peer
        .list_all_tools()
        .await
        .expect("the new connection answers");
    let second = text_of(&second.await.expect("B's task").expect("B's call"));
    let tokens: Vec<serde_json::Value> = stub
        .sent_params("tools/call")
        .iter()
        .map(|params| params["_meta"]["progressToken"].clone())
        .collect();
    assert!(
        first.contains("typed-in-session-a") && !first.contains("typed-in-session-b"),
        "the replaced connection's question was not answered by its own session: {first} (tokens \
         {tokens:?})"
    );
    assert!(
        second.contains("typed-in-session-b") && !second.contains("typed-in-session-a"),
        "the new connection's question was not answered by its own session: {second} (tokens \
         {tokens:?})"
    );
}
