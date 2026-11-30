use meka_base::{config::BuiltinToolFilter, conversation::Role};
use meka_store::Store;

use super::*;
use crate::{
    testing::shared_permission_for_test,
    tests::{checklist_for_test, tool_registry_for_test, tool_registry_for_test_with_filter},
};

/// The shell tool the production builder hands out writes into the process-wide grant ledger,
/// not one of its own: `WindowsGrants` is a singleton because a sub-agent finishing its task
/// must not revoke ACEs the parent is still writing through, and every other Windows test
/// builds its tool by hand with a fresh `WindowsGrants::default()`.
///
/// Asserted behaviorally rather than by identity because `ToolRegistry` hands back
/// `Arc<dyn Tool>` with no downcast: run a real confined command through the registry's own
/// `shell_execute`, then ask the process ledger whether it heard about the root.
#[cfg(windows)]
#[tokio::test]
async fn the_shell_the_registry_builds_grants_through_the_process_ledger() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = meka_base::workspace::canonical_for_test(temp.path());

    let permission = meka_base::permission::SharedPermission::new(
        meka_base::permission::Permission::Workspace,
        meka_base::permission::EnabledPermissions::ALL,
    );
    let store = Store::for_test().await;
    let sandbox_capability = meka_base::sandbox::detect();
    let registry = ToolRegistry::build_default_for_test(
        &crate::session::SessionMaterials {
            providers: std::sync::Arc::new(meka_provider::ProviderRegistry::for_test(
                store.token_store(),
                &["test-profile"],
            )),
            core: crate::session::CoreMaterials {
                web_client: meka_base::config::WebClientConfig::default(),
                sandbox_enabled: true,
                sandbox_capability: sandbox_capability.clone(),
                sandbox_backend: meka_base::config::SandboxBackend::Landlock,
                backend_probe: meka_base::sandbox::BackendProbe::Ok(sandbox_capability),
                builtin_filter: BuiltinToolFilter::default(),
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: Default::default(),
                directories: meka_base::paths::Directories::new(None, None),
            },
            skills: meka_base::skills::SkillCache::for_root(None),
            skills_agent_managed: false,
            memories: meka_store::memory::MemoryStore::detached(),
            schedule: meka_base::config::ResolvedScheduleConfig::default(),
            background: meka_base::config::ResolvedBackgroundConfig::default(),
            ..crate::session::SessionMaterials::for_test(store)
        },
        &crate::session::SessionCells {
            session_id: crate::session::SharedSessionId::default(),
            project: Default::default(),
            checklist: checklist_for_test(),
            background_tasks: crate::background::BackgroundTasks::default(),
            ..crate::session::SessionCells::for_test(
                permission,
                meka_base::workspace::SharedCwd::new(workspace.clone()),
                meka_base::workspace::SharedRoots::new(vec![workspace.clone()]),
            )
        },
        &crate::session::AgentOptions::for_test(),
        crate::subagent::no_children_for_test(),
    )
    .expect("registry builds");

    let shell_execute = registry
        .get("shell_execute")
        .expect("shell_execute is registered");
    let result = shell_execute
        .execute(
            serde_json::json!({"command": "cmd /c echo ok"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    assert!(result.is_ok(), "the confined command must run: {result:?}");

    let granted = meka_base::sandbox::windows::process_grants().granted_roots();
    assert!(
        granted.contains(&workspace),
        "the registry's shell must grant through the process-wide ledger, but it holds \
             {granted:?} and not {}",
        workspace.display()
    );
}

/// The registry's write boundary is bound to the session's own permission cell, so moving that
/// cell moves the boundary. Building the shared `WriteScope` from a permanently-`Unrestricted`
/// handle instead would sever the session's level from `file_write`, `file_edit`,
/// `scratchpad_save_file` and `shell_execute` at once, failing open in one line.
///
/// Driven through the production builder and the real tool rather than through the helpers,
/// because the helpers are what that edit leaves working.
#[tokio::test]
async fn the_write_boundary_follows_the_session_permission_cell() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = meka_base::workspace::canonical_for_test(temp.path());
    let outside = meka_base::workspace::canonical_for_test(std::env::temp_dir())
        .join(format!("meka-outside-{}.txt", uuid::Uuid::new_v4()));

    let permission = meka_base::permission::SharedPermission::new(
        meka_base::permission::Permission::Workspace,
        meka_base::permission::EnabledPermissions::ALL,
    );
    let store = Store::for_test().await;
    let sandbox_capability = meka_base::sandbox::detect();
    let registry = ToolRegistry::build_default_for_test(
        &crate::session::SessionMaterials {
            providers: std::sync::Arc::new(meka_provider::ProviderRegistry::for_test(
                store.token_store(),
                &["test-profile"],
            )),
            core: crate::session::CoreMaterials {
                web_client: meka_base::config::WebClientConfig::default(),
                sandbox_enabled: true,
                sandbox_capability: sandbox_capability.clone(),
                sandbox_backend: meka_base::config::SandboxBackend::Landlock,
                backend_probe: meka_base::sandbox::BackendProbe::Ok(sandbox_capability),
                builtin_filter: BuiltinToolFilter::default(),
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: Default::default(),
                directories: meka_base::paths::Directories::new(None, None),
            },
            skills: meka_base::skills::SkillCache::for_root(None),
            skills_agent_managed: false,
            memories: meka_store::memory::MemoryStore::detached(),
            schedule: meka_base::config::ResolvedScheduleConfig::default(),
            background: meka_base::config::ResolvedBackgroundConfig::default(),
            ..crate::session::SessionMaterials::for_test(store)
        },
        &crate::session::SessionCells {
            session_id: crate::session::SharedSessionId::default(),
            project: Default::default(),
            checklist: checklist_for_test(),
            background_tasks: crate::background::BackgroundTasks::default(),
            ..crate::session::SessionCells::for_test(
                permission.clone(),
                meka_base::workspace::SharedCwd::new(workspace.clone()),
                meka_base::workspace::roots_for_test(),
            )
        },
        &crate::session::AgentOptions::for_test(),
        crate::subagent::no_children_for_test(),
    )
    .expect("registry builds");

    let file_write = registry
        .get("file_write")
        .expect("file_write is registered");
    let write_outside = || {
        file_write.execute(
            serde_json::json!({
                "path": outside.to_str().expect("path"),
                "content": "payload",
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
    };

    // At `workspace` the cell confines it.
    //
    // Either refusal shape counts. `file_write` returns `Err(MekaError::ToolExecution)` from
    // `resolve_write_target` while `file_edit` returns `Ok(ToolOutput { is_error: true })`;
    // both reach the model as a failed tool call, and pinning one here would make this test
    // fail for a reason that has nothing to do with the boundary.
    let refused = write_outside().await;
    let refused_message = match &refused {
        Err(error) => error.to_string(),
        Ok(output) => {
            assert!(
                output.is_error,
                "at `workspace` a write outside every root must be refused: {output:?}"
            );
            output.text_content()
        }
    };
    assert!(
        refused_message.contains("outside the workspace"),
        "the refusal must name the boundary: {refused_message}"
    );
    assert!(
        !outside.exists(),
        "and must not have been written: {}",
        outside.display()
    );

    // The same registry, the same tool object, one cell mutation later.
    permission.set_unchecked(meka_base::permission::Permission::Unrestricted);
    let allowed = write_outside().await.expect("write");
    assert!(
        !allowed.is_error,
        "at `unrestricted` the same write must land: {allowed:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&outside).expect("read back"),
        "payload"
    );
    let _ = std::fs::remove_file(&outside);
}

fn load_tool_use(id: &str, target: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.to_string(),
            name: LOAD_TOOL_NAME.to_string(),
            input: serde_json::json!({ "name": target }),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    }
}

fn tool_result(use_id: &str, body: &str, is_error: bool) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: use_id.to_string(),
            content: vec![ToolResultContent::Text {
                text: body.to_string(),
            }],
            is_error,
            display: None,
        }],
        provider_fields: None,
    }
}

#[test]
fn extract_loaded_tool_names_empty() {
    assert!(extract_loaded_tool_names(&[]).is_empty());
}

/// The scanner has one name. A call under any other name, however close, loads nothing: a
/// store's history carries the meta-tool under the one name the ledger gives it, so nothing
/// here tolerates a second spelling.
#[test]
fn a_call_under_any_other_name_loads_nothing() {
    let loaded = vec![
        load_tool_use("u1", "scratchpad_read"),
        tool_result("u1", "loaded", false),
    ];
    assert!(extract_loaded_tool_names(&loaded).contains("scratchpad_read"));

    let mut other = loaded.clone();
    let ContentBlock::ToolUse { name, .. } = &mut other[0].content[0] else {
        panic!("the first block is the call");
    };
    *name = "not_the_loader".to_string();
    assert!(extract_loaded_tool_names(&other).is_empty());
}

#[test]
fn extract_loaded_tool_names_single_success() {
    let messages = vec![
        load_tool_use("u1", "scratchpad_read"),
        tool_result("u1", "loaded", false),
    ];
    let loaded = extract_loaded_tool_names(&messages);
    assert_eq!(loaded.len(), 1);
    assert!(loaded.contains("scratchpad_read"));
}

