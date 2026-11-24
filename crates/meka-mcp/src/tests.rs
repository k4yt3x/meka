#[cfg(unix)]
use super::testing::logged;
#[cfg(all(unix, feature = "serve"))]
use super::testing::{AcceptingFrontend, call_context};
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

/// `trust_read_only_hint = false` is the knob that keeps an unsandboxed MCP tool out of the
/// `read` tier on a server whose self-classification the user does not accept. Without it, a
/// server advertising `readOnlyHint: true` for a tool that in fact writes gets to write while
/// The advertised-tool bound is a residency bound: the list is held per session and re-sent in
/// every request's tools array, so an unbounded one is a per-turn cost, not a one-off.
#[test]
fn an_over_advertising_server_is_capped_at_the_tool_ceiling() {
    let under: Vec<usize> = (0..MAX_MCP_TOOLS_PER_SERVER).collect();
    assert_eq!(
        cap_advertised_tools(under, "s").len(),
        MAX_MCP_TOOLS_PER_SERVER,
        "a server exactly at the ceiling keeps everything"
    );

    let over: Vec<usize> = (0..MAX_MCP_TOOLS_PER_SERVER + 250).collect();
    let capped = cap_advertised_tools(over, "s");
    assert_eq!(capped.len(), MAX_MCP_TOOLS_PER_SERVER);
    assert_eq!(
        capped.first().copied(),
        Some(0),
        "the kept ones are the first, not an arbitrary slice"
    );
}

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
    // but a label. `"none"` was worse: a required level of `None` is permitted at every tier,
    // so the tool ran even at `--permission none`. This test asserted the invariant in its name
    // while only ever passing `Some(Unrestricted)` and `None`.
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
/// Without this second half the fix would be a lockout: a distrusted server's tool could never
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
/// A server can accept a request and then go quiet, and the resource and prompt helpers awaited
/// that unconditionally: the tool call parked, the turn with it, and pressing stop did not
/// reach it either, because the token the tool was handed went unused. `call_tool_once` had
/// both bounds from the start; these six were the asymmetry.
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
/// a server advertising no hint at all and a server whose hint was refused both printed
/// `default_permission` and read identically. The one place the setting is observable showed
/// nothing of it.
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

/// Build a bare server entry in `Pending` state for pure-state tests. No network, no process
/// spawn.
/// The configured `connect_timeout` has to reach the request helpers, not just `tools/list`.
///
/// `bounded` hardcoded the module default, so `[mcp].connect_timeout` governed
/// discovery and silently not `resources/read`, `prompts/get` or any of the other four. An
/// operator who raised it for a slow server still had those calls cut at the default, and one
/// who lowered it still waited the default.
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
            "{}/../../tests/fixtures/mcp_stub_server.py",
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
            "{}/../../tests/fixtures/mcp_stub_server.py",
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
#[cfg(all(unix, feature = "serve"))]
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
#[cfg(all(unix, feature = "serve"))]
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
            &call_context(Arc::new(AcceptingFrontend(serde_json::json!({})))),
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
#[cfg(all(unix, feature = "serve"))]
struct TokenServer {
    token: std::sync::Mutex<String>,
    handshakes: std::sync::atomic::AtomicUsize,
    /// Whether `prompts/list` is rejected as unauthorized whatever token it carries, as a
    /// server does that accepts the handshake and checks its calls.
    prompts_unauthorized: std::sync::atomic::AtomicBool,
}

#[cfg(all(unix, feature = "serve"))]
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
#[cfg(all(unix, feature = "serve"))]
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
#[cfg(all(unix, feature = "serve"))]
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
            "{}/../../tests/fixtures/mcp_stub_server.py",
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
                .on_a_connection(&CancellationToken::new(), |peer| async move {
                    peer.call_tool(rmcp::model::CallToolRequestParams::new("search"))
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
        .on_a_connection(&CancellationToken::new(), |peer| async move {
            peer.call_tool(rmcp::model::CallToolRequestParams::new("search"))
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
    subscriptions::subscribe(&entry, "file:///a".to_string(), &CancellationToken::new())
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
                .on_a_connection(&CancellationToken::new(), |peer| async move {
                    peer.call_tool(rmcp::model::CallToolRequestParams::new("search"))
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
    entry.connects.retire("stub", service);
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
                .on_a_connection(&CancellationToken::new(), |peer| async move {
                    peer.call_tool(rmcp::model::CallToolRequestParams::new("search"))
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
/// This was a `OnceLock`, justified by the spec's "immutable for the lifetime of the
/// connection". A reconnect is a new connection, so a server redeployed with different
/// instructions -- or with none -- kept feeding the first handshake's text into the model's
/// context every turn for the life of the process.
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
        frontend: Arc::new(meka_base::frontend::testing::RecordingFrontend::new()),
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
#[cfg(unix)]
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
        removed: CancellationToken::new(),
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
/// file. Connected anyway, the literal `Bearer ${TOKEN}` went to the third party; the server is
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
