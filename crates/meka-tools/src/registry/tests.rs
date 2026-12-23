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

/// The definitions a request carries on `registry`'s wire once `messages` have been said.
fn definitions_active(registry: &ToolRegistry, messages: &[Message]) -> Vec<ToolDefinition> {
    let conversation = meka_base::conversation::Conversation::from_vec(messages.to_vec());
    let loaded = load_tool::loaded_tool_names(&conversation, registry.deferred_tool_delivery());
    registry.active_tools(&loaded).definitions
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
    registry.register_load_tool_for_test();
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
    let active = definitions_active(&registry, &[]);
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

/// A registry holding compaction's plumbing and `tool_load`, on a wire that declares its
/// deferred tools, so a request carries every eager tool in its tools array and every deferred
/// one beside it.
fn declaring_registry() -> ToolRegistry {
    let registry = ToolRegistry::new();
    registry.register_load_tool_for_test();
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

/// The names a request carries, in its order: the tools array but for the loader the fixture
/// holds, then the deferred declarations.
fn carried_names(registry: &ToolRegistry) -> (Vec<String>, Vec<String>) {
    let carried = registry.active_tools(&[]);
    let names = |definitions: Vec<ToolDefinition>| {
        definitions
            .into_iter()
            .map(|definition| definition.name)
            .filter(|name| name != LOAD_TOOL_NAME)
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
        serde_json::to_string(&definitions_active(registry, &[])).expect("definitions serialize")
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

    let baseline = definitions_active(&registry, &[]);
    assert!(!baseline.iter().any(|t| t.name == "fixture_alpha"));
    assert!(!baseline.iter().any(|t| t.name == "fixture_beta"));

    let messages = vec![
        load_tool_use("u1", "fixture_alpha"),
        tool_result("u1", "ok", false),
    ];
    let after_load = definitions_active(&registry, &messages);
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
    let active = definitions_active(&registry, &messages);
    assert!(!active.iter().any(|t| t.name == "fixture_alpha"));
}

/// What a request carries follows the wire. Appending: a loaded deferred tool joins the array.
/// Declaring by reference: every deferred tool rides as a deferred definition whatever was
/// loaded, and the discovery tools stay. Where the endpoint's own search item loads: the same,
/// with `tool_search` alone of the discovery tools, declared as that item takes its arguments.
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
    assert_eq!(
        active
            .iter()
            .filter(|name| is_discovery_tool(name))
            .collect::<Vec<_>>(),
        [SEARCH_TOOL_NAME],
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
    assert!(matches!(registry.find("mcp_probe"), crate::Found::Rejected));
}

/// The two discovery tools exist to find deferred tools: with none deferred they are two
/// schemas the model can only call for nothing, and the moment one is deferred they ride.
#[tokio::test]
async fn the_discovery_tools_ride_only_while_something_is_deferred() {
    let registry = tool_registry_for_test().await;
    let names = |registry: &ToolRegistry| -> Vec<String> {
        definitions_active(registry, &[])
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
    let active = definitions_active(&registry, &[]);
    assert!(
        !active.iter().any(|tool| is_discovery_tool(&tool.name)),
        "{:?}",
        active.iter().map(|tool| &tool.name).collect::<Vec<_>>()
    );
}

/// The gauge prices what the window holds. A deferred declaration carries the background
/// property so the expanded schema offers it, but until the model loads the tool neither the
/// schema nor the property is in the window, so a load adds to the price of a wire that
/// declares its deferred tools what it adds to an appending one's, and nothing before it.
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
    // The two deliveries describe `tool_search` in their own words, so their totals differ by
    // that much and no more: what is compared is what the deferred tool costs.
    let described = |active: &ActiveTools| {
        let search = active
            .definitions
            .iter()
            .find(|definition| definition.name == SEARCH_TOOL_NAME)
            .expect("`tool_search` rides");
        meka_base::tokens::estimate_text(&search.description)
    };
    publish(DeferredToolDelivery::Appended);
    let appended_search = described(&registry.active_tools(&[]));
    assert_eq!(
        referenced_bare.schema_tokens - described(&referenced_bare),
        appended_bare - appended_search,
        "nothing loaded"
    );
    assert_eq!(
        referenced_loaded.schema_tokens - referenced_bare.schema_tokens,
        appended_loaded - appended_bare,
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
    let active = definitions_active(&registry, &messages);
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

/// `allowed_tools` is exhaustive, and the MCP meta-tools stay outside it: applied to them it
/// would delete seven tools from every install that has an allow-list, with nothing in the
/// config naming them. The block-list half does apply, because naming a tool there means
/// "remove this one".
#[tokio::test]
async fn allowed_tools_does_not_reach_the_mcp_meta_tools() {
    // Asserted through `register_all` rather than the predicate alone: what this guards is the
    // wiring (which predicate `register_all` calls), so a test that only exercised
    // `admits_infrastructure` would pass with the wiring wrong.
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

/// Publish a wire that delivers as `delivery`, rejecting the tool names in `rejected`, on a
/// registry built by `tool_registry_for_test`.
fn deliver(
    registry: &ToolRegistry,
    delivery: meka_provider::DeferredToolDelivery,
    rejected: &[&str],
) {
    let mut provider =
        meka_provider::mock::MockProvider::from_rounds(Vec::new()).delivering(delivery);
    for name in rejected {
        provider = provider.rejecting(name);
    }
    registry
        .profile
        .get()
        .expect("the test registry published its cells' profile")
        .store(&crate::subagent::testing::binding_on(Arc::new(provider)).current());
}

/// Where a loaded tool is called through `tool_call`, the request carries the three discovery
/// tools while something is deferred and none with nothing deferred, a loaded tool neither joins
/// the array nor is handed over nor priced, since its schema is text in the conversation, and
/// `tool_call` rides under no other delivery. The catalog the model reads lists it where it
/// rides, and the listing of what is registered under every delivery, as the registry holds it.
#[tokio::test]
async fn an_indirect_wire_carries_tool_call_and_no_loaded_tool() {
    use meka_provider::DeferredToolDelivery;
    let names = |active: &ActiveTools| -> Vec<String> {
        active
            .definitions
            .iter()
            .map(|definition| definition.name.clone())
            .collect()
    };
    let registry = tool_registry_for_test().await;
    registry.enable_background();
    registry.register_deferred_fixture("mcp__kv__fetch");
    let loaded = vec!["mcp__kv__fetch".to_string()];

    deliver(&registry, DeferredToolDelivery::Indirect, &[]);
    let bare = registry.active_tools(&[]);
    let with_a_load = registry.active_tools(&loaded);
    for name in [SEARCH_TOOL_NAME, LOAD_TOOL_NAME, CALL_TOOL_NAME] {
        assert!(names(&bare).iter().any(|riding| riding == name), "{name}");
    }
    assert_eq!(names(&with_a_load), names(&bare));
    assert!(with_a_load.deferred_definitions.is_empty());
    assert_eq!(with_a_load.schema_tokens, bare.schema_tokens);

    for delivery in [
        DeferredToolDelivery::Appended,
        DeferredToolDelivery::Referenced,
        DeferredToolDelivery::Searched,
    ] {
        deliver(&registry, delivery, &[]);
        let riding = names(&registry.active_tools(&loaded));
        assert!(
            !riding.iter().any(|name| name == CALL_TOOL_NAME),
            "{delivery:?}: {riding:?}"
        );
    }
    // What it costs where it rides is its own schema's, on top of what an appending wire carries
    // with nothing loaded.
    deliver(&registry, DeferredToolDelivery::Appended, &[]);
    assert!(bare.schema_tokens > registry.active_tools(&[]).schema_tokens);

    for delivery in [
        DeferredToolDelivery::Appended,
        DeferredToolDelivery::Indirect,
        DeferredToolDelivery::Referenced,
        DeferredToolDelivery::Searched,
    ] {
        deliver(&registry, delivery, &[]);
        let registered = registry.registered_catalog();
        let shown = registry.tool_catalog();
        let listed = |catalog: &[(String, String, Permission, bool)], name: &str| {
            catalog.iter().find(|entry| entry.0 == name).cloned()
        };
        assert!(
            matches!(listed(&registered, CALL_TOOL_NAME), Some((_, _, _, false))),
            "{delivery:?}"
        );
        assert_eq!(
            listed(&shown, CALL_TOOL_NAME).is_some(),
            delivery == DeferredToolDelivery::Indirect,
            "{delivery:?}"
        );
        for catalog in [&registered, &shown] {
            assert!(
                matches!(listed(catalog, "mcp__kv__fetch"), Some((_, _, _, true))),
                "{delivery:?}"
            );
        }
    }

    let nothing_deferred = tool_registry_for_test().await;
    deliver(&nothing_deferred, DeferredToolDelivery::Indirect, &[]);
    let riding = names(&nothing_deferred.active_tools(&[]));
    assert!(
        !riding.iter().any(|name| is_discovery_tool(name)),
        "{riding:?}"
    );
}

/// A registry on a wire with `delivery`, holding the built-in tools `filter` leaves it and two
/// deferred tools, `mcp__kv__fetch` and `mcp__kv__store`.
async fn registry_deferring(
    delivery: meka_provider::DeferredToolDelivery,
    filter: BuiltinToolFilter,
) -> ToolRegistry {
    let registry = tool_registry_for_test_with_filter(filter).await;
    registry.register_deferred_fixture("mcp__kv__fetch");
    registry.register_deferred_fixture("mcp__kv__store");
    deliver(&registry, delivery, &[]);
    registry
}

/// A filter that withholds the built-in `name`.
fn withholding(name: &str) -> BuiltinToolFilter {
    BuiltinToolFilter {
        disabled: std::collections::HashSet::from([name.to_string()]),
        ..Default::default()
    }
}

/// What the door refuses a call of `name` with, `mcp__kv__fetch` loaded or not.
fn refusal_of(
    registry: &ToolRegistry,
    name: &str,
    input: serde_json::Value,
    fetch_is_loaded: bool,
) -> Option<String> {
    let loaded: Vec<String> = fetch_is_loaded
        .then(|| "mcp__kv__fetch".to_string())
        .into_iter()
        .collect();
    registry.call_runs_as(name, &input, &loaded).refusal
}

/// A `tool_call` where the delivery does not show it is in no request, so it is refused whatever
/// it carries, with how the tool it names is called there: by its own name, after the load the
/// delivery gives where the tool is not loaded, in one sentence. The name is read whether or not
/// `arguments` arrived as an object, since a provider passes an undeclared call's arguments
/// untyped. With no name to read the answer is the one a load of `tool_call` gets, one that names
/// no tool the model can reach is answered as a call of that name, and a registry that holds no
/// `tool_call` leaves the call to the door.
#[tokio::test]
async fn a_tool_call_the_delivery_does_not_show_is_refused_with_how_to_call_the_tool() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    let naming = |tool: &str, arguments: serde_json::Value| serde_json::json!({"name": tool, "arguments": arguments});
    for delivery in [Appended, Referenced, Searched] {
        let registry = registry_deferring(delivery, BuiltinToolFilter::default()).await;
        let loads_with = if delivery == Searched {
            "`tool_search`"
        } else {
            "`tool_load`"
        };
        for arguments in [
            serde_json::json!({"key": "a"}),
            serde_json::json!("{\"key\": \"a\"}"),
        ] {
            let call = naming("mcp__kv__fetch", arguments);
            let loaded = refusal_of(&registry, CALL_TOOL_NAME, call.clone(), true)
                .unwrap_or_else(|| panic!("{delivery:?} {call}: refused"));
            assert!(
                loaded.contains("'mcp__kv__fetch'")
                    && loaded.contains("by its own name")
                    && !loaded.contains("first"),
                "{delivery:?} {call}: {loaded}"
            );
            let unloaded = refusal_of(&registry, CALL_TOOL_NAME, call.clone(), false)
                .unwrap_or_else(|| panic!("{delivery:?} {call}: refused"));
            assert!(
                unloaded.contains(loads_with)
                    && unloaded.contains("'mcp__kv__fetch' by its own name"),
                "{delivery:?} {call}: {unloaded}"
            );
            assert_eq!(
                unloaded.matches("is a deferred tool").count(),
                1,
                "{unloaded}"
            );
        }
        for nameless in [
            serde_json::json!({}),
            serde_json::json!({"arguments": {"key": "a"}}),
            serde_json::json!({"name": " ", "arguments": "{}"}),
            naming(CALL_TOOL_NAME, serde_json::json!({})),
        ] {
            assert_eq!(
                refusal_of(&registry, CALL_TOOL_NAME, nameless.clone(), false),
                Some(load_tool::not_shown_refusal(
                    CALL_TOOL_NAME,
                    load_tool::Instead::CallByName(None)
                )),
                "{delivery:?} {nameless}"
            );
        }
        assert_eq!(
            refusal_of(
                &registry,
                CALL_TOOL_NAME,
                naming("file_read", serde_json::json!({})),
                false,
            ),
            Some(load_tool::not_shown_refusal(
                CALL_TOOL_NAME,
                load_tool::Instead::CallByName(Some("file_read"))
            )),
            "{delivery:?}"
        );
        for arguments in [serde_json::json!({}), serde_json::json!("{}")] {
            let input = naming("no_such_tool", arguments);
            let unknown = registry.call_runs_as(CALL_TOOL_NAME, &input, &[]);
            assert_eq!(
                (unknown.named.map(|named| named.name), unknown.refusal),
                (Some("no_such_tool"), None),
                "{delivery:?}: {input}: the lookup answers for the name, in one step"
            );
        }

        let withheld = registry_deferring(delivery, withholding(CALL_TOOL_NAME)).await;
        assert_eq!(
            refusal_of(
                &withheld,
                CALL_TOOL_NAME,
                naming("mcp__kv__fetch", serde_json::json!({})),
                true
            ),
            None,
            "{delivery:?}: the door says it holds no such tool"
        );
    }

    let shown = registry_deferring(Indirect, BuiltinToolFilter::default()).await;
    assert_eq!(
        refusal_of(
            &shown,
            CALL_TOOL_NAME,
            naming("mcp__kv__fetch", serde_json::json!({})),
            true
        ),
        None,
        "where the delivery shows it, the call runs"
    );
}

/// A step is asked only where the model has the tool that takes it: where `tool_call` is withheld
/// or rejected on a wire that calls through it, a tool runs by its own name once loaded. A
/// tool the wire rejects by name is the dispatch door's to answer.
#[tokio::test]
async fn a_step_whose_tool_the_model_lacks_is_not_asked() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect};
    let fetch = |registry: &ToolRegistry, loaded: bool| {
        refusal_of(registry, "mcp__kv__fetch", serde_json::json!({}), loaded)
    };

    let no_call = registry_deferring(Indirect, withholding(CALL_TOOL_NAME)).await;
    let load_alone = fetch(&no_call, false).expect("not loaded");
    assert!(
        load_alone.contains("`tool_load` first") && !load_alone.contains("tool_call"),
        "{load_alone}"
    );
    assert_eq!(
        fetch(&no_call, true),
        None,
        "loaded, and nothing else calls it"
    );
    let rejected_call = registry_deferring(Indirect, BuiltinToolFilter::default()).await;
    deliver(&rejected_call, Indirect, &[CALL_TOOL_NAME]);
    assert_eq!(
        fetch(&rejected_call, true),
        None,
        "the wire rejects `tool_call`"
    );

    let rejected = registry_deferring(Appended, BuiltinToolFilter::default()).await;
    deliver(&rejected, Appended, &["mcp__kv__fetch"]);
    assert_eq!(
        fetch(&rejected, false),
        None,
        "the door says the wire rejects it"
    );
    assert!(
        refusal_of(&rejected, "mcp__kv__store", serde_json::json!({}), false).is_some(),
        "the tool beside it is still loaded first"
    );
}

/// The search item is the registry's `tool_search`: where the wire's own item loads, a request
/// is handed the tool while the registry holds it and something is deferred, described and
/// shaped as that item, and is handed none where a filter withholds it or nothing is deferred,
/// so a wire declares no item the registry does not hold.
#[tokio::test]
async fn a_request_is_handed_the_search_item_only_where_the_registry_holds_tool_search() {
    use meka_provider::DeferredToolDelivery::Searched;
    let search = |registry: &ToolRegistry| {
        registry
            .active_tools(&[])
            .definitions
            .into_iter()
            .find(|definition| definition.name == SEARCH_TOOL_NAME)
    };
    let held = registry_deferring(Searched, BuiltinToolFilter::default()).await;
    let item = search(&held).expect("the item rides");
    assert!(
        item.parameters["properties"].get("names").is_some()
            && item.parameters.get("required").is_none(),
        "{}",
        item.parameters
    );
    assert!(item.description.contains("load them by exact name"));
    assert!(
        !held
            .active_tools(&[])
            .definitions
            .iter()
            .any(|definition| definition.name == LOAD_TOOL_NAME),
        "`tool_load` has no use there"
    );

    let withheld = registry_deferring(Searched, withholding(SEARCH_TOOL_NAME)).await;
    assert!(search(&withheld).is_none(), "a filter withholds it");
    assert!(
        !withheld
            .tool_catalog()
            .iter()
            .any(|entry| entry.0 == SEARCH_TOOL_NAME),
        "and the model is not shown it"
    );

    let nothing_deferred = tool_registry_for_test().await;
    deliver(&nothing_deferred, Searched, &[]);
    assert!(search(&nothing_deferred).is_none(), "nothing to find");

    // The gauge prices the item as the request declares it.
    let bare = withheld.active_tools(&[]).schema_tokens;
    assert!(held.active_tools(&[]).schema_tokens > bare);
}

/// The catalog the model reads is what a request carries: each discovery tool where the
/// delivery shows it and something is deferred, and none with nothing deferred. The listing of
/// what is registered names every one whatever the delivery.
#[tokio::test]
async fn the_catalog_the_model_reads_lists_the_discovery_tools_a_request_carries() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    let discovery = |catalog: Vec<(String, String, Permission, bool)>| -> Vec<String> {
        catalog
            .into_iter()
            .map(|entry| entry.0)
            .filter(|name| is_discovery_tool(name))
            .collect()
    };
    for (delivery, shown) in [
        (Appended, vec![LOAD_TOOL_NAME, SEARCH_TOOL_NAME]),
        (Referenced, vec![LOAD_TOOL_NAME, SEARCH_TOOL_NAME]),
        (Searched, vec![SEARCH_TOOL_NAME]),
        (Indirect, vec![
            CALL_TOOL_NAME,
            LOAD_TOOL_NAME,
            SEARCH_TOOL_NAME,
        ]),
    ] {
        let registry = registry_deferring(delivery, BuiltinToolFilter::default()).await;
        assert_eq!(discovery(registry.tool_catalog()), shown, "{delivery:?}");
        let carried: Vec<String> = registry
            .active_tools(&[])
            .definitions
            .into_iter()
            .map(|definition| definition.name)
            .filter(|name| is_discovery_tool(name))
            .collect();
        let mut carried_sorted = carried.clone();
        carried_sorted.sort();
        assert_eq!(carried_sorted, shown, "{delivery:?}: the request agrees");
        assert_eq!(
            discovery(registry.registered_catalog()),
            [CALL_TOOL_NAME, LOAD_TOOL_NAME, SEARCH_TOOL_NAME],
            "{delivery:?}"
        );

        let nothing_deferred = tool_registry_for_test().await;
        deliver(&nothing_deferred, delivery, &[]);
        assert!(
            discovery(nothing_deferred.tool_catalog()).is_empty(),
            "{delivery:?}: nothing to find"
        );
    }
}

/// One exchange in a conversation: a call of `tool` with `input`, and a result that did not fail
/// holding `content`.
fn exchange(
    log: &mut meka_base::conversation::Conversation,
    id: &str,
    tool: &str,
    input: serde_json::Value,
    content: Vec<meka_base::conversation::ToolResultContent>,
) {
    use meka_base::conversation::{ContentBlock, Message};
    log.append(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.to_string(),
            name: tool.to_string(),
            input,
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    });
    log.append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            content,
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
}

/// What the door refuses the next call of `mcp__kv__fetch` with, as `delivery` has the model
/// make it, the loaded tools read off `log`.
fn refusal_after(
    registry: &ToolRegistry,
    log: &meka_base::conversation::Conversation,
    delivery: meka_provider::DeferredToolDelivery,
) -> Option<String> {
    let loaded = load_tool::loaded_tool_names(log, delivery);
    let (name, input) = if delivery.calls_indirectly() {
        (
            CALL_TOOL_NAME,
            serde_json::json!({"name": "mcp__kv__fetch", "arguments": {}}),
        )
    } else {
        ("mcp__kv__fetch", serde_json::json!({}))
    };
    registry.call_runs_as(name, &input, &loaded).refusal
}

/// A load counts while the view shows the model the schema in the form the serving delivery
/// reads, so a call after anything less is refused with the load it needs: a reference a
/// degrade stripped, a reference where the schema is read as text or the wire expands only its
/// search item's, a reference beside other content, schema text where the wire declares by
/// reference, and a schema a large-output preview stands in for. The same exchange in the form
/// the delivery reads leaves the call to run.
#[tokio::test]
async fn a_load_whose_schema_the_view_does_not_show_is_asked_for_again() {
    use meka_base::conversation::{Conversation, ToolResultContent};
    use meka_provider::DeferredToolDelivery::{Indirect, Referenced, Searched};
    let reference = || ToolResultContent::ToolReference {
        tool_name: "mcp__kv__fetch".to_string(),
    };
    let note = || ToolResultContent::HarnessNote {
        note: "its non-text content was removed".to_string(),
    };
    let text = || ToolResultContent::Text {
        text: "# mcp__kv__fetch\n\n## Schema".to_string(),
    };
    let preview = || ToolResultContent::LargeOutput {
        scratchpad_entry: "tool_load_1".to_string(),
        size_bytes: 40_000,
        preview: "# mcp__kv__fetch".to_string(),
    };
    let load = || serde_json::json!({"name": "mcp__kv__fetch"});
    let search = || serde_json::json!({"names": ["mcp__kv__fetch"]});

    for (what, delivery, tool, input, content, loads_with) in [
        (
            "a reference a degrade stripped",
            Referenced,
            LOAD_TOOL_NAME,
            load(),
            vec![note()],
            "`tool_load` first",
        ),
        (
            "a reference beside other content, which goes as its name",
            Referenced,
            LOAD_TOOL_NAME,
            load(),
            vec![reference(), note()],
            "`tool_load` first",
        ),
        (
            "schema text where the endpoint expands references",
            Referenced,
            LOAD_TOOL_NAME,
            load(),
            vec![text()],
            "`tool_load` first",
        ),
        (
            "a reference where the schema is read as text",
            Indirect,
            LOAD_TOOL_NAME,
            load(),
            vec![reference()],
            "`tool_load` first",
        ),
        (
            "a preview standing in for the schema",
            Indirect,
            LOAD_TOOL_NAME,
            load(),
            vec![preview()],
            "`tool_load` first",
        ),
        (
            "a `tool_load` reference, which the search item's wire does not expand",
            Searched,
            LOAD_TOOL_NAME,
            load(),
            vec![reference()],
            "`tool_search`",
        ),
        (
            "schema text where the search item declares",
            Searched,
            SEARCH_TOOL_NAME,
            search(),
            vec![text()],
            "`tool_search`",
        ),
    ] {
        let registry = registry_deferring(delivery, BuiltinToolFilter::default()).await;
        let mut log = Conversation::new();
        exchange(&mut log, "l1", tool, input, content);
        let refusal = refusal_after(&registry, &log, delivery)
            .unwrap_or_else(|| panic!("{what} under {delivery:?} is no load"));
        assert!(refusal.contains(loads_with), "{what}: {refusal}");
    }

    for (delivery, tool, input, content) in [
        (Referenced, LOAD_TOOL_NAME, load(), vec![reference()]),
        (Referenced, SEARCH_TOOL_NAME, search(), vec![reference()]),
        (Searched, SEARCH_TOOL_NAME, search(), vec![reference()]),
        (Searched, SEARCH_TOOL_NAME, search(), vec![
            reference(),
            text(),
        ]),
        (Indirect, LOAD_TOOL_NAME, load(), vec![text()]),
        (Indirect, LOAD_TOOL_NAME, load(), vec![text(), note()]),
    ] {
        let registry = registry_deferring(delivery, BuiltinToolFilter::default()).await;
        let mut log = Conversation::new();
        exchange(&mut log, "l1", tool, input, content.clone());
        assert_eq!(
            refusal_after(&registry, &log, delivery),
            None,
            "{delivery:?}: {tool} answered with {content:?} is a load"
        );
    }
}

/// A load in the rounds a compaction kept verbatim still counts: the view the model is sent
/// holds the exchange, so the call after the boundary runs under every delivery.
#[tokio::test]
async fn a_load_in_the_rounds_a_compaction_kept_still_counts() {
    use meka_base::conversation::{CompactionRecord, Conversation, Message, ToolResultContent};
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    let reference = || ToolResultContent::ToolReference {
        tool_name: "mcp__kv__fetch".to_string(),
    };
    let text = || ToolResultContent::Text {
        text: "# mcp__kv__fetch\n\n## Schema".to_string(),
    };
    for (delivery, tool, input, content) in [
        (
            Appended,
            LOAD_TOOL_NAME,
            serde_json::json!({"name": "mcp__kv__fetch"}),
            vec![text()],
        ),
        (
            Referenced,
            LOAD_TOOL_NAME,
            serde_json::json!({"name": "mcp__kv__fetch"}),
            vec![reference()],
        ),
        (
            Searched,
            SEARCH_TOOL_NAME,
            serde_json::json!({"names": ["mcp__kv__fetch"]}),
            vec![reference()],
        ),
        (
            Indirect,
            LOAD_TOOL_NAME,
            serde_json::json!({"name": "mcp__kv__fetch"}),
            vec![text()],
        ),
    ] {
        let registry = registry_deferring(delivery, BuiltinToolFilter::default()).await;
        let mut log = Conversation::new();
        log.append(Message::user("go"));
        exchange(&mut log, "l1", tool, input, content);
        let kept: Vec<Message> = log.as_slice()[1..].to_vec();
        // Nothing in the snapshot, so the tail alone is what keeps the load.
        log.replace_for_compaction(
            Message::user("[summary]"),
            kept,
            Default::default(),
            Default::default(),
            CompactionRecord::for_test(),
        );
        assert_eq!(
            refusal_after(&registry, &log, delivery),
            None,
            "{delivery:?}: the kept rounds hold the load"
        );
    }
}

/// A discovery tool the delivery does not show is in no request, so a call of it is refused at
/// the door with what the profile uses in its place, and never runs: a `tool_load` where the
/// wire's own search item loads would answer with a reference that wire sends as a bare name.
/// The tool that loads is named only where the registry holds it, and a registry that holds no
/// such tool leaves the call to the door.
#[tokio::test]
async fn a_discovery_tool_the_delivery_does_not_show_is_refused_at_the_door() {
    use meka_provider::DeferredToolDelivery::{Appended, Searched};
    let load = || serde_json::json!({"name": "mcp__kv__fetch"});
    let searched = registry_deferring(Searched, BuiltinToolFilter::default()).await;
    let refusal = refusal_of(&searched, LOAD_TOOL_NAME, load(), false).expect("not shown");
    assert!(
        refusal.contains("'tool_load' is not used on this profile")
            && refusal.contains("`tool_search`"),
        "{refusal}"
    );

    let no_search = registry_deferring(Searched, withholding(SEARCH_TOOL_NAME)).await;
    let refusal = refusal_of(&no_search, LOAD_TOOL_NAME, load(), false).expect("not shown");
    assert!(
        refusal.contains("'tool_load' is not used on this profile")
            && !refusal.contains("tool_search"),
        "{refusal}"
    );

    let withheld = registry_deferring(Searched, withholding(LOAD_TOOL_NAME)).await;
    assert_eq!(
        refusal_of(&withheld, LOAD_TOOL_NAME, load(), false),
        None,
        "the door says it holds no such tool"
    );
    let shown = registry_deferring(Appended, BuiltinToolFilter::default()).await;
    assert_eq!(refusal_of(&shown, LOAD_TOOL_NAME, load(), false), None);
    assert_eq!(
        refusal_of(
            &searched,
            SEARCH_TOOL_NAME,
            serde_json::json!({"query": "kv"}),
            false
        ),
        None,
        "the search item is shown under every delivery"
    );
}

/// A filter that withholds every tool that loads a deferred one, whatever the delivery.
fn withholding_the_loaders() -> BuiltinToolFilter {
    BuiltinToolFilter {
        disabled: [LOAD_TOOL_NAME, SEARCH_TOOL_NAME]
            .map(str::to_string)
            .into(),
        ..Default::default()
    }
}

/// A worker's registry under the allow-list `allowed`, with a server's two deferred tools and the
/// discovery tools put through it as a spawn puts them, on a wire with `delivery`.
fn registry_allowing(
    delivery: meka_provider::DeferredToolDelivery,
    allowed: &[&str],
) -> ToolRegistry {
    let registry = ToolRegistry::for_test_allowing(Vec::new(), allowed);
    registry.publish_profile_for_test(&crate::subagent::testing::binding_on(Arc::new(
        meka_provider::mock::MockProvider::from_rounds(Vec::new()).delivering(delivery),
    )));
    registry.register_search_tool_for_test();
    registry.register_load_tool_for_test();
    registry.register_call_tool_for_test();
    let served = ["mcp__kv__fetch", "mcp__kv__store"];
    registry.replace_server_tools(
        "kv",
        served
            .iter()
            .map(|name| {
                Arc::new(crate::FixtureDeferredTool {
                    name: name.to_string(),
                }) as Arc<dyn Tool>
            })
            .collect(),
        &served.map(str::to_string),
    );
    registry
}

/// Every name a request carries, declared or deferred, with `loaded` loaded.
fn names_carried(registry: &ToolRegistry, loaded: &[String]) -> Vec<String> {
    let active = registry.active_tools(loaded);
    active
        .definitions
        .into_iter()
        .chain(active.deferred_definitions)
        .map(|definition| definition.name)
        .collect()
}

/// Where nothing loads a deferred tool and no allow-list names it, it is withheld with the tool
/// that would have loaded it, under every delivery and however the loader was taken away: no
/// request carries it, the catalog, a search and the hints do not offer it, an earlier load does
/// not bring it back, it costs nothing, and a call that reaches it, by its own name or through
/// `tool_call`, finds what a call of a name the registry does not hold finds.
#[tokio::test]
async fn a_deferred_tool_nothing_loads_is_withheld() {
    use meka_base::conversation::{Conversation, ToolResultContent};
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    let fetch = "mcp__kv__fetch";
    let narrow = || BuiltinToolFilter {
        allowed: Some(std::collections::HashSet::from(["file_read".to_string()])),
        ..Default::default()
    };
    // Loaded while the loader was held, as text and by reference: every form a delivery counts.
    let mut log = Conversation::new();
    for (id, content) in [
        ("l1", ToolResultContent::Text {
            text: "## Schema".to_string(),
        }),
        ("l2", ToolResultContent::ToolReference {
            tool_name: fetch.to_string(),
        }),
    ] {
        exchange(
            &mut log,
            id,
            LOAD_TOOL_NAME,
            serde_json::json!({"name": fetch}),
            vec![content],
        );
    }
    exchange(
        &mut log,
        "l3",
        SEARCH_TOOL_NAME,
        serde_json::json!({"names": [fetch]}),
        vec![ToolResultContent::ToolReference {
            tool_name: fetch.to_string(),
        }],
    );

    for delivery in [Appended, Referenced, Searched, Indirect] {
        let rejected = registry_deferring(delivery, BuiltinToolFilter::default()).await;
        deliver(&rejected, delivery, &[LOAD_TOOL_NAME, SEARCH_TOOL_NAME]);
        for (what, registry) in [
            (
                "a filter disables the loaders",
                registry_deferring(delivery, withholding_the_loaders()).await,
            ),
            (
                "a filter's allow-list leaves them out",
                registry_deferring(delivery, narrow()).await,
            ),
            ("the wire rejects both", rejected),
        ] {
            let what = format!("{delivery:?}, {what}");
            assert!(registry.get(fetch).is_some(), "{what}: registered");
            let loaded = load_tool::loaded_tool_names(&log, delivery);
            assert_eq!(loaded, vec![fetch], "{what}: loaded once");

            let carried = names_carried(&registry, &loaded);
            assert!(carried.contains(&"file_read".to_string()), "{carried:?}");
            assert!(
                !carried
                    .iter()
                    .any(|name| name.starts_with("mcp__") || is_discovery_tool(name)),
                "{what}: {carried:?}"
            );
            assert_eq!(
                registry.active_tools(&loaded).schema_tokens,
                registry.active_tools(&[]).schema_tokens,
                "{what}: the load prices nothing"
            );
            let catalog = registry.tool_catalog();
            assert!(
                !catalog
                    .iter()
                    .any(|entry| entry.0.starts_with("mcp__") || is_discovery_tool(&entry.0)),
                "{what}: {catalog:?}"
            );
            let offered = registry.offered_tool_names();
            assert!(
                !offered.iter().any(|name| name.starts_with("mcp__")),
                "{what}: {offered:?}"
            );

            // The name and one the registry never held are told apart nowhere.
            for name in [fetch, "mcp__kv__no_such_tool"] {
                assert!(
                    matches!(registry.find(name), Found::Nothing),
                    "{what}: {name}"
                );
                let nothing_said = serde_json::json!({});
                let by_name = registry.call_runs_as(name, &nothing_said, &loaded);
                assert!(
                    by_name.named.is_none() && by_name.refusal.is_none(),
                    "{what}: {name}: the lookup answers"
                );
                if registry.get(CALL_TOOL_NAME).is_none() {
                    continue;
                }
                for arguments in [serde_json::json!({"key": "a"}), serde_json::json!("{}")] {
                    let input = serde_json::json!({"name": name, "arguments": arguments});
                    let through = registry.call_runs_as(CALL_TOOL_NAME, &input, &loaded);
                    assert_eq!(
                        (through.named.map(|named| named.name), through.refusal),
                        (Some(name), None),
                        "{what}: {input}: answered for the name it names"
                    );
                }
            }
        }
    }

    // A search that is held where it loads nothing finds only what the model has.
    for delivery in [Appended, Indirect] {
        let registry = registry_deferring(delivery, withholding(LOAD_TOOL_NAME)).await;
        let found = registry
            .get(SEARCH_TOOL_NAME)
            .expect("held")
            .execute(
                serde_json::json!({"query": fetch}),
                crate::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
            )
            .await
            .expect("answers");
        assert!(
            !found.text_content().contains("**mcp__kv__"),
            "{delivery:?}: {}",
            found.text_content()
        );
    }
}

/// Where nothing loads a deferred tool, one the scope's allow-list names is declared outright under
/// every delivery: the spawner named it. It is in the array with its schema, not deferred in the
/// catalog the model reads, with no discovery tool beside it, and a call of it by its own name runs
/// with nothing asked first. A `tool_call` of it, which no request carries, is refused with that
/// name, its `arguments` an object or a string. A tool the list does not name is not there.
#[tokio::test]
async fn a_deferred_tool_the_scope_names_is_declared_outright_where_nothing_loads_it() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    let fetch = "mcp__kv__fetch";
    for delivery in [Appended, Referenced, Searched, Indirect] {
        let registry = registry_allowing(delivery, &[fetch, CALL_TOOL_NAME]);
        assert!(registry.is_deferred(fetch), "{delivery:?}: the premise");
        let active = registry.active_tools(&[]);
        assert_eq!(
            names_carried(&registry, &[]),
            ["context_replace", fetch],
            "{delivery:?}"
        );
        assert!(active.deferred_definitions.is_empty(), "{delivery:?}");
        let declared = active.definitions.last().expect("declared");
        assert_eq!(
            declared.parameters,
            registry
                .get(fetch)
                .expect("registered")
                .definition()
                .parameters,
            "{delivery:?}: with its schema"
        );
        assert_eq!(
            registry.active_tools(&[fetch.to_string()]).schema_tokens,
            active.schema_tokens,
            "{delivery:?}: a load of it prices it once"
        );
        let catalog = registry.tool_catalog();
        assert_eq!(
            catalog
                .iter()
                .map(|entry| (entry.0.as_str(), entry.3))
                .collect::<Vec<_>>(),
            [("context_replace", false), (fetch, false)],
            "{delivery:?}: not deferred to the model"
        );
        assert!(
            matches!(registry.find(fetch), Found::Active(_)),
            "{delivery:?}"
        );
        assert_eq!(
            refusal_of(&registry, fetch, serde_json::json!({}), false),
            None,
            "{delivery:?}: nothing to load first"
        );
        for arguments in [serde_json::json!({}), serde_json::json!("{}")] {
            let input = serde_json::json!({"name": fetch, "arguments": arguments});
            assert_eq!(
                refusal_of(&registry, CALL_TOOL_NAME, input.clone(), false),
                Some(load_tool::not_shown_refusal(
                    CALL_TOOL_NAME,
                    load_tool::Instead::CallByName(Some(fetch))
                )),
                "{delivery:?}: {input}"
            );
        }
    }
}