#[test]
fn extract_loaded_tool_names_from_a_batch() {
    let messages = vec![
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "u1".to_string(),
                name: LOAD_TOOL_NAME.to_string(),
                input: serde_json::json!({"name": ["alpha", "beta"]}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        tool_result("u1", "loaded", false),
    ];
    let loaded = extract_loaded_tool_names(&messages);
    assert_eq!(loaded.len(), 2);
    assert!(loaded.contains("alpha") && loaded.contains("beta"));
}

#[test]
fn load_tool_names_dedups_and_caps() {
    let input = serde_json::json!({"name": ["a", "a", "b"]});
    assert_eq!(load_tool_names(&input), vec![
        "a".to_string(),
        "b".to_string()
    ]);

    let many: Vec<String> = (0..MAX_LOAD_TOOL_BATCH + 5)
        .map(|index| format!("tool_{index}"))
        .collect();
    let input = serde_json::json!({"name": many});
    assert_eq!(load_tool_names(&input).len(), MAX_LOAD_TOOL_BATCH);
}

#[test]
fn load_tool_names_rejects_a_non_string_name() {
    assert!(load_tool_names(&serde_json::json!({})).is_empty());
    assert!(load_tool_names(&serde_json::json!({"name": 7})).is_empty());
    assert!(load_tool_names(&serde_json::json!({"name": [7, false]})).is_empty());
}

#[tokio::test]
async fn background_is_absent_until_enabled_and_present_after() {
    let registry = ToolRegistry::new();
    registry.register_deferred_fixture("fixture_alpha");
    let has_background = |registry: &ToolRegistry| {
        registry
            .definitions_active_with_loaded(&["fixture_alpha".to_string()])
            .iter()
            .any(|definition| {
                definition
                    .parameters
                    .get("properties")
                    .and_then(|properties| properties.get(BACKGROUND_PARAMETER))
                    .is_some()
            })
    };

    assert!(
        !has_background(&registry),
        "a parameter the model can see but cannot use is worse than one it cannot see"
    );
    registry.enable_background();
    assert!(has_background(&registry));
}

#[test]
fn extract_loaded_tool_names_error_excluded() {
    let messages = vec![
        load_tool_use("u1", "missing_tool"),
        tool_result("u1", "Error: not registered", true),
    ];
    assert!(extract_loaded_tool_names(&messages).is_empty());
}

#[test]
fn extract_loaded_tool_names_orphan_use() {
    // tool_load was issued but the tool_result hasn't arrived yet.
    let messages = vec![load_tool_use("u1", "scratchpad_read")];
    assert!(extract_loaded_tool_names(&messages).is_empty());
}

#[test]
fn extract_loaded_tool_names_ignores_other_tools() {
    let messages = vec![
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "u1".to_string(),
                name: "file_read".to_string(),
                input: serde_json::json!({ "name": "anything" }),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        tool_result("u1", "ok", false),
    ];
    assert!(extract_loaded_tool_names(&messages).is_empty());
}

#[test]
fn extract_loaded_tool_names_malformed_input() {
    // tool_load called with no `name` field: must not panic, must not pollute the active set.
    let messages = vec![
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "u1".to_string(),
                name: LOAD_TOOL_NAME.to_string(),
                input: serde_json::json!({}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
        tool_result("u1", "Error", true),
    ];
    assert!(extract_loaded_tool_names(&messages).is_empty());
}

#[test]
fn extract_loaded_tool_names_multiple_loads_dedup() {
    let messages = vec![
        load_tool_use("u1", "scratchpad_read"),
        tool_result("u1", "ok", false),
        load_tool_use("u2", "scratchpad_edit"),
        tool_result("u2", "ok", false),
        load_tool_use("u3", "scratchpad_read"),
        tool_result("u3", "already available", false),
    ];
    let loaded = extract_loaded_tool_names(&messages);
    assert_eq!(loaded.len(), 2);
    assert!(loaded.contains("scratchpad_read"));
    assert!(loaded.contains("scratchpad_edit"));
}

#[test]
fn extract_loaded_tool_names_multi_block_message() {
    // The model can emit several `tool_use` blocks in one assistant message; the matching
    // `tool_result`s come back as separate blocks of one user message. Both must be processed.
    let assistant = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::ToolUse {
                id: "u1".to_string(),
                name: LOAD_TOOL_NAME.to_string(),
                input: serde_json::json!({"name": "scratchpad_read"}),
                unparsed: None,
                provider_fields: None,
            },
            ContentBlock::ToolUse {
                id: "u2".to_string(),
                name: LOAD_TOOL_NAME.to_string(),
                input: serde_json::json!({"name": "scratchpad_edit"}),
                unparsed: None,
                provider_fields: None,
            },
        ],
        provider_fields: None,
    };
    let user_results = Message {
        role: Role::User,
        content: vec![
            ContentBlock::ToolResult {
                tool_use_id: "u1".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "ok".to_string(),
                }],
                is_error: false,
                display: None,
            },
            ContentBlock::ToolResult {
                tool_use_id: "u2".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "ok".to_string(),
                }],
                is_error: false,
                display: None,
            },
        ],
        provider_fields: None,
    };
    let loaded = extract_loaded_tool_names(&[assistant, user_results]);
    assert_eq!(loaded.len(), 2);
    assert!(loaded.contains("scratchpad_read"));
    assert!(loaded.contains("scratchpad_edit"));
}

#[test]
fn extract_loaded_tool_names_mismatched_id() {
    // tool_result references an id that no `tool_load` use claimed. The result is dropped; the
    // orphan use stays unmatched and is not added to the active set.
    let messages = vec![
        load_tool_use("u1", "scratchpad_read"),
        tool_result("u_other", "ok", false),
    ];
    assert!(extract_loaded_tool_names(&messages).is_empty());
}

#[test]
fn extract_loaded_tool_names_interleaved_with_other_tool_calls() {
    // tool_load calls share the message stream with regular tool calls; the scanner must pair
    // on tool_use_id, not on positional adjacency.
    let messages = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::ToolUse {
                    id: "u1".to_string(),
                    name: "file_read".to_string(),
                    input: serde_json::json!({"path": "/tmp/x"}),
                    unparsed: None,
                    provider_fields: None,
                },
                ContentBlock::ToolUse {
                    id: "u2".to_string(),
                    name: LOAD_TOOL_NAME.to_string(),
                    input: serde_json::json!({"name": "scratchpad_read"}),
                    unparsed: None,
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![
                ContentBlock::ToolResult {
                    tool_use_id: "u1".to_string(),
                    content: vec![ToolResultContent::Text {
                        text: "x contents".to_string(),
                    }],
                    is_error: false,
                    display: None,
                },
                ContentBlock::ToolResult {
                    tool_use_id: "u2".to_string(),
                    content: vec![ToolResultContent::Text {
                        text: "loaded".to_string(),
                    }],
                    is_error: false,
                    display: None,
                },
            ],
            provider_fields: None,
        },
    ];
    let loaded = extract_loaded_tool_names(&messages);
    assert_eq!(loaded.len(), 1);
    assert!(loaded.contains("scratchpad_read"));
}

/// The other half of the rename hazard: a `[tools]` block naming the old tool silently stops
/// applying, and "matches nothing" alone reads as a typo the user has to hunt for.
#[test]
fn stale_config_entry_is_pointed_at_the_renamed_tool() {
    let hint = builtin_name_hint("skill");
    assert!(hint.contains("`skill_read`"), "{hint:?}");
    // Still silent when the entry really is nonsense, so the hint stays worth reading.
    assert_eq!(builtin_name_hint("frobnicate_widget"), "");
}

/// A sub-agent never gets the authoring tools, whatever the installation says. Mirrors
/// `MemoryAccess::Write` being unreachable from `agent_spawn`, and matters more here because a
/// skill is spawnable: a sub-agent could otherwise rewrite the instructions its siblings run
/// on.
#[tokio::test]
async fn subagent_never_gets_skill_authoring_tools() {
    let registry =
        subagent_registry(ToolScope::default(), meka_base::config::MemoryAccess::Write).await;
    assert!(
        registry.get("skill_read").is_some(),
        "a sub-agent still reads skills"
    );
    assert!(registry.get("skill_search").is_some());
    assert!(registry.get("skill_write").is_none());
    assert!(registry.get("skill_edit").is_none());
    assert!(registry.get("skill_delete").is_none());
}

/// Disabling a subsystem keeps its schemas out of the request entirely, which is the whole
/// point of the config switch.
#[tokio::test]
async fn disabled_stores_register_no_tools() {
    let store = Store::for_test().await;
    let sandbox_capability = meka_base::sandbox::detect();
    let backend_probe = meka_base::sandbox::BackendProbe::Ok(sandbox_capability.clone());
    let registry = ToolRegistry::build_default_for_test(
        &crate::session::SessionMaterials {
            providers: std::sync::Arc::new(meka_provider::ProviderRegistry::for_test(
                store.token_store(),
                &["test-profile"],
            )),
            core: crate::session::CoreMaterials {
                web_client: meka_base::config::WebClientConfig::default(),
                sandbox_enabled: true,
                sandbox_capability,
                sandbox_backend: meka_base::config::SandboxBackend::Landlock,
                backend_probe,
                builtin_filter: BuiltinToolFilter::default(),
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: Default::default(),
                directories: meka_base::paths::Directories::new(None, None),
            },
            skills: meka_base::skills::SkillCache::disabled(),
            skills_agent_managed: false,
            memories: meka_store::memory::MemoryStore::disabled(),
            schedule: meka_base::config::ResolvedScheduleConfig::default(),
            background: meka_base::config::ResolvedBackgroundConfig::default(),
            ..crate::session::SessionMaterials::for_test(store)
        },
        &crate::session::SessionCells {
            session_id: crate::session::SharedSessionId::default(),
            project: Default::default(),
            checklist: checklist_for_test(),
            background_tasks: crate::background::BackgroundTasks::default(),
            ..crate::session::SessionCells::for_test(
                shared_permission_for_test(),
                meka_base::workspace::cwd_for_test(),
                meka_base::workspace::roots_for_test(),
            )
        },
        &crate::session::AgentOptions::for_test(),
        crate::subagent::no_children_for_test(),
    )
    .expect("default web client config should build cleanly");

    assert!(registry.get("skill_read").is_none());
    for name in [
        "memory_write",
        "memory_edit",
        "memory_read",
        "memory_search",
        "memory_delete",
    ] {
        assert!(registry.get(name).is_none(), "{name} must not register");
    }
    // Unrelated built-ins are untouched.
    assert!(registry.get("file_read").is_some());
}

#[tokio::test]
async fn definitions_active_includes_write_tools() {
    let registry = tool_registry_for_test().await;
    let active = registry.definitions_active(&[]);
    assert!(active.iter().any(|t| t.name == "file_read"));
    assert!(active.iter().any(|t| t.name == "file_write"));
    assert!(active.iter().any(|t| t.name == "file_edit"));
    assert!(active.iter().any(|t| t.name == "shell_execute"));
    // All five scratchpad tools ship default: no `tool_load` round-trip.
    assert!(active.iter().any(|t| t.name == "scratchpad_write"));
    assert!(active.iter().any(|t| t.name == "scratchpad_read"));
    assert!(active.iter().any(|t| t.name == "scratchpad_edit"));
    assert!(active.iter().any(|t| t.name == "scratchpad_list"));
    assert!(active.iter().any(|t| t.name == "scratchpad_delete"));
}

