use meka_base::config::BuiltinToolFilter;

use super::*;

/// A gate resolves a built-in through the registry, so `[tools] tool_permissions` applies.
///
/// The override lives on the registry and the tool object knows nothing about it, so asking
/// the tool admits a probe the operator put out of reach. Every other tool-gate test drives a
/// stub resolver and cannot see this: replacing `GateToolset::resolve`'s body with
/// `Some(Permission::Read)` leaves them all green.
#[test]
fn a_gate_resolves_a_builtin_through_the_registry_so_overrides_apply() {
    let toolset = |overrides: HashMap<String, Permission>| GateToolset {
        mcp: None,
        core: crate::session::CoreMaterials {
            sandbox_enabled: false,
            sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
            builtin_filter: BuiltinToolFilter::from_config(None, Vec::new(), overrides),
            ..crate::session::CoreMaterials::for_test()
        },
        read_boundary: meka_base::workspace::ReadBoundary::unconfined(
            &meka_base::paths::Directories::new(None, None),
        ),
        network: meka_base::config::Network::Host,
        resolution: std::sync::OnceLock::new(),
    };
    use meka_base::schedule::GateTools;

    assert_eq!(
        toolset(HashMap::new()).resolve("web_fetch"),
        Some(Permission::Read),
        "unconfigured, `web_fetch` is a read-only probe and a legitimate gate"
    );

    let raised = toolset(HashMap::from([(
        "web_fetch".to_string(),
        Permission::Unrestricted,
    )]));
    assert_eq!(
        raised.resolve("web_fetch"),
        Some(Permission::Unrestricted),
        "an operator who raised it must be obeyed here as well as at dispatch"
    );
    assert!(
        meka_base::schedule::gate_probe_is_authorized(
            &meka_base::schedule::GateProbe::Tool {
                name: "web_fetch".to_string(),
                arguments: serde_json::json!({}),
            },
            Permission::Unrestricted,
            Some(&raised),
        )
        .is_err(),
        "and the door must then refuse it at every level, since a gate needs `read` exactly"
    );
}

/// A gate holds the process's network setting: under `[permissions].network = "none"` the
/// session has no `web_fetch`, and a gate must not get one on a timer either.
#[test]
fn a_gate_has_no_web_fetch_where_the_network_is_off() {
    use meka_base::schedule::GateTools;
    let toolset = |network| GateToolset {
        mcp: None,
        core: crate::session::CoreMaterials::for_test(),
        read_boundary: meka_base::workspace::ReadBoundary::unconfined(
            &meka_base::paths::Directories::new(None, None),
        ),
        network,
        resolution: std::sync::OnceLock::new(),
    };
    assert_eq!(
        toolset(meka_base::config::Network::Host).resolve("web_fetch"),
        Some(Permission::Read)
    );
    assert_eq!(
        toolset(meka_base::config::Network::None).resolve("web_fetch"),
        None,
        "a probe reached a tool the session's network setting withholds"
    );
}