/// While the model holds a tool that loads, a deferred tool stays deferred to it, an allow-list
/// naming the tool or not: listed as deferred, loaded first, and declared in the array of no
/// request before it is.
#[tokio::test]
async fn a_deferred_tool_stays_deferred_while_its_loader_is_held() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    let fetch = "mcp__kv__fetch";
    for delivery in [Appended, Referenced, Searched, Indirect] {
        let loader = delivery.loads_with(|_| true).expect("every delivery loads");
        for (what, registry) in [
            (
                "no list",
                registry_deferring(delivery, BuiltinToolFilter::default()).await,
            ),
            (
                "an allow-list naming both",
                registry_allowing(delivery, &[fetch, loader.tool()]),
            ),
        ] {
            let what = format!("{delivery:?}, {what}");
            assert!(
                !registry
                    .active_tools(&[])
                    .definitions
                    .iter()
                    .any(|definition| definition.name == fetch),
                "{what}"
            );
            let catalog = registry.tool_catalog();
            assert!(
                catalog.iter().any(|entry| entry.0 == fetch && entry.3)
                    && catalog
                        .iter()
                        .any(|entry| entry.0 == loader.tool() && !entry.3),
                "{what}: {catalog:?}"
            );
            assert!(matches!(registry.find(fetch), Found::Deferred(_)), "{what}");
            let refusal =
                refusal_of(&registry, fetch, serde_json::json!({}), false).expect("not loaded");
            assert!(
                refusal.contains(&format!("load it with `{}`", loader.tool())),
                "{what}: {refusal}"
            );
        }
    }
}