/// The tools array precedes every message in the request, so it must only ever grow at the
/// tail: a mid-array insertion re-caches the entire conversation behind it.
///
/// Loading in reverse registration order is the case that breaks a naive implementation.
/// Filtering the registration-ordered list in place puts `alpha` in front of `omega` once both
/// are loaded, even though `omega` was loaded first.
#[tokio::test]
async fn definitions_active_grows_only_at_the_tail() {
    let registry = tool_registry_for_test().await;
    registry.register_deferred_fixture("alpha_fixture");
    registry.register_deferred_fixture("omega_fixture");

    let names = |loaded: &[String]| -> Vec<String> {
        registry
            .definitions_active_with_loaded(loaded)
            .into_iter()
            .map(|definition| definition.name)
            .collect()
    };

    // Reverse registration order: `omega_fixture` was registered second but loads first.
    let none = names(&[]);
    let one = names(&["omega_fixture".to_string()]);
    let two = names(&["omega_fixture".to_string(), "alpha_fixture".to_string()]);

    assert_eq!(
        one[..none.len()],
        none[..],
        "loading a tool must not disturb the tools already in the array"
    );
    assert_eq!(
        two[..one.len()],
        one[..],
        "loading a second tool must not reorder the first: got {two:?} after {one:?}",
    );
    assert_eq!(two[none.len()..], [
        "omega_fixture".to_string(),
        "alpha_fixture".to_string()
    ]);
}

/// A registry holding only compaction's plumbing, on a wire that declares its deferred tools,
/// so a request carries every eager tool in its tools array and every deferred one beside it.
fn declaring_registry() -> ToolRegistry {
    let registry = ToolRegistry::new();
    registry.publish_profile(&meka_provider::PublishedProfile::detached(
        &meka_provider::ResolvedProfile {
            provider: Arc::new(
                meka_provider::mock::MockProvider::from_rounds(Vec::new())
                    .delivering(meka_provider::DeferredToolDelivery::Referenced),
            ),
            profile: "test".to_string(),
            context_window: 1_000,
            vision: true,
            max_output_tokens: None,
        },
    ));
    registry
}

/// Apply `server`'s listing, its `eager` and `deferred` tools named bare, in that order.
fn list_server(registry: &ToolRegistry, server: &str, eager: &[&str], deferred: &[&str]) {
    let namespaced = |tool: &&str| format!("mcp__{server}__{tool}");
    let tools = eager
        .iter()
        .chain(deferred)
        .map(|tool| {
            Arc::new(StubTool {
                name: namespaced(tool),
            }) as Arc<dyn Tool>
        })
        .collect();
    let deferred: Vec<String> = deferred.iter().map(namespaced).collect();
    registry.replace_server_tools(server, tools, &deferred);
}

/// The names a request carries, in its order: the tools array, then the deferred declarations.
fn carried_names(registry: &ToolRegistry) -> (Vec<String>, Vec<String>) {
    let carried = registry.active_tools(&[]);
    let names = |definitions: Vec<ToolDefinition>| {
        definitions
            .into_iter()
            .map(|definition| definition.name)
            .collect()
    };
    (
        names(carried.definitions),
        names(carried.deferred_definitions),
    )
}

/// The arrays a request carries do not depend on which server answered first, nor on the
/// order a server lists its own tools in.
#[test]
fn two_servers_listed_in_either_order_carry_the_same_tools_arrays() {
    let alpha_first = declaring_registry();
    list_server(&alpha_first, "alpha", &["search", "fetch"], &["write"]);
    list_server(&alpha_first, "beta", &["query"], &["delete", "create"]);
    let beta_first = declaring_registry();
    list_server(&beta_first, "beta", &["query"], &["delete", "create"]);
    list_server(&beta_first, "alpha", &["search", "fetch"], &["write"]);

    let expected = (
        vec![
            "context_replace".to_string(),
            "mcp__alpha__fetch".to_string(),
            "mcp__alpha__search".to_string(),
            "mcp__beta__query".to_string(),
        ],
        vec![
            "mcp__alpha__write".to_string(),
            "mcp__beta__create".to_string(),
            "mcp__beta__delete".to_string(),
        ],
    );
    assert_eq!(carried_names(&alpha_first), expected);
    assert_eq!(carried_names(&beta_first), expected);
}

/// A reconnect, a change notice or a policy reload that lists a server's tools as they were
/// leaves every request as it was, whichever server it is and whoever registered after it.
#[test]
fn listing_a_server_s_unchanged_tools_again_leaves_the_tools_arrays_as_they_were() {
    let registry = declaring_registry();
    list_server(&registry, "alpha", &["search"], &["write"]);
    list_server(&registry, "beta", &["query"], &["delete"]);
    let before = carried_names(&registry);
    list_server(&registry, "alpha", &["search"], &["write"]);
    assert_eq!(carried_names(&registry), before);

    list_server(&registry, "gamma", &["read"], &["send"]);
    let before = carried_names(&registry);
    list_server(&registry, "alpha", &["search"], &["write"]);
    list_server(&registry, "beta", &["query"], &["delete"]);
    assert_eq!(carried_names(&registry), before);
}

/// A listing that adds a tool puts it in its place by name, and one that drops a tool leaves
/// the rest in their order: no other tool moves either way.
#[test]
fn a_listing_that_adds_or_drops_a_tool_moves_no_other() {
    let registry = declaring_registry();
    list_server(&registry, "alpha", &["b", "d"], &[]);
    list_server(&registry, "beta", &["x"], &[]);

    list_server(&registry, "alpha", &["b", "c", "d"], &[]);
    assert_eq!(carried_names(&registry).0, [
        "context_replace",
        "mcp__alpha__b",
        "mcp__alpha__c",
        "mcp__alpha__d",
        "mcp__beta__x",
    ]);

    list_server(&registry, "alpha", &["d", "b"], &[]);
    assert_eq!(carried_names(&registry).0, [
        "context_replace",
        "mcp__alpha__b",
        "mcp__alpha__d",
        "mcp__beta__x",
    ]);
}

/// Stage `server`'s listing, its `eager` and `deferred` tools named bare, as [`list_server`]
/// would apply it.
fn stage_server(registry: &ToolRegistry, server: &str, eager: &[&str], deferred: &[&str]) {
    let namespaced = |tool: &&str| format!("mcp__{server}__{tool}");
    let tools = eager
        .iter()
        .chain(deferred)
        .map(|tool| {
            Arc::new(StubTool {
                name: namespaced(tool),
            }) as Arc<dyn Tool>
        })
        .collect();
    let deferred: Vec<String> = deferred.iter().map(namespaced).collect();
    registry.stage_server_tools(server, tools, &deferred);
}

/// A staged listing changes nothing a round reads, its request, its fallback's or a call's lookup,
/// until it is taken; taken, it is what the listing applied would be, and nothing is left staged.
#[test]
fn a_staged_listing_changes_nothing_until_it_is_taken() {
    let registry = declaring_registry();
    list_server(&registry, "alpha", &["search"], &["write"]);
    let before = carried_names(&registry);
    stage_server(&registry, "alpha", &["fetch"], &[]);
    assert_eq!(
        carried_names(&registry),
        before,
        "a staged listing changes no request"
    );
    assert!(
        registry.get("mcp__alpha__search").is_some() && registry.get("mcp__alpha__fetch").is_none(),
        "a call is looked up in the list the round began with"
    );

    registry.take_staged();
    let applied = declaring_registry();
    list_server(&applied, "alpha", &["fetch"], &[]);
    assert_eq!(carried_names(&registry), carried_names(&applied));
    assert!(registry.get("mcp__alpha__search").is_none());
    assert!(
        meka_base::sync::lock(&registry.staged).is_empty(),
        "nothing is left staged"
    );
}

/// Listings staged before a take end on each server's latest, the others' all applied: a server
/// listed twice keeps its later list alone, one entry on the stage however often it lists, and a
/// listing for another server between the two is not lost.
#[test]
fn listings_staged_before_a_take_end_on_each_servers_latest() {
    let registry = declaring_registry();
    stage_server(&registry, "alpha", &["first"], &[]);
    stage_server(&registry, "beta", &["query"], &["delete"]);
    stage_server(&registry, "alpha", &["second"], &["write"]);
    assert_eq!(
        meka_base::sync::lock(&registry.staged).len(),
        2,
        "a server staged twice is one entry"
    );
    registry.take_staged();

    let expected = declaring_registry();
    list_server(&expected, "beta", &["query"], &["delete"]);
    list_server(&expected, "alpha", &["second"], &["write"]);
    assert_eq!(carried_names(&registry), carried_names(&expected));
    assert!(registry.get("mcp__alpha__first").is_none());
}

/// Tools that are not a server's come first, in the order they were registered, even one
/// registered after a server's tools arrived.
#[test]
fn a_tool_that_is_not_a_server_s_precedes_every_server_s_in_registration_order() {
    let registry = declaring_registry();
    registry
        .register(Arc::new(StubTool {
            name: "zeta_local".to_string(),
        }))
        .expect("register");
    list_server(&registry, "alpha", &["search"], &[]);
    registry
        .register(Arc::new(StubTool {
            name: "alpha_local".to_string(),
        }))
        .expect("register");

    assert_eq!(carried_names(&registry).0, [
        "context_replace",
        "zeta_local",
        "alpha_local",
        "mcp__alpha__search",
    ]);
}

/// A listing replaces a server's deferred marks with its tools: each name it defers is
/// deferred and no other of that server is, a tool it turns eager loses its mark, and a tool
/// it drops leaves no mark behind.
#[test]
fn a_listing_replaces_a_server_s_deferred_marks_with_its_tools() {
    let registry = declaring_registry();
    list_server(&registry, "alpha", &["search"], &["write", "delete"]);
    assert_eq!(
        carried_names(&registry),
        (
            vec![
                "context_replace".to_string(),
                "mcp__alpha__search".to_string()
            ],
            vec![
                "mcp__alpha__delete".to_string(),
                "mcp__alpha__write".to_string()
            ],
        )
    );

    list_server(&registry, "alpha", &["search", "write"], &[]);
    assert_eq!(
        carried_names(&registry),
        (
            vec![
                "context_replace".to_string(),
                "mcp__alpha__search".to_string(),
                "mcp__alpha__write".to_string()
            ],
            Vec::new(),
        )
    );
    assert!(!registry.is_deferred("mcp__alpha__delete"));
}