/// A gate that reaches `shell_execute` runs it confined, or not at all.
///
/// `shell_execute` resolves to `read` wherever a sandbox is usable, so a session at `read`
/// can name it as a gate probe and get an arbitrary command on a timer. That is allowed, and it
/// rests entirely on the pairing asserted here: the level that admits it as a probe is the same
/// level that forces `Confinement::ReadOnly`, and where the sandbox is unavailable the tool
/// resolves above `read` and the gate door refuses it instead. The registry a gate dispatches
/// through is built at `read` precisely so the second door cannot be reached with
/// `unrestricted`, the only level that would spawn unconfined.
///
/// A gate's tool call goes all the way through: registry, dispatch, flatten, and the success
/// flag the `succeeded` predicate reads.
///
/// Every other tool-gate test drives a stub, so without this a mutation sweep could empty
/// `flatten_tool_text` (every `changed` gate fires once and never again) or invert
/// `!output.is_error` and stay green.
#[tokio::test]
async fn a_gate_tool_call_returns_the_tools_text_and_its_success() {
    use meka_base::schedule::GateTools;
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("watched.json");
    std::fs::write(&path, r#"{"chats": ["one"]}"#).expect("write");

    let toolset = GateToolset {
        mcp: None,
        core: crate::session::CoreMaterials {
            sandbox_enabled: false,
            sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
            builtin_filter: BuiltinToolFilter::from_config(None, Vec::new(), HashMap::new()),
            ..crate::session::CoreMaterials::for_test()
        },
        read_boundary: meka_base::workspace::ReadBoundary::unconfined(
            &meka_base::paths::Directories::new(None, None),
        ),
        network: meka_base::config::Network::Host,
        resolution: std::sync::OnceLock::new(),
    };

    let outcome = toolset
        .call(
            "file_read",
            &serde_json::json!({ "path": path.to_string_lossy() }),
            std::time::Duration::from_secs(10),
            Some(directory.path()),
            None,
        )
        .await
        .expect("the tool is registered and the file is there");
    assert!(
        outcome.text.contains("chats"),
        "the probe carries what the tool returned, not an empty string: {:?}",
        outcome.text
    );
    assert!(
        outcome.succeeded,
        "a tool that did not error reads as success"
    );

    let missing = toolset
        .call(
            "file_read",
            &serde_json::json!({ "path": directory.path().join("absent").to_string_lossy() }),
            std::time::Duration::from_secs(10),
            Some(directory.path()),
            None,
        )
        .await;
    // Whether an absent path is an `Err` or an `is_error` result is the tool's business; what
    // matters is that it is not reported as a success.
    assert!(
        missing.as_ref().map(|outcome| outcome.succeeded) != Ok(true),
        "and one that failed does not: {missing:?}"
    );
}

/// A probe for a session that records no directory reads where the process runs, as its shell
/// probe would, with reads confined to the session's own directories: the process directory is
/// the probe's, held as every working directory is held.
#[tokio::test]
async fn a_gate_probe_for_a_session_with_no_directory_reads_in_the_process_directory() {
    use meka_base::schedule::GateTools;
    let toolset = GateToolset {
        mcp: None,
        core: crate::session::CoreMaterials {
            sandbox_enabled: false,
            sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
            builtin_filter: BuiltinToolFilter::from_config(None, Vec::new(), HashMap::new()),
            ..crate::session::CoreMaterials::for_test()
        },
        read_boundary: meka_base::workspace::ReadBoundary {
            confined: true,
            base: Vec::new(),
            directories: meka_base::paths::Directories::new(None, None),
        },
        network: meka_base::config::Network::Host,
        resolution: std::sync::OnceLock::new(),
    };

    // This crate's manifest, read and never written, in the directory `cargo test` runs in.
    let outcome = toolset
        .call(
            "file_read",
            &serde_json::json!({ "path": "Cargo.toml" }),
            std::time::Duration::from_secs(10),
            None,
            None,
        )
        .await;
    assert!(
        outcome
            .as_ref()
            .is_ok_and(|outcome| outcome.succeeded && outcome.text.contains("[package]")),
        "the probe read the process directory: {outcome:?}"
    );
}

/// A dispatcher with no MCP manager cannot have anything mid-handshake.
#[test]
fn a_gate_without_mcp_never_claims_a_server_is_still_connecting() {
    use meka_base::schedule::GateTools;
    let toolset = GateToolset {
        mcp: None,
        core: crate::session::CoreMaterials {
            sandbox_enabled: false,
            sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
            builtin_filter: BuiltinToolFilter::from_config(None, Vec::new(), HashMap::new()),
            ..crate::session::CoreMaterials::for_test()
        },
        read_boundary: meka_base::workspace::ReadBoundary::unconfined(
            &meka_base::paths::Directories::new(None, None),
        ),
        network: meka_base::config::Network::Host,
        resolution: std::sync::OnceLock::new(),
    };
    assert!(
        !toolset.is_still_connecting("mcp__anything__at_all"),
        "otherwise every unresolvable tool gate is reported as merely starting up, forever"
    );
}

/// Both halves are asserted, because either alone is satisfiable by a broken build: a probe
/// that is always refused is confined vacuously, and one that always runs is not confined at
/// all.
#[test]
fn a_gate_may_admit_execute_command_only_where_it_will_be_sandboxed() {
    let toolset =
        |sandbox_enabled: bool, capability: meka_base::sandbox::SandboxCapability| GateToolset {
            mcp: None,
            core: crate::session::CoreMaterials {
                sandbox_enabled,
                sandbox_capability: capability,
                ..crate::session::CoreMaterials::for_test()
            },
            read_boundary: meka_base::workspace::ReadBoundary::unconfined(
                &meka_base::paths::Directories::new(None, None),
            ),
            network: meka_base::config::Network::Host,
            resolution: std::sync::OnceLock::new(),
        };
    use meka_base::schedule::GateTools;
    let probe = meka_base::schedule::GateProbe::Tool {
        name: "shell_execute".to_string(),
        arguments: serde_json::json!({ "command": "true" }),
    };

    // Whatever this platform's usable backend is; the rule under test is "anything but
    // `Unavailable`", not any particular one.
    #[cfg(target_os = "linux")]
    let usable = meka_base::sandbox::SandboxCapability::Landlock { abi_version: 5 };
    #[cfg(target_os = "macos")]
    let usable = meka_base::sandbox::SandboxCapability::SandboxExec;
    #[cfg(target_os = "windows")]
    let usable = meka_base::sandbox::SandboxCapability::RestrictedToken;

    let sandboxed = toolset(true, usable);
    assert_eq!(
        sandboxed.resolve("shell_execute"),
        Some(Permission::Read),
        "with a usable sandbox the shell is a read-level tool"
    );
    assert!(
        meka_base::schedule::gate_probe_is_authorized(&probe, Permission::Read, Some(&sandboxed))
            .is_ok(),
        "so a gate at `read` may call it, the door this test exists to bound"
    );
    assert_eq!(
        GateToolset::dispatch_permission().get(),
        Permission::Read,
        "and it is dispatched at `read`, which is what makes `Confinement::resolve` confine it: \
             `unrestricted` is the only level that spawns a bare shell"
    );

    let unconfined = toolset(false, meka_base::sandbox::SandboxCapability::Unavailable);
    assert_eq!(
        unconfined.resolve("shell_execute"),
        Some(Permission::Unrestricted),
        "with no sandbox it is not a read-level tool"
    );
    assert!(
        matches!(
            meka_base::schedule::gate_probe_is_authorized(
                &probe,
                Permission::Unrestricted,
                Some(&unconfined)
            ),
            Err(meka_base::schedule::GateRefusal::ToolNotReadOnly(_))
        ),
        "so the gate door refuses it at every level, rather than running a command with no \
             boundary on a timer"
    );
}

/// A gate that names `tool_call` is refused by the gate door every creation and every sweep
/// asks, whatever the tool it would call, with what to name instead, and `schedule_create` says
/// so to the model; a tool named directly is judged by its level.
#[tokio::test]
async fn a_gate_naming_tool_call_is_refused_with_the_tool_to_name() {
    use meka_base::schedule::{GateProbe, GateRefusal, GateTools, gate_probe_is_authorized};
    let toolset = std::sync::Arc::new(GateToolset {
        mcp: None,
        core: crate::session::CoreMaterials {
            sandbox_enabled: false,
            sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
            builtin_filter: BuiltinToolFilter::from_config(None, Vec::new(), HashMap::new()),
            ..crate::session::CoreMaterials::for_test()
        },
        read_boundary: meka_base::workspace::ReadBoundary::unconfined(
            &meka_base::paths::Directories::new(None, None),
        ),
        network: meka_base::config::Network::Host,
        resolution: std::sync::OnceLock::new(),
    });
    let probe = |name: &str, arguments: serde_json::Value| GateProbe::Tool {
        name: name.to_string(),
        arguments,
    };
    let indirect = probe(
        CALL_TOOL_NAME,
        serde_json::json!({"name": "file_read", "arguments": {"path": "x"}}),
    );
    assert!(toolset.stands_for_another(CALL_TOOL_NAME));
    assert!(!toolset.stands_for_another("file_read"));
    assert_eq!(
        gate_probe_is_authorized(&indirect, Permission::Unrestricted, Some(&*toolset)),
        Err(GateRefusal::ToolStandsForAnother)
    );
    assert!(
        gate_probe_is_authorized(
            &probe("file_read", serde_json::json!({"path": "x"})),
            Permission::Unrestricted,
            Some(&*toolset)
        )
        .is_ok()
    );

    let store = meka_store::Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let registry = ToolRegistry::new();
    registry.register_call_tool_for_test();
    let create = schedule::ScheduleCreateTool {
        registry: registry.handle(),
        store: store.clone(),
        config: meka_base::config::ResolvedScheduleConfig::default(),
        gate_tools: Some(toolset),
        site: crate::session::ToolSite::for_test()
            .with_permission(meka_base::permission::SharedPermission::new(
                Permission::Unrestricted,
                meka_base::permission::EnabledPermissions::ALL,
            ))
            .with_session_id(crate::session::SharedSessionId::new(Some(session))),
    };
    let refused = create
        .execute(
            serde_json::json!({
                "prompt": "x",
                "every": "1h",
                "gate": {"check": {
                    "tool": CALL_TOOL_NAME,
                    "arguments": {"name": "file_read", "arguments": {"path": "x"}},
                }},
            }),
            crate::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
        )
        .await
        .expect_err("no schedule is planted");
    let said = ToolOutput::from_error(&refused).text_content();
    assert!(
        said.contains("'tool_call'") && said.contains("names that tool"),
        "{said}"
    );
    assert!(
        store
            .schedule_store()
            .list_schedules(session)
            .await
            .expect("listed")
            .is_empty()
    );
}