/// Where a load is answered by reference a `tool_search` loads what it finds, so a registry that
/// holds it and not `tool_load` defers its tools still: they ride with `defer_loading`, the model
/// is told to load with the tool it has, a search by a tool's exact name loads it, and the call
/// then runs. A search that names tools in `names`, as the search item takes them, is told where
/// the name goes.
#[tokio::test]
async fn a_search_that_loads_what_it_finds_stands_in_for_a_withheld_tool_load() {
    use meka_base::conversation::Conversation;
    use meka_provider::DeferredToolDelivery::Referenced;
    let fetch = "mcp__kv__fetch";
    let registry = registry_deferring(Referenced, withholding(LOAD_TOOL_NAME)).await;
    let active = registry.active_tools(&[]);
    assert!(
        active
            .deferred_definitions
            .iter()
            .any(|definition| definition.name == fetch)
            && active
                .definitions
                .iter()
                .any(|definition| definition.name == SEARCH_TOOL_NAME),
        "deferred beside the tool that loads it"
    );
    assert!(
        registry
            .tool_catalog()
            .iter()
            .any(|entry| entry.0 == fetch && entry.3)
    );

    let refusal = refusal_of(&registry, fetch, serde_json::json!({}), false).expect("not loaded");
    assert!(
        refusal.contains("`tool_search` and its name in `query` first")
            && !refusal.contains("tool_load"),
        "{refusal}"
    );
    let by_names = refusal_of(
        &registry,
        SEARCH_TOOL_NAME,
        serde_json::json!({"names": [fetch]}),
        false,
    )
    .expect("`names` is not read here");
    assert!(
        by_names.contains("in `query`") && !by_names.contains("tool_load"),
        "{by_names}"
    );

    let input = serde_json::json!({"query": fetch});
    let found = registry
        .get(SEARCH_TOOL_NAME)
        .expect("held")
        .execute(
            input.clone(),
            crate::ToolContext::for_test(tokio_util::sync::CancellationToken::new()),
        )
        .await
        .expect("answers");
    let mut log = Conversation::new();
    exchange(&mut log, "s1", SEARCH_TOOL_NAME, input, found.content);
    assert_eq!(refusal_after(&registry, &log, Referenced), None, "loaded");
}