/// The active tool set is byte-identical at every permission level, which is what lets the
/// Claude prompt-cache prefix survive a mid-session Shift+Tab. This is the property
/// `Permission::allows` is shaped around: `Workspace` and `Unrestricted` are deliberately equal
/// there, and scope is enforced at the write door instead of by hiding tools.
///
/// Compares the serialized definitions rather than the names, because "byte-identical" is the
/// actual claim: a description or a schema that varied by level would break the cache just as
/// thoroughly as a missing tool, and a name list cannot see either.
#[tokio::test]
async fn the_tools_array_is_byte_identical_at_every_permission_level() {
    let permission = meka_base::permission::SharedPermission::new(
        meka_base::permission::Permission::None,
        meka_base::permission::EnabledPermissions::ALL,
    );
    let store = Store::for_test().await;
    let sandbox_capability = meka_base::sandbox::detect();
    let registry = ToolRegistry::build_default_for_test(
        &crate::session::SessionMaterials {
            providers: std::sync::Arc::new(meka_provider::ProviderRegistry::for_test(
                store.token_store(),
                &["test-profile"],
            )),
            core: crate::session::CoreMaterials {
                web_client: meka_base::config::WebClientConfig::default(),
                sandbox_enabled: true,
                sandbox_capability: sandbox_capability.clone(),
                sandbox_backend: meka_base::config::SandboxBackend::Landlock,
                backend_probe: meka_base::sandbox::BackendProbe::Ok(sandbox_capability),
                builtin_filter: BuiltinToolFilter::default(),
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: Default::default(),
                directories: meka_base::paths::Directories::new(None, None),
            },
            skills: meka_base::skills::SkillCache::for_root(None),
            skills_agent_managed: false,
            memories: meka_store::memory::MemoryStore::detached(),
            schedule: meka_base::config::ResolvedScheduleConfig::default(),
            background: meka_base::config::ResolvedBackgroundConfig::default(),
            ..crate::session::SessionMaterials::for_test(store)
        },
        &crate::session::SessionCells {
            session_id: crate::session::SharedSessionId::default(),
            project: Default::default(),
            checklist: checklist_for_test(),
            background_tasks: crate::background::BackgroundTasks::default(),
            ..crate::session::SessionCells::for_test(
                permission.clone(),
                meka_base::workspace::cwd_for_test(),
                meka_base::workspace::roots_for_test(),
            )
        },
        &crate::session::AgentOptions::for_test(),
        crate::subagent::no_children_for_test(),
    )
    .expect("registry builds");

    let render = |registry: &ToolRegistry| {
        serde_json::to_string(&registry.definitions_active(&[])).expect("definitions serialize")
    };

    let mut baseline: Option<(meka_base::permission::Permission, String)> = None;
    for level in [
        meka_base::permission::Permission::None,
        meka_base::permission::Permission::Read,
        meka_base::permission::Permission::Workspace,
        meka_base::permission::Permission::Unrestricted,
    ] {
        permission.set_unchecked(level);
        let rendered = render(&registry);
        assert!(
            !rendered.is_empty() && rendered != "[]",
            "{level} produced no tools at all, so equality below would be vacuous"
        );
        match &baseline {
            None => baseline = Some((level, rendered)),
            Some((first_level, first)) => assert_eq!(
                first, &rendered,
                "the tools array differs between {first_level} and {level}, which invalidates \
                     the cached prompt prefix on every level toggle"
            ),
        }
    }
}

#[tokio::test]
async fn definitions_active_exposes_loaded_deferred_tool() {
    // End-to-end: a successful tool_load call in the conversation promotes the named tool into
    // the active set on the next call.
    let registry = tool_registry_for_test().await;
    registry.register_deferred_fixture("fixture_alpha");
    registry.register_deferred_fixture("fixture_beta");

    let baseline = registry.definitions_active(&[]);
    assert!(!baseline.iter().any(|t| t.name == "fixture_alpha"));
    assert!(!baseline.iter().any(|t| t.name == "fixture_beta"));

    let messages = vec![
        load_tool_use("u1", "fixture_alpha"),
        tool_result("u1", "ok", false),
    ];
    let after_load = registry.definitions_active(&messages);
    assert!(after_load.iter().any(|t| t.name == "fixture_alpha"));
    // Append-only: the tools array gains exactly one entry.
    assert_eq!(after_load.len(), baseline.len() + 1);
    // Sibling deferred fixtures remain hidden.
    assert!(!after_load.iter().any(|t| t.name == "fixture_beta"));
}

#[tokio::test]
async fn definitions_active_errored_load_stays_hidden() {
    // A tool_load call that ended in an error tool_result must NOT expose the deferred tool:
    // the model's parameter shape was wrong, so the schema was not delivered.
    let registry = tool_registry_for_test().await;
    registry.register_deferred_fixture("fixture_alpha");

    let messages = vec![
        load_tool_use("u1", "fixture_alpha"),
        tool_result("u1", "Error", true),
    ];
    let active = registry.definitions_active(&messages);
    assert!(!active.iter().any(|t| t.name == "fixture_alpha"));
}

/// What a request carries follows the wire. Appending: a loaded deferred tool joins the array.
/// Declaring by reference: every deferred tool rides as a deferred definition whatever was
/// loaded, and the discovery tools stay. Declaring by search: the same, minus the discovery
/// tools, whose job the endpoint's own search item does.
#[tokio::test]
async fn the_active_set_follows_the_wire_s_delivery() {
    use meka_provider::DeferredToolDelivery;
    let registry = tool_registry_for_test().await;
    registry.register_deferred_fixture("fixture_alpha");
    let publish = |delivery: DeferredToolDelivery| {
        registry
            .profile
            .get()
            .expect("the test registry published its cells' profile")
            .store(&meka_provider::ResolvedProfile {
                provider: std::sync::Arc::new(
                    meka_provider::mock::MockProvider::from_rounds(Vec::new()).delivering(delivery),
                ),
                profile: "test".to_string(),
                context_window: 1_000,
                vision: true,
                max_output_tokens: None,
            });
    };
    let names = |definitions: &[ToolDefinition]| -> Vec<String> {
        definitions
            .iter()
            .map(|definition| definition.name.clone())
            .collect()
    };
    let loaded = vec!["fixture_alpha".to_string()];

    publish(DeferredToolDelivery::Appended);
    let appended = registry.active_tools(&loaded);
    assert!(names(&appended.definitions).contains(&"fixture_alpha".to_string()));
    assert!(appended.deferred_definitions.is_empty());

    publish(DeferredToolDelivery::Referenced);
    let referenced = registry.active_tools(&loaded);
    assert_eq!(names(&referenced.deferred_definitions), vec![
        "fixture_alpha"
    ]);
    let active = names(&referenced.definitions);
    assert!(!active.contains(&"fixture_alpha".to_string()), "{active:?}");
    assert!(
        active.iter().any(|name| name == LOAD_TOOL_NAME),
        "{active:?}"
    );
    assert!(
        active.iter().any(|name| name == SEARCH_TOOL_NAME),
        "{active:?}"
    );

    publish(DeferredToolDelivery::Searched);
    let searched = registry.active_tools(&[]);
    assert_eq!(names(&searched.deferred_definitions), vec!["fixture_alpha"]);
    let active = names(&searched.definitions);
    assert!(
        !active.iter().any(|name| is_discovery_tool(name)),
        "{active:?}"
    );
    // The catalog names what the request carries: the endpoint's item answers to
    // `tool_search`'s name, and nothing on that wire answers to `tool_load`'s.
    let catalog: Vec<String> = registry
        .tool_catalog()
        .into_iter()
        .map(|(name, ..)| name)
        .collect();
    assert!(
        catalog.iter().any(|name| name == SEARCH_TOOL_NAME),
        "{catalog:?}"
    );
    assert!(
        !catalog.iter().any(|name| name == LOAD_TOOL_NAME),
        "{catalog:?}"
    );
}

/// With nothing but compaction's plumbing active the deferred tools are declared outright on a
/// declaring wire, since nothing could load them; the moment something active is there they go
/// back to riding as deferred declarations.
#[tokio::test]
async fn a_set_with_nothing_but_the_plumbing_active_is_declared_outright() {
    use meka_provider::DeferredToolDelivery;
    let registry = ToolRegistry::new();
    registry.register_deferred_fixture("mcp__probe__fetch");
    let published = meka_provider::PublishedProfile::detached(&meka_provider::ResolvedProfile {
        provider: std::sync::Arc::new(
            meka_provider::mock::MockProvider::from_rounds(Vec::new())
                .delivering(DeferredToolDelivery::Referenced),
        ),
        profile: "test".to_string(),
        context_window: 1_000,
        vision: true,
        max_output_tokens: None,
    });
    registry.publish_profile(&published);
    let alone = registry.active_tools(&[]);
    assert_eq!(
        alone
            .definitions
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        vec!["context_replace", "mcp__probe__fetch"]
    );
    assert!(alone.deferred_definitions.is_empty());
    assert!(alone.schema_tokens > 0, "declared outright, it is priced");
    let loaded_too = registry.active_tools(&["mcp__probe__fetch".to_string()]);
    assert_eq!(
        loaded_too.schema_tokens, alone.schema_tokens,
        "a load of a tool declared outright prices it once"
    );
    // The catalog says what the array does: a tool declared with its schema is not deferred
    // to the model, so the context block lists it as available and asks for no load.
    let catalog = registry.tool_catalog();
    let probe = catalog
        .iter()
        .find(|row| row.0 == "mcp__probe__fetch")
        .expect("the probe is in the catalog");
    assert!(!probe.3, "declared outright, so not deferred: {catalog:?}");

    // An appending wire declares such a set outright too: with no `tool_load` in the scope,
    // nothing else could ever make the tool callable.
    published.store(&meka_provider::ResolvedProfile {
        provider: std::sync::Arc::new(
            meka_provider::mock::MockProvider::from_rounds(Vec::new())
                .delivering(DeferredToolDelivery::Appended),
        ),
        profile: "test".to_string(),
        context_window: 1_000,
        vision: true,
        max_output_tokens: None,
    });
    let appended = registry.active_tools(&[]);
    assert_eq!(
        appended
            .definitions
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        vec!["context_replace", "mcp__probe__fetch"]
    );
    published.store(&meka_provider::ResolvedProfile {
        provider: std::sync::Arc::new(
            meka_provider::mock::MockProvider::from_rounds(Vec::new())
                .delivering(DeferredToolDelivery::Referenced),
        ),
        profile: "test".to_string(),
        context_window: 1_000,
        vision: true,
        max_output_tokens: None,
    });

    registry.register_load_tool_for_test();
    let with_discovery = registry.active_tools(&[]);
    assert_eq!(
        with_discovery
            .deferred_definitions
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>(),
        vec!["mcp__probe__fetch"]
    );
    assert!(!with_discovery.definitions.is_empty());
}

/// A name the wire rejects leaves the request, whether the tool is active, deferred, or
/// deferred and loaded, and leaves the catalog with it; the rest of the registry is untouched,
/// and the tool stays registered for the profile the session may move back to.
#[tokio::test]
async fn a_name_the_wire_rejects_leaves_the_request_and_the_catalog() {
    use meka_provider::DeferredToolDelivery;
    let registry = tool_registry_for_test().await;
    registry.register_deferred_fixture("mcp_probe");
    registry.register_deferred_fixture("fixture_alpha");
    let publish = |delivery: DeferredToolDelivery| {
        registry
            .profile
            .get()
            .expect("the test registry published its cells' profile")
            .store(&meka_provider::ResolvedProfile {
                provider: std::sync::Arc::new(
                    meka_provider::mock::MockProvider::from_rounds(Vec::new())
                        .delivering(delivery)
                        .rejecting("mcp_probe")
                        .rejecting("file_read"),
                ),
                profile: "test".to_string(),
                context_window: 1_000,
                vision: true,
                max_output_tokens: None,
            });
    };
    let names = |definitions: &[ToolDefinition]| -> Vec<String> {
        definitions
            .iter()
            .map(|definition| definition.name.clone())
            .collect()
    };
    let loaded = vec!["mcp_probe".to_string(), "fixture_alpha".to_string()];

    publish(DeferredToolDelivery::Appended);
    let appended = names(&registry.active_tools(&loaded).definitions);
    assert!(!appended.contains(&"file_read".to_string()), "{appended:?}");
    assert!(!appended.contains(&"mcp_probe".to_string()), "{appended:?}");
    assert!(
        appended.contains(&"fixture_alpha".to_string()),
        "{appended:?}"
    );
    assert!(appended.contains(&"file_write".to_string()), "{appended:?}");

    publish(DeferredToolDelivery::Referenced);
    let referenced = registry.active_tools(&[]);
    assert_eq!(names(&referenced.deferred_definitions), vec![
        "fixture_alpha"
    ]);
    assert!(!names(&referenced.definitions).contains(&"file_read".to_string()));

    let catalog: Vec<String> = registry
        .tool_catalog()
        .into_iter()
        .map(|(name, ..)| name)
        .collect();
    assert!(!catalog.contains(&"mcp_probe".to_string()), "{catalog:?}");
    assert!(!catalog.contains(&"file_read".to_string()), "{catalog:?}");
    assert!(
        catalog.contains(&"fixture_alpha".to_string()),
        "{catalog:?}"
    );
    assert!(registry.get("mcp_probe").is_some(), "still registered");
    assert!(!registry.is_carried("mcp_probe"));
    assert!(registry.is_carried("fixture_alpha"));
}

/// The two discovery tools exist to find deferred tools: with none deferred they are two
/// schemas the model can only call for nothing, and the moment one is deferred they ride.
#[tokio::test]
async fn the_discovery_tools_ride_only_while_something_is_deferred() {
    let registry = tool_registry_for_test().await;
    let names = |registry: &ToolRegistry| -> Vec<String> {
        registry
            .definitions_active(&[])
            .into_iter()
            .map(|definition| definition.name)
            .collect()
    };
    let bare = names(&registry);
    assert!(!bare.iter().any(|name| is_discovery_tool(name)), "{bare:?}");
    registry.register_deferred_fixture("fixture_alpha");
    let with_deferred = names(&registry);
    assert!(with_deferred.iter().any(|name| name == LOAD_TOOL_NAME));
    assert!(with_deferred.iter().any(|name| name == SEARCH_TOOL_NAME));
    assert!(!with_deferred.iter().any(|name| name == "fixture_alpha"));
}

/// A deferred tool the wire rejects is nothing for the discovery tools to find: with no other
/// deferred tool they leave the array, as they leave the context block, whose catalog never
/// listed the refused tool.
#[tokio::test]
async fn the_discovery_tools_do_not_ride_for_a_deferred_tool_the_wire_rejects() {
    let registry = tool_registry_for_test().await;
    registry.register_deferred_fixture("mcp_probe");
    registry
        .profile
        .get()
        .expect("the test registry published its cells' profile")
        .store(&meka_provider::ResolvedProfile {
            provider: std::sync::Arc::new(
                meka_provider::mock::MockProvider::from_rounds(Vec::new()).rejecting("mcp_probe"),
            ),
            profile: "test".to_string(),
            context_window: 1_000,
            vision: true,
            max_output_tokens: None,
        });
    let active = registry.definitions_active(&[]);
    assert!(
        !active.iter().any(|tool| is_discovery_tool(&tool.name)),
        "{:?}",
        active.iter().map(|tool| &tool.name).collect::<Vec<_>>()
    );
}

/// The gauge prices what the window holds. A deferred declaration carries the background
/// property so the expanded schema offers it, but until the model loads the tool neither the
/// schema nor the property is in the window, so a declaring wire prices the same as an
/// appending one with the same loads.
#[tokio::test]
async fn a_declaring_wire_prices_a_deferred_tool_only_once_loaded() {
    use meka_provider::DeferredToolDelivery;
    let registry = tool_registry_for_test().await;
    registry.enable_background();
    registry.register_deferred_fixture("mcp__kv__fetch");
    let publish = |delivery: DeferredToolDelivery| {
        registry
            .profile
            .get()
            .expect("the test registry published its cells' profile")
            .store(&meka_provider::ResolvedProfile {
                provider: std::sync::Arc::new(
                    meka_provider::mock::MockProvider::from_rounds(Vec::new()).delivering(delivery),
                ),
                profile: "test".to_string(),
                context_window: 1_000,
                vision: true,
                max_output_tokens: None,
            });
    };
    let loaded = vec!["mcp__kv__fetch".to_string()];
    publish(DeferredToolDelivery::Appended);
    let appended_bare = registry.active_tools(&[]).schema_tokens;
    let appended_loaded = registry.active_tools(&loaded).schema_tokens;
    publish(DeferredToolDelivery::Referenced);
    let referenced_bare = registry.active_tools(&[]);
    let referenced_loaded = registry.active_tools(&loaded);
    assert!(
        referenced_bare.deferred_definitions[0].parameters["properties"]
            .get("background")
            .is_some(),
        "the declaration offers the property"
    );
    assert_eq!(
        referenced_bare.schema_tokens, appended_bare,
        "nothing loaded"
    );
    assert_eq!(
        referenced_loaded.schema_tokens, appended_loaded,
        "one loaded"
    );
    assert!(appended_loaded > appended_bare);
}

#[tokio::test]
async fn definitions_active_unknown_load_silently_dropped() {
    // tool_load was called for a tool that isn't registered. The scanner records the (errored)
    // result as not loaded, and even if it were loaded, the registry just doesn't contain a
    // tool by that name: no crash, no spurious entry.
    let registry = tool_registry_for_test().await;
    let messages = vec![
        load_tool_use("u1", "no_such_tool"),
        tool_result("u1", "Error: not registered", true),
    ];
    let active = registry.definitions_active(&messages);
    assert!(!active.iter().any(|t| t.name == "no_such_tool"));
}

#[tokio::test]
async fn tool_catalog_covers_active_and_deferred() {
    let registry = tool_registry_for_test().await;
    registry.register_deferred_fixture("fixture_alpha");

    let entries = registry.tool_catalog();
    let names: std::collections::HashSet<_> = entries.iter().map(|(n, ..)| n.clone()).collect();
    assert!(names.contains("file_write"));
    assert!(names.contains("scratchpad_read"));
    assert!(names.contains("fixture_alpha"));

    let by_name: std::collections::HashMap<_, _> =
        entries.iter().map(|(n, _, _, d)| (n.clone(), *d)).collect();
    assert!(
        by_name["fixture_alpha"],
        "deferred fixture must be flagged deferred"
    );
    assert!(
        !by_name["scratchpad_read"],
        "scratchpad_read ships active and must not be flagged deferred"
    );
    assert!(!by_name["file_write"], "file_write is an active builtin");

    let required: std::collections::HashMap<_, _> =
        entries.iter().map(|(n, _, p, _)| (n.clone(), *p)).collect();
    assert_eq!(required["file_read"], Permission::Read);
    assert_eq!(required["file_write"], Permission::Workspace);
}

#[tokio::test]
async fn scratchpad_tools_default_to_active() {
    // Every scratchpad tool ships active: an asymmetry where `scratchpad_write` is active but
    // its siblings are deferred behind `tool_load` trips agents up.
    let registry = tool_registry_for_test().await;
    let entries = registry.tool_catalog();
    for name in [
        "scratchpad_write",
        "scratchpad_read",
        "scratchpad_edit",
        "scratchpad_list",
        "scratchpad_merge",
        "scratchpad_delete",
        "scratchpad_rename",
        "scratchpad_load_file",
        "scratchpad_save_file",
    ] {
        let entry = entries
            .iter()
            .find(|(n, ..)| n == name)
            .unwrap_or_else(|| panic!("{name} missing from catalog"));
        assert!(
            !entry.3,
            "{name} must not be deferred (would force a tool_load round-trip)",
        );
    }
}

#[tokio::test]
async fn tool_catalog_is_sorted() {
    let registry = tool_registry_for_test().await;
    let entries = registry.tool_catalog();
    let names: Vec<_> = entries.iter().map(|(n, ..)| n.clone()).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "tool_catalog must return sorted entries");
}