/// The call a `tool_call` reaches a tool as is the one it names when that names a deferred tool
/// or a tool the registry does not hold, which the door then answers; an active tool is called
/// by its own name, and so is everything on a registry whose filter withholds `tool_call` or
/// whose wire rejects the name, so withholding the tool withholds what it would call. A key
/// beside `arguments` changes nothing of the tool the call reaches.
#[tokio::test]
async fn a_tool_call_stands_for_the_deferred_tool_it_names() {
    use meka_provider::DeferredToolDelivery;
    let stood_for = |registry: &ToolRegistry, input: serde_json::Value| {
        registry
            .call_stood_for(CALL_TOOL_NAME, &input)
            .map(|named| (named.name.to_string(), named.arguments()))
    };
    let call = || serde_json::json!({"name": "mcp__kv__fetch", "arguments": {"key": "a"}});
    let fetch = || {
        Some((
            "mcp__kv__fetch".to_string(),
            serde_json::json!({"key": "a"}),
        ))
    };
    let registry = tool_registry_for_test().await;
    registry.register_deferred_fixture("mcp__kv__fetch");

    assert_eq!(stood_for(&registry, call()), fetch());
    let mut beside = call();
    beside["background"] = serde_json::json!(true);
    assert_eq!(stood_for(&registry, beside), fetch());
    assert_eq!(
        stood_for(&registry, serde_json::json!({"name": "no_such_tool"})),
        Some(("no_such_tool".to_string(), serde_json::json!({})))
    );
    assert_eq!(
        stood_for(
            &registry,
            serde_json::json!({"name": "file_read", "arguments": {}})
        ),
        None,
        "an active tool is called by its own name"
    );
    assert!(
        registry.call_stood_for("file_read", &call()).is_none(),
        "any other tool's call is its own"
    );

    deliver(&registry, DeferredToolDelivery::Indirect, &[CALL_TOOL_NAME]);
    assert_eq!(stood_for(&registry, call()), None, "rejected");

    let withheld = tool_registry_for_test_with_filter(withholding(CALL_TOOL_NAME)).await;
    withheld.register_deferred_fixture("mcp__kv__fetch");
    assert!(withheld.get(CALL_TOOL_NAME).is_none());
    assert_eq!(stood_for(&withheld, call()), None, "not registered");
}

/// A `tool_call` the door would run as the call it names is refused for any key beside `name` and
/// `arguments`, naming the key and where it goes: a flattened argument or a misspelling of
/// `arguments` would leave the named tool running without what the model sent, and no door reads
/// `background` or `scratchpad` there, a value of the wrong type included. One of those two that
/// asks for nothing leaves the call to run. The refusal is one with the load the call skipped,
/// and a call the registry leaves as itself is not its to answer.
#[tokio::test]
async fn a_key_beside_a_tool_call_s_arguments_is_refused_with_where_it_goes() {
    use meka_provider::DeferredToolDelivery::Indirect;
    let beside = |name: &str, key: &str, value: serde_json::Value| {
        let mut input = serde_json::json!({"name": name, "arguments": {"key": "a"}});
        input[key] = value;
        input
    };
    let registry = registry_deferring(Indirect, BuiltinToolFilter::default()).await;
    for (key, input) in [
        (
            "limit",
            serde_json::json!({"name": "mcp__kv__fetch", "limit": 5}),
        ),
        (
            "args",
            serde_json::json!({"name": "mcp__kv__fetch", "args": {"limit": 5}}),
        ),
        (
            "limit",
            beside("mcp__kv__fetch", "limit", serde_json::Value::Null),
        ),
        (
            "background",
            beside("mcp__kv__fetch", "background", serde_json::json!(true)),
        ),
        (
            "background",
            beside("mcp__kv__fetch", "background", serde_json::json!("true")),
        ),
        (
            "scratchpad",
            beside("mcp__kv__fetch", "scratchpad", serde_json::json!("out")),
        ),
        (
            "scratchpad",
            beside("mcp__kv__fetch", "scratchpad", serde_json::json!(7)),
        ),
    ] {
        let refusal = refusal_of(&registry, CALL_TOOL_NAME, input.clone(), true)
            .unwrap_or_else(|| panic!("{input} is refused"));
        assert_eq!(
            refusal,
            format!(
                "`{key}` is not read: a `tool_call` takes `name` and `arguments`, and the tool's \
                 own arguments go inside `arguments`."
            ),
            "{input}"
        );
        let unloaded = refusal_of(&registry, CALL_TOOL_NAME, input, false).expect("refused");
        assert!(
            unloaded.contains("`tool_load` first") && unloaded.ends_with(&refusal),
            "one refusal says both: {unloaded}"
        );
    }
    assert_eq!(
        refusal_of(
            &registry,
            CALL_TOOL_NAME,
            serde_json::json!({"name": "mcp__kv__fetch", "arguments": {"background": true}}),
            true
        ),
        None,
        "inside `arguments` the key is the named tool's"
    );
    for (key, asks_nothing) in [
        ("background", serde_json::json!(false)),
        ("background", serde_json::Value::Null),
        ("scratchpad", serde_json::json!(" ")),
        ("scratchpad", serde_json::Value::Null),
    ] {
        assert_eq!(
            refusal_of(
                &registry,
                CALL_TOOL_NAME,
                beside("mcp__kv__fetch", key, asks_nothing.clone()),
                true
            ),
            None,
            "{key}: {asks_nothing}"
        );
    }
    assert_eq!(
        refusal_of(
            &registry,
            CALL_TOOL_NAME,
            beside("file_read", "background", serde_json::json!(true)),
            true
        ),
        None,
        "an active tool's call is `tool_call`'s to refuse"
    );
    let withheld = registry_deferring(Indirect, withholding(CALL_TOOL_NAME)).await;
    assert_eq!(
        refusal_of(
            &withheld,
            CALL_TOOL_NAME,
            beside("mcp__kv__fetch", "background", serde_json::json!(true)),
            true
        ),
        None,
        "a registry without `tool_call` leaves the call to the door"
    );
}