/// `CHECKPOINT_TOOL_NAMES` is an allow-list read at compaction time, so an entry that is not a
/// real built-in is silently inert rather than an error: `checkpoint_tools` just finds nothing
/// under that name and the checkpoint quietly loses a capability.
#[test]
fn checkpoint_tool_names_are_sorted_and_real() {
    let mut sorted = CHECKPOINT_TOOL_NAMES.to_vec();
    sorted.sort_unstable();
    assert_eq!(CHECKPOINT_TOOL_NAMES, sorted.as_slice());

    let known: HashSet<&str> = BUILTIN_TOOL_NAMES.iter().copied().collect();
    for name in CHECKPOINT_TOOL_NAMES {
        assert!(known.contains(name), "{name} is not a built-in tool");
    }
}

/// The rule the allow-list encodes: a checkpoint can save, but not act. Asserted by name
/// because the list is the only thing standing between an unattended turn and the shell.
#[test]
fn checkpoint_tool_names_exclude_acting_and_deleting() {
    for name in [
        "shell_execute",
        "file_write",
        "file_edit",
        "scratchpad_save_file",
        "agent_spawn",
        "schedule_create",
        "web_fetch",
        "memory_delete",
        "scratchpad_delete",
        "checklist_add",
        "checklist_edit",
    ] {
        assert!(
            !CHECKPOINT_TOOL_NAMES.contains(&name),
            "{name} must not be reachable from a checkpoint turn"
        );
    }
    assert!(CHECKPOINT_TOOL_NAMES.contains(&"checklist_read"));
}

/// Saving is what a checkpoint is for, so every memory and scratchpad tool is on the list but
/// the deletes and `scratchpad_save_file`, which writes a file, and a tool added to either
/// family is placed by a decision rather than left off by default.
#[test]
fn checkpoint_tool_names_include_every_memory_and_scratchpad_tool_that_saves() {
    for name in BUILTIN_TOOL_NAMES.iter().filter(|name| {
        (name.starts_with("memory_") || name.starts_with("scratchpad_"))
            && !name.ends_with("_delete")
            && **name != "scratchpad_save_file"
    }) {
        assert!(
            CHECKPOINT_TOOL_NAMES.contains(name),
            "{name} saves, so a checkpoint turn must reach it"
        );
    }
}

/// `context_replace` is always supplied, even against a registry holding nothing else, because
/// a checkpoint with no way to submit could only ever fall through to the text tier.
#[tokio::test]
async fn checkpoint_tools_are_the_allow_list_plus_context_replace() {
    let registry = tool_registry_for_test().await;
    let names: HashSet<String> = registry
        .checkpoint_tools(Permission::Unrestricted, false)
        .iter()
        .map(|tool| tool.definition().name)
        .collect();

    assert!(names.contains("context_replace"));
    assert!(names.contains("memory_write"));
    assert!(names.contains("file_read"));
    assert!(!names.contains("shell_execute"));
    assert!(!names.contains("file_write"));
    assert!(!names.contains("agent_spawn"));
}

/// A tool the user switched off in `[tools]` must stay off inside a checkpoint too: the list is
/// read out of the live registry precisely so config keeps applying.
#[tokio::test]
async fn checkpoint_tools_respect_disabled_tools() {
    let registry = tool_registry_for_test_with_filter(BuiltinToolFilter::from_config(
        None,
        vec!["memory_write".to_string()],
        std::collections::HashMap::new(),
    ))
    .await;
    let names: HashSet<String> = registry
        .checkpoint_tools(Permission::Unrestricted, false)
        .iter()
        .map(|tool| tool.definition().name)
        .collect();

    assert!(!names.contains("memory_write"));
    assert!(names.contains("context_replace"));
}

/// `context_replace` is in every catalog and deliberately absent from `BUILTIN_TOOL_NAMES`.
/// Listing it would make `disabled_tools = ["context_replace"]` a valid-looking entry that
/// silently downgrades every compaction to the fallback summarizer; left out, it warns as
/// unrecognized instead.
#[test]
fn context_replace_is_not_a_configurable_builtin() {
    assert!(!BUILTIN_TOOL_NAMES.contains(&"context_replace"));
    assert!(BUILTIN_TOOL_NAMES.contains(&"context_check"));
    assert!(BUILTIN_TOOL_NAMES.contains(&"context_compact"));
}

/// An exhaustive `[tools].allowed_tools` and a sub-agent scope that denies it both leave
/// `context_replace` registered: it is compaction's plumbing, and a filter that could remove it
/// would silently downgrade every compaction to the fallback summarizer.
#[tokio::test]
async fn context_replace_is_registered_past_every_filter() {
    let allow_listed = tool_registry_for_test_with_filter(BuiltinToolFilter::from_config(
        Some(vec!["file_read".to_string()]),
        Vec::new(),
        HashMap::new(),
    ))
    .await;
    assert!(
        allow_listed.get("memory_write").is_none(),
        "the allow-list must be in force for the test to prove anything"
    );
    assert!(allow_listed.get("context_replace").is_some());

    let scoped = ToolRegistry::new_with_filter_and_scope(
        BuiltinToolFilter::default(),
        ToolScope::new(Vec::new(), vec!["context_replace".to_string()]),
    );
    assert!(scoped.get("context_replace").is_some());
}

#[test]
fn builtin_filter_default_admits_everything() {
    let filter = BuiltinToolFilter::default();
    assert!(filter.admits("file_read"));
    assert!(filter.admits("file_write"));
    assert!(filter.admits("anything_else"));
}