/// A server's tool of this name that needs this level and runs in its server's process.
struct ServerTool(&'static str, Permission);

#[async_trait::async_trait]
impl Tool for ServerTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(self.0, "fixture", serde_json::json!({"type": "object"}))
    }

    fn required_permission(&self) -> Permission {
        self.1
    }

    fn runs_outside_confinement(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> meka_base::error::Result<ToolOutput> {
        Ok(ToolOutput::failed("no test calls it"))
    }
}

/// What an agent denies a sub-agent it gives an allow-list, by how it comes by a deferred tool
/// itself ([`Loading`]), the names in the list being the same for each:
///
/// - `file_read`, a built-in, and `ACTIVE`, a server's tool that is not deferred: never denied;
/// - `READ` and `WIDE`, a server's deferred tools that need `read` and `workspace` of their own;
/// - `LATE`, which no server has registered yet, and `META`, a meta-tool no server has brought.
///
/// A row is the discovery tools `[tools]` disables, the tools an override puts at `unrestricted`,
/// the agent's wire, level and approvals switch, and the tools denied, in name order.
#[test]
fn an_agent_gives_a_sub_agent_only_what_it_reaches() {
    use meka_provider::DeferredToolDelivery::{self, Appended, Referenced};
    const ACTIVE: &str = "mcp__kv__active";
    const READ: &str = "mcp__kv__read";
    const WIDE: &str = "mcp__kv__wide";
    const LATE: &str = "mcp__kv__late";
    const META: &str = "mcp_resource_list";
    const LOAD: &str = LOAD_TOOL_NAME;
    const SEARCH: &str = SEARCH_TOOL_NAME;
    const EVERY: Names = &[LATE, READ, WIDE, META, LOAD, SEARCH];
    type Names = &'static [&'static str];
    let (none, read, workspace) = (Permission::None, Permission::Read, Permission::Workspace);
    // One agent a line, which rustfmt would spread over nine.
    #[rustfmt::skip]
    let rows: [(&str, Names, Names, DeferredToolDelivery, Permission, bool, Names); 9] = [
        ("loads unasked", &[], &[], Appended, read, false, &[]),
        ("loads unasked by a search", &[LOAD], &[], Referenced, read, false, &[]),
        ("loads what is raised within its level", &[], &[LOAD], Appended, workspace, false, &[]),
        ("holds nothing that loads", &[LOAD, SEARCH], &[], Appended, read, true, EVERY),
        ("holds a search that only finds", &[LOAD], &[], Appended, read, false, EVERY),
        ("asks nobody and may not load", &[], &[LOAD, SEARCH], Referenced, read, false, EVERY),
        // `WIDE`, and each tool raised, would itself be asked about.
        ("loads by asking", &[], &[LOAD], Appended, read, true, &[LATE, READ, META, SEARCH]),
        ("asks for the late one", &[], &[LOAD, LATE], Appended, read, true, &[READ, META, SEARCH]),
        ("is asked about every call", &[], &[], Appended, none, true, &[]),
    ];
    for (agent, disabled, raised, wire, level, approvals, denied) in rows {
        let registry = ToolRegistry::new_with_filter(BuiltinToolFilter::from_config(
            None,
            disabled.iter().map(|name| (*name).to_string()).collect(),
            raised
                .iter()
                .map(|name| ((*name).to_string(), Permission::Unrestricted))
                .collect(),
        ));
        registry.register_search_tool_for_test();
        registry.register_load_tool_for_test();
        registry.replace_server_tools(
            "kv",
            vec![
                Arc::new(ServerTool(ACTIVE, Permission::Read)),
                Arc::new(ServerTool(READ, Permission::Read)),
                Arc::new(ServerTool(WIDE, Permission::Workspace)),
            ],
            &[READ.to_string(), WIDE.to_string()],
        );
        registry.publish_profile(&crate::subagent::testing::binding_on(Arc::new(
            meka_provider::mock::MockProvider::from_rounds(Vec::new()).delivering(wire),
        )));
        let listed = ToolScope::default().allowing(
            None::<Vec<String>>,
            Some(["file_read", ACTIVE, READ, WIDE, LATE, META].map(str::to_string)),
        );

        let given = registry
            .handle()
            .scope_to_give(&listed, level, approvals)
            .expect("the registry is there");

        assert_eq!(given.denied_tool_list(), denied, "an agent that {agent}");
        assert_eq!(given.allowed_tool_list(), listed.allowed_tool_list());
    }
}