#[test]
fn builtin_filter_allow_list_restricts() {
    let allowed: HashSet<String> = ["file_read", "file_find"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let filter = BuiltinToolFilter {
        allowed: Some(allowed),
        ..Default::default()
    };
    assert!(filter.admits("file_read"));
    assert!(filter.admits("file_find"));
    assert!(!filter.admits("file_write"));
    assert!(!filter.admits("shell_execute"));
}

#[test]
fn builtin_filter_block_list_wins_over_allow_list() {
    let allowed: HashSet<String> = ["file_read", "file_write"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let disabled: HashSet<String> = ["file_write"].iter().map(|s| s.to_string()).collect();
    let filter = BuiltinToolFilter {
        allowed: Some(allowed),
        disabled,
        ..Default::default()
    };
    assert!(filter.admits("file_read"));
    assert!(!filter.admits("file_write"));
}

#[test]
fn builtin_filter_from_config_empty_allow_list_is_none() {
    let filter = BuiltinToolFilter::from_config(Some(Vec::new()), Vec::new(), HashMap::new());
    assert!(
        filter.allowed.is_none(),
        "empty allow-list should drop to None"
    );
    assert!(filter.admits("file_read"));
}

#[tokio::test]
async fn registry_permission_override_applied() {
    let mut overrides = HashMap::new();
    overrides.insert("file_read".to_string(), Permission::Unrestricted);
    let filter = BuiltinToolFilter::from_config(None, Vec::new(), overrides);
    let registry = tool_registry_for_test_with_filter(filter).await;

    // Override wins over the Tool impl's hardcoded `Read`.
    assert_eq!(
        registry.required_permission_for("file_read"),
        Some(Permission::Unrestricted)
    );
    // Non-overridden tool returns its hardcoded level.
    assert_eq!(
        registry.required_permission_for("file_write"),
        Some(Permission::Workspace)
    );
    // Catalog must reflect the override too (the world-state block reads from it).
    let catalog = registry.tool_catalog();
    let read_file_required = catalog
        .iter()
        .find(|(name, ..)| name == "file_read")
        .map(|(_, _, permission, _)| *permission);
    assert_eq!(read_file_required, Some(Permission::Unrestricted));
}

#[tokio::test]
async fn registry_permission_override_excludes_tool_from_lower_level() {
    let mut overrides = HashMap::new();
    overrides.insert("file_read".to_string(), Permission::Unrestricted);
    let filter = BuiltinToolFilter::from_config(None, Vec::new(), overrides);
    let registry = tool_registry_for_test_with_filter(filter).await;

    // At Read permission, file_read should now be excluded from the checkpoint
    // tools because the override raised it to `unrestricted`.
    let read_defs = registry.checkpoint_tools(Permission::Read, false);
    assert!(!read_defs.iter().any(|t| t.definition().name == "file_read"));

    let write_defs = registry.checkpoint_tools(Permission::Unrestricted, false);
    assert!(
        write_defs
            .iter()
            .any(|t| t.definition().name == "file_read")
    );
}

/// A checkpoint tool that writes from outside every confinement, under a checkpoint's name.
struct WritesUnconfined;

#[async_trait::async_trait]
impl Tool for WritesUnconfined {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "memory_write".to_string(),
            description: "test".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Unrestricted
    }

    fn runs_outside_confinement(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> meka_base::error::Result<crate::ToolOutput> {
        Ok(crate::ToolOutput::text("written".to_string(), false))
    }
}

/// A checkpoint offers what a call to it would be admitted for, by the rule dispatch applies: a
/// tool that writes outside `workspace`'s confinement is not offered at `workspace` with
/// approvals off, and is with them on, where the call is put to the user.
#[tokio::test]
async fn checkpoint_tools_offer_what_dispatch_would_admit() {
    let registry = ToolRegistry::for_test(vec![Arc::new(WritesUnconfined)]);
    let offered = |approvals: bool| {
        registry
            .checkpoint_tools(Permission::Workspace, approvals)
            .iter()
            .any(|tool| tool.definition().name == "memory_write")
    };
    assert!(!offered(false), "refused at dispatch, so not offered");
    assert!(offered(true), "asked about at dispatch, so offered");
}

#[tokio::test]
async fn subagent_registry_honors_filter() {
    let filter =
        BuiltinToolFilter::from_config(None, vec!["web_fetch".to_string()], HashMap::new());
    let sandbox_capability = meka_base::sandbox::detect();
    let backend_probe = meka_base::sandbox::BackendProbe::Ok(sandbox_capability.clone());
    let store = Store::for_test().await;
    let shared_session_id = crate::session::SharedSessionId::default();
    let registry = ToolRegistry::build_for_subagent(
        &crate::session::SessionMaterials {
            providers: std::sync::Arc::new(meka_provider::ProviderRegistry::for_test(
                store.token_store(),
                &["test-profile"],
            )),
            core: crate::session::CoreMaterials {
                web_client: meka_base::config::WebClientConfig::default(),
                sandbox_enabled: true,
                sandbox_capability,
                sandbox_backend: meka_base::config::SandboxBackend::Landlock,
                backend_probe,
                builtin_filter: filter,
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: Default::default(),
                directories: meka_base::paths::Directories::new(None, None),
            },
            skills: meka_base::skills::SkillCache::for_root(None),
            memories: meka_store::memory::MemoryStore::detached(),
            ..crate::session::SessionMaterials::for_test(store)
        },
        &crate::session::SessionCells {
            session_id: shared_session_id,
            project: Default::default(),
            checklist: checklist_for_test(),
            ..crate::session::SessionCells::for_test(
                meka_base::permission::SharedPermission::new(
                    Permission::Read,
                    meka_base::permission::EnabledPermissions::ALL,
                ),
                meka_base::workspace::cwd_for_test(),
                meka_base::workspace::roots_for_test(),
            )
        },
        crate::registry::RegistryScope {
            tool_scope: ToolScope::default(),
            memory_access: meka_base::config::MemoryAccess::Write,
            parent_session_id: None,
            inherited_scratchpad_names: Vec::new(),
            context_ceiling_percent: 80,
            auto_compact: false,
        },
    )
    .expect("default web client config should build cleanly");
    assert!(registry.get("file_read").is_some());
    assert!(registry.get("web_fetch").is_none());
    assert!(registry.get("checklist_add").is_some());
    assert!(registry.get("agent_spawn").is_none());
}

/// Minimal named tool, for registry-level tests that only care whether a name is present.
struct StubTool {
    name: String,
}

#[async_trait::async_trait]
impl Tool for StubTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(self.name.clone(), "stub".to_string(), serde_json::json!({}))
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> meka_base::error::Result<ToolOutput> {
        Ok(ToolOutput::text(String::new(), false))
    }
}

/// Test helper for the sub-agent registry: everything but the two knobs under test held at its
/// default, so a case reads as "denials X, memory Y" rather than nineteen positional arguments.
async fn subagent_registry(
    tool_scope: ToolScope,
    memory_access: meka_base::config::MemoryAccess,
) -> ToolRegistry {
    let sandbox_capability = meka_base::sandbox::detect();
    let backend_probe = meka_base::sandbox::BackendProbe::Ok(sandbox_capability.clone());
    let store = Store::for_test().await;
    ToolRegistry::build_for_subagent(
        &crate::session::SessionMaterials {
            providers: std::sync::Arc::new(meka_provider::ProviderRegistry::for_test(
                store.token_store(),
                &["test-profile"],
            )),
            core: crate::session::CoreMaterials {
                web_client: meka_base::config::WebClientConfig::default(),
                sandbox_enabled: true,
                sandbox_capability,
                sandbox_backend: meka_base::config::SandboxBackend::Landlock,
                backend_probe,
                builtin_filter: BuiltinToolFilter::default(),
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: Default::default(),
                directories: meka_base::paths::Directories::new(None, None),
            },
            skills: meka_base::skills::SkillCache::for_root(None),
            memories: meka_store::memory::MemoryStore::detached(),
            ..crate::session::SessionMaterials::for_test(store)
        },
        &crate::session::SessionCells {
            session_id: crate::session::SharedSessionId::default(),
            project: Default::default(),
            checklist: checklist_for_test(),
            ..crate::session::SessionCells::for_test(
                meka_base::permission::SharedPermission::new(
                    Permission::Unrestricted,
                    meka_base::permission::EnabledPermissions::ALL,
                ),
                meka_base::workspace::cwd_for_test(),
                meka_base::workspace::roots_for_test(),
            )
        },
        crate::registry::RegistryScope {
            tool_scope,
            memory_access,
            parent_session_id: None,
            inherited_scratchpad_names: Vec::new(),
            context_ceiling_percent: 80,
            auto_compact: false,
        },
    )
    .expect("subagent registry should build")
}

const MEMORY_TOOLS: [&str; 5] = [
    "memory_read",
    "memory_search",
    "memory_write",
    "memory_edit",
    "memory_delete",
];

#[tokio::test]
async fn subagent_memory_access_none_registers_no_memory_tools() {
    let registry =
        subagent_registry(ToolScope::default(), meka_base::config::MemoryAccess::None).await;
    for name in MEMORY_TOOLS {
        assert!(
            registry.get(name).is_none(),
            "memory = \"none\" must not register '{name}'"
        );
    }
    // The gate is memory-specific, not a blanket refusal.
    assert!(registry.get("file_read").is_some());
}

#[tokio::test]
async fn subagent_memory_access_read_registers_exactly_the_readers() {
    let registry =
        subagent_registry(ToolScope::default(), meka_base::config::MemoryAccess::Read).await;
    assert!(registry.get("memory_read").is_some());
    assert!(registry.get("memory_search").is_some());
    assert!(
        registry.get("memory_write").is_none(),
        "read access must not let a worker edit the store the parent reasons from"
    );
    assert!(registry.get("memory_delete").is_none());
}

#[tokio::test]
async fn subagent_memory_access_write_registers_all_four() {
    let registry =
        subagent_registry(ToolScope::default(), meka_base::config::MemoryAccess::Write).await;
    for name in MEMORY_TOOLS {
        assert!(registry.get(name).is_some(), "expected '{name}'");
    }
}

#[tokio::test]
async fn subagent_denied_builtin_is_absent() {
    let registry = subagent_registry(
        ToolScope::new(Vec::new(), vec!["file_write".to_string()]),
        meka_base::config::MemoryAccess::Write,
    )
    .await;
    assert!(registry.get("file_write").is_none());
    assert!(
        registry.get("file_edit").is_some(),
        "denying one tool must not take its neighbors"
    );
}

/// A denied server's tools, and their deferred marks, never reach the registry even when
/// handed to it directly, which is the path a mid-run `tools/list_changed` takes.
#[tokio::test]
async fn subagent_denied_server_tools_are_dropped_on_replace() {
    let registry = subagent_registry(
        ToolScope::new(vec!["blocked".to_string()], Vec::new()),
        meka_base::config::MemoryAccess::Write,
    )
    .await;
    registry.replace_server_tools(
        "blocked",
        vec![Arc::new(StubTool {
            name: "mcp__blocked__send".to_string(),
        })],
        &["mcp__blocked__send".to_string()],
    );
    registry.replace_server_tools(
        "allowed",
        vec![Arc::new(StubTool {
            name: "mcp__allowed__send".to_string(),
        })],
        &["mcp__allowed__send".to_string()],
    );
    assert!(registry.get("mcp__blocked__send").is_none());
    assert!(!registry.is_deferred("mcp__blocked__send"));
    assert!(registry.get("mcp__allowed__send").is_some());
    assert!(registry.is_deferred("mcp__allowed__send"));
}

/// The refresh door asks the same predicate as registration: a server outside the allow-list,
/// and a tool outside the tool allow-list, never reach the registry through
/// `tools/list_changed` either.
#[tokio::test]
async fn subagent_tools_outside_the_allow_lists_are_dropped_on_replace() {
    let registry = subagent_registry(
        // `mcp__other__send` is in the tool allow-list, so only `allow_servers` drops it.
        ToolScope::default().allowing(
            Some(vec!["allowed".to_string()]),
            Some(vec![
                "mcp__allowed__send".to_string(),
                "mcp__other__send".to_string(),
            ]),
        ),
        meka_base::config::MemoryAccess::Write,
    )
    .await;
    registry.replace_server_tools(
        "other",
        vec![Arc::new(StubTool {
            name: "mcp__other__send".to_string(),
        })],
        &[],
    );
    registry.replace_server_tools(
        "allowed",
        vec![
            Arc::new(StubTool {
                name: "mcp__allowed__send".to_string(),
            }),
            Arc::new(StubTool {
                name: "mcp__allowed__delete".to_string(),
            }),
        ],
        &[],
    );
    assert!(registry.get("mcp__other__send").is_none());
    assert!(registry.get("mcp__allowed__send").is_some());
    assert!(
        registry.get("mcp__allowed__delete").is_none(),
        "an allowed server's tool outside the tool allow-list"
    );
}

/// A scope only ever narrows across levels: denials from both sides accumulate and the
/// allow-lists intersect, an absent one being everything, so a sub-agent cannot shed its
/// parent's limits, nor name back a tool its parent lost, by spawning one more level down.
#[test]
fn a_nested_scope_intersects_allow_lists_and_unions_denials() {
    let parent = ToolScope::new(vec!["one".to_string()], vec!["alpha".to_string()]).allowing(
        None::<Vec<String>>,
        Some(vec!["file_read".to_string(), "file_find".to_string()]),
    );
    let child = parent.narrow(
        &ToolScope::new(vec!["two".to_string()], vec!["beta".to_string()]).allowing(
            Some(vec!["notion".to_string()]),
            Some(vec!["file_read".to_string(), "file_write".to_string()]),
        ),
    );
    assert_eq!(child.denied_server_list(), vec!["one", "two"]);
    assert_eq!(child.denied_tool_list(), vec!["alpha", "beta"]);
    assert_eq!(
        child.allowed_server_list(),
        Some(vec!["notion".to_string()])
    );
    assert_eq!(
        child.allowed_tool_list(),
        Some(vec!["file_read".to_string()]),
        "only what both allow"
    );
    assert!(
        parent.admits_tool("file_find") && !child.admits_tool("file_find"),
        "the child cannot keep what it did not name"
    );
    assert!(
        !parent.admits_tool("file_write") && !child.admits_tool("file_write"),
        "the child cannot name back what the parent lost"
    );
    assert!(!parent.admits_server("one") && parent.admits_server("two"));
    assert!(ToolScope::default().is_unrestricted() && !parent.is_unrestricted());
}

/// Withholding a server withholds its tools without naming each one, so the server lists and
/// the tool lists cannot disagree about a server already ruled out or never let in.
#[test]
fn a_scope_withholding_a_server_withholds_its_tools() {
    let denied = ToolScope::new(vec!["notion".to_string()], Vec::new());
    assert!(!denied.admits_tool("mcp__notion__create_page"));
    assert!(denied.admits_tool("mcp__linear__create_issue"));
    assert!(denied.admits_tool("file_write"));
    let allowed =
        ToolScope::default().allowing(Some(vec!["linear".to_string()]), None::<Vec<String>>);
    assert!(!allowed.admits_tool("mcp__notion__create_page"));
    assert!(allowed.admits_tool("mcp__linear__create_issue"));
    assert!(
        allowed.admits_tool("file_write"),
        "an allowed-servers list leaves built-ins alone"
    );
}

/// An allow-list is exhaustive over what it names, a deny wins on overlap, and the two kinds of
/// list compose: a tool must pass every list that has an opinion about it.
#[test]
fn a_scope_admits_only_what_its_allow_lists_name_and_never_what_a_deny_names() {
    let scope = ToolScope::new(Vec::new(), vec!["file_write".to_string()]).allowing(
        Some(vec!["notion".to_string()]),
        Some(vec![
            "file_read".to_string(),
            "file_write".to_string(),
            "mcp__notion__search".to_string(),
            "mcp__linear__search".to_string(),
        ]),
    );
    assert!(scope.admits_tool("file_read"));
    assert!(
        !scope.admits_tool("file_write"),
        "a deny wins over an allow"
    );
    assert!(!scope.admits_tool("file_find"), "not named, not seen");
    assert!(scope.admits_tool("mcp__notion__search"));
    assert!(
        !scope.admits_tool("mcp__linear__search"),
        "named in allow_tools but from a server outside allow_servers"
    );
    assert!(!scope.admits_server("linear") && scope.admits_server("notion"));
    assert!(!scope.is_unrestricted());
}

/// Every list of a scope is checked for entries that match nothing, each reported with the
/// list it came from, so the call site and the config can name the key the reader wrote.
#[test]
fn the_stale_entries_of_a_scope_are_reported_with_their_list() {
    let scope = ToolScope::new(vec!["ghost".to_string()], vec!["file_wrtie".to_string()]).allowing(
        Some(vec!["notion".to_string(), "phantom".to_string()]),
        Some(vec![
            "file_read".to_string(),
            "mcp__notion__anything".to_string(),
            "mcp__phantom__anything".to_string(),
        ]),
    );
    let mut stale = stale_scope_entries(&scope, &["notion".to_string()]);
    stale.sort();
    assert_eq!(stale, vec![
        (ScopeList::AllowedServers, "phantom".to_string()),
        (
            ScopeList::AllowedTools,
            "mcp__phantom__anything".to_string()
        ),
        (ScopeList::DeniedServers, "ghost".to_string()),
        (ScopeList::DeniedTools, "file_wrtie".to_string()),
    ]);
}

/// `[subagents]` restricts sub-agents, not the agent doing the delegating. The root registry's
/// own denial set is empty, so `admits` is what keeps `disabled_tools = ["agent_spawn"]` (the
/// natural way to write "sub-agents may not spawn sub-agents") from deleting the root agent's
/// ability to delegate at all.
#[tokio::test]
async fn registry_admits_is_answered_by_the_registry_not_the_config() {
    let root =
        subagent_registry(ToolScope::default(), meka_base::config::MemoryAccess::Write).await;
    assert!(root.admits("agent_spawn"));
    assert!(root.admits("agent_delete"));

    let worker = subagent_registry(
        ToolScope::new(Vec::new(), vec!["agent_spawn".to_string()]),
        meka_base::config::MemoryAccess::Write,
    )
    .await;
    assert!(!worker.admits("agent_spawn"));
    assert!(worker.admits("agent_list"));
}

/// The MCP meta-tools are registered outside `register_builtin`, so `admits` is the only thing
/// standing between them and a deny list that names them.
#[tokio::test]
async fn registry_admits_covers_the_directly_registered_tools() {
    let registry = subagent_registry(
        ToolScope::new(Vec::new(), vec!["mcp_resource_read".to_string()]),
        meka_base::config::MemoryAccess::Write,
    )
    .await;
    assert!(!registry.admits("mcp_resource_read"));
    assert!(registry.admits("mcp_resource_list"));
}

/// `allowed_tools` is exhaustive, and before the MCP meta-tools were filterable at all they
/// registered regardless of it. Applying it to them now would delete seven tools from every
/// install that has an allow-list, on upgrade, with nothing in the config naming them. The
/// block-list half does apply, because naming a tool there has always meant "remove this one".
#[tokio::test]
async fn allowed_tools_does_not_reach_the_mcp_meta_tools() {
    // Asserted through `register_all` rather than the predicate alone: the regression this
    // guards was in the wiring (which predicate `register_all` calls), so a test that only
    // exercised `admits_infrastructure` would pass with the wiring wrong.
    let manager = meka_mcp::McpClientManager::prepare(
        &[meka_base::config::McpServerConfig::for_test("notes")],
        None,
        None,
        meka_mcp::McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");

    let allow_listed = ToolRegistry::new_with_filter(BuiltinToolFilter::from_config(
        Some(vec!["file_read".to_string()]),
        Vec::new(),
        HashMap::new(),
    ));
    mcp_resources::register_all(&allow_listed, std::sync::Arc::clone(&manager));
    assert!(
        allow_listed.get("mcp_resource_read").is_some(),
        "an exhaustive allowed_tools must not silently take the MCP meta-tools"
    );
    assert!(
        !allow_listed.admits("file_write"),
        "while still biting the tools it always did"
    );

    let block_listed = ToolRegistry::new_with_filter(BuiltinToolFilter::from_config(
        None,
        vec!["mcp_resource_read".to_string()],
        HashMap::new(),
    ));
    mcp_resources::register_all(&block_listed, manager);
    assert!(
        block_listed.get("mcp_resource_read").is_none(),
        "naming one explicitly does remove it"
    );
    assert!(block_listed.get("mcp_prompt_get").is_some());
}

/// Every meta-tool name must be a real one, and must be in `BUILTIN_TOOL_NAMES` too: the
/// allow-list warning treats "not in `BUILTIN_TOOL_NAMES`" and "is a meta-tool" as different
/// cases, so a name in neither list would fall through both.
#[test]
fn mcp_meta_tool_names_are_a_subset_of_the_builtins() {
    let known: HashSet<&str> = BUILTIN_TOOL_NAMES.iter().copied().collect();
    for name in MCP_META_TOOL_NAMES {
        assert!(
            known.contains(name),
            "BUILTIN_TOOL_NAMES is missing '{name}'"
        );
    }
    let mut sorted = MCP_META_TOOL_NAMES.to_vec();
    sorted.sort_unstable();
    assert_eq!(
        MCP_META_TOOL_NAMES,
        sorted.as_slice(),
        "keep the list sorted"
    );
    assert_eq!(MCP_META_TOOL_NAMES.len(), 7);
}

/// Every name a user may put in `[tools]` or `[subagents]` has to be in `BUILTIN_TOOL_NAMES`,
/// or the stale-entry warning fires on a correct entry and invites them to "fix" it.
#[test]
fn builtin_tool_names_covers_the_deniable_families() {
    let known: HashSet<&str> = BUILTIN_TOOL_NAMES.iter().copied().collect();
    for name in [
        "conversation_search",
        "conversation_read",
        "schedule_create",
        "task_list",
        "mcp_resource_read",
        "mcp_resource_updates_list",
        "agent_followup",
        "agent_steer",
    ] {
        assert!(
            known.contains(name),
            "BUILTIN_TOOL_NAMES is missing '{name}'"
        );
    }
    let mut sorted = BUILTIN_TOOL_NAMES.to_vec();
    sorted.sort_unstable();
    assert_eq!(
        BUILTIN_TOOL_NAMES,
        sorted.as_slice(),
        "keep the list sorted"
    );
}

#[test]
fn server_of_tool_splits_on_the_first_separator() {
    assert_eq!(server_of_tool("mcp__notion__create_page"), Some("notion"));
    // Tool names may themselves contain `__`; server names may not.
    assert_eq!(server_of_tool("mcp__notion__a__b"), Some("notion"));
    assert_eq!(server_of_tool("file_write"), None);
    assert_eq!(server_of_tool("mcp__malformed"), None);
}

#[test]
fn builtin_tool_names_covers_canonical_set() {
    // Guard against forgetting to add a new built-in to the canonical list that drives
    // stale-entry warnings. Update this assertion deliberately when adding a tool in
    // register_core_tools.
    let names: HashSet<&str> = BUILTIN_TOOL_NAMES.iter().copied().collect();
    for expected in &[
        "file_read",
        "file_write",
        "file_edit",
        "file_find",
        "file_search",
        "shell_execute",
        "web_fetch",
        "checklist_add",
        "scratchpad_read",
        "scratchpad_write",
        "scratchpad_edit",
        "scratchpad_list",
        "scratchpad_delete",
        "skill_read",
        "skill_search",
        "skill_write",
        "skill_delete",
        "image_render",
        "agent_spawn",
        "tool_load",
    ] {
        assert!(
            names.contains(expected),
            "BUILTIN_TOOL_NAMES missing '{expected}'"
        );
    }
}

/// The registry a test builds over the store alone ([`ToolRegistry::build_default_for_test`]) hands
/// `task_cancel` the store-backed port over the session's own handles, so a cancel signals the
/// work this process started for the session.
#[tokio::test]
async fn the_store_backed_ports_reach_their_tools_over_the_session_s_own_cells() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let cells = crate::session::SessionCells {
        session_id: crate::session::SharedSessionId::new(Some(session_id)),
        ..crate::session::SessionCells::for_test(
            shared_permission_for_test(),
            meka_base::workspace::SharedCwd::new(std::path::PathBuf::from(".")),
            meka_base::workspace::SharedRoots::default(),
        )
    };
    let registry = ToolRegistry::build_default_for_test(
        &crate::session::SessionMaterials {
            background: meka_base::config::ResolvedBackgroundConfig {
                enabled: true,
                max_tasks: 4,
            },
            ..crate::session::SessionMaterials::for_test(store.clone())
        },
        &cells,
        &crate::session::AgentOptions::for_test(),
        crate::subagent::no_children_for_test(),
    )
    .expect("registry builds");
    let task = meka_base::task::BackgroundTask {
        id: Uuid::new_v4().to_string(),
        session_id,
        tool: "shell_execute".to_string(),
        label: "sleep 600".to_string(),
        status: meka_base::task::TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    store
        .background_store()
        .start_background_task(&task)
        .await
        .expect("start task");
    let token = tokio_util::sync::CancellationToken::new();
    cells
        .background_tasks
        .try_reserve(task.id.clone(), session_id, token.clone(), 4)
        .await;

    registry
        .get("task_cancel")
        .expect("task_cancel is registered")
        .execute(
            serde_json::json!({"all": true}),
            crate::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
        )
        .await
        .expect("answered");

    assert!(token.is_cancelled(), "the session's own handle is signaled");
}
