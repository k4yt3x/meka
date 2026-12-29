/// The store moves exactly one name out of the spawn terms when a profile is renamed, under
/// the key it names; this is the spec whose serialization that key has to match.
#[test]
fn the_spec_records_its_profile_under_the_key_the_store_renames() {
    let spec = SubagentSpec {
        profile: Some("work".to_string()),
        ..spec_for_test(Permission::Read)
    };
    let document = serde_json::to_value(&spec).expect("serialize");
    assert_eq!(
        document[meka_store::Store::SUBAGENT_SPEC_PROFILE_KEY_FOR_TEST],
        "work"
    );
}

use meka_store::Store;
use tokio_util::sync::CancellationToken;

use super::{
    testing::{spec_for_test, store_for_test},
    *,
};

#[test]
fn compose_subagent_task_combinations() {
    use meka_base::conversation::{ContentBlock, InvocationKind};
    let invocation = |directive: &str, text: &str| ContentBlock::Invocation {
        kind: InvocationKind::Skill,
        name: "news".to_string(),
        directive: directive.to_string(),
        text: text.to_string(),
    };
    assert_eq!(
        compose_subagent_task(
            Some("focus on UK news"),
            Some(("news", "skill body".to_string()))
        ),
        Some(invocation(
            "focus on UK news",
            "focus on UK news\n\nskill body"
        )),
        "parent directive must come first, skill body second",
    );
    assert_eq!(
        compose_subagent_task(Some("just a prompt"), None),
        Some(ContentBlock::Text {
            text: "just a prompt".to_string(),
            provider_fields: None,
        }),
    );
    assert_eq!(
        compose_subagent_task(None, Some(("news", "skill body".to_string()))),
        Some(invocation("", "skill body")),
    );
    assert_eq!(compose_subagent_task(None, None), None);
}

#[test]
fn resolve_subagent_permission_inherits_when_absent() {
    assert_eq!(
        resolve_subagent_permission(None, Permission::Unrestricted).expect("inherited"),
        Permission::Unrestricted
    );
    assert_eq!(
        resolve_subagent_permission(None, Permission::Read).expect("inherited"),
        Permission::Read
    );
}

/// `agent_followup` resolves a stored grant with the meet, not the spawn clamp.
///
/// Replaying a recorded grant narrows it to the parent's current level and never widens it.
#[test]
fn a_followup_resolves_a_stored_grant_without_widening_it() {
    let spec = SubagentSpec {
        permission: Permission::Workspace,
        enabled_permissions: Vec::new(),
        denied_servers: Vec::new(),
        denied_tools: Vec::new(),
        allowed_servers: None,
        allowed_tools: None,
        memory: MemoryAccess::None,
        instructions: InstructionAccess::None,
        inherited_scratchpad: Vec::new(),
        remaining_depth: 2,
        absolute_depth: 1,
        working_directory: None,
        additional_workspace_directories: Vec::new(),
        additional_readable_directories: Vec::new(),
        network: meka_base::config::Network::Host,
        profile: None,
    };

    assert_eq!(
        spec.effective_permission(Permission::Unrestricted),
        Permission::Workspace,
        "a parent that still holds the recorded level replays it unchanged"
    );
    assert_eq!(
        spec.effective_permission(Permission::Read),
        Permission::Read,
        "and a parent that has dropped below it narrows the worker with it"
    );
}

/// A spec carrying a list never resolves above `workspace`, whatever level it claims:
/// `agent_spawn` refuses the pair, but `meka session import` writes a spec verbatim, and a
/// list on a worker that is confined by nothing would confine nothing.
#[test]
fn a_spec_with_a_list_never_resolves_above_workspace() {
    let spec = SubagentSpec {
        permission: Permission::Unrestricted,
        working_directory: Some(PathBuf::from("/work/sub")),
        additional_workspace_directories: vec![PathBuf::from("/work/out")],
        ..spec_for_test(Permission::Unrestricted)
    };
    assert_eq!(
        spec.effective_permission(Permission::Unrestricted),
        Permission::Workspace
    );
    assert_eq!(
        spec.effective_permission(Permission::Read),
        Permission::Read,
        "and the parent's ceiling still applies beneath the cap"
    );
}

/// The bound holds at the depth where nothing downstream re-clamps it.
///
/// At depth 1 a miss is invisible: `SharedPermission::get` re-clamps against the parent. At
/// depth 2 it is not, because `with_ceiling` flattens a grandchild's ceiling to the *root*
/// cell on the stated precondition that the spawn-time clamp already folded the intermediate
/// level in. A `read` child under an `unrestricted` root must therefore not be able to spawn
/// a `workspace` grandchild.
///
/// **What this does not cover**, and the honest limit of the guarantee: the root cell here
/// never moves. `with_ceiling`'s precondition is taken once, at spawn, so cycling the root
/// `unrestricted -> read -> unrestricted` between two spawns leaves a grandchild bound to a
/// root that has changed shape underneath it. Nothing exceeds the root, which is the human's
/// own level, so the headline invariant holds and the next `agent_followup` re-clamps it, but
/// the direct-parent bound does not hold across that sequence, and no test asserts it does.
#[test]
fn a_grandchild_cannot_escape_an_intermediate_parent() {
    assert!(
        resolve_subagent_permission(Some(Permission::Workspace), Permission::Read).is_err(),
        "a `workspace` request under a `read` parent is refused at the door"
    );

    // The full chain, through the handles production actually builds.
    fn spec_at(permission: Permission, parent_enabled: EnabledPermissions) -> SubagentSpec {
        SubagentSpec {
            permission,
            enabled_permissions: clamp_enabled_permissions(parent_enabled, permission)
                .iter()
                .collect(),
            denied_servers: Vec::new(),
            denied_tools: Vec::new(),
            allowed_servers: None,
            allowed_tools: None,
            memory: MemoryAccess::None,
            instructions: InstructionAccess::None,
            inherited_scratchpad: Vec::new(),
            remaining_depth: 2,
            absolute_depth: 1,
            working_directory: None,
            additional_workspace_directories: Vec::new(),
            additional_readable_directories: Vec::new(),
            network: meka_base::config::Network::Host,
            profile: None,
        }
    }

    let root = SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL);
    let child_spec = spec_at(
        resolve_subagent_permission(Some(Permission::Read), root.get()).expect("within"),
        root.enabled(),
    );
    let child = child_spec.shared_permission_bounded(&root);
    assert_eq!(
        child.get(),
        Permission::Read,
        "child holds what it asked for"
    );

    let grandchild_spec = spec_at(
        resolve_subagent_permission(Some(Permission::Read), child.get()).expect("within"),
        child.enabled(),
    );
    let grandchild = grandchild_spec.shared_permission_bounded(&child);
    assert_eq!(
        grandchild.get(),
        Permission::Read,
        "a grandchild holds what it asked for under a `read` parent, however the ceiling \
             cell is flattened"
    );
    assert!(
        !grandchild.enabled().is_enabled(Permission::Workspace),
        "nor may `workspace` remain switchable in its enabled set"
    );
}

/// A level above the parent's is refused with the parent's own level as the remedy, never
/// clamped: a sub-agent can never be escalated above its parent, and a worker at a level the
/// call did not ask for is one whose scope the parent misreads. A lower level is granted as
/// asked.
#[test]
fn resolve_subagent_permission_refuses_above_the_parent_and_grants_within() {
    for requested in [Permission::Unrestricted, Permission::Workspace] {
        let refusal = resolve_subagent_permission(Some(requested), Permission::Read)
            .expect_err("above the parent")
            .to_string();
        assert!(
            refusal.contains(&format!(
                "`permission: \"{requested}\"` is above your own level"
            )) && refusal.contains("name `read` or lower"),
            "{refusal}"
        );
    }
    for requested in [Permission::Read, Permission::None] {
        assert_eq!(
            resolve_subagent_permission(Some(requested), Permission::Unrestricted)
                .expect("within the parent"),
            requested
        );
    }
}

#[test]
fn parse_subagent_permission_rejects_invalid() {
    assert!(parse_subagent_permission(Some("admin")).is_err());
    assert_eq!(parse_subagent_permission(None).unwrap(), None);
    assert_eq!(
        parse_subagent_permission(Some("read")).unwrap(),
        Some(Permission::Read)
    );
}

/// A list of names drops a blank entry, trims the rest, refuses an entry that is not a name,
/// and takes a bare string as the one name it gives: read as nothing, `deny_tools:
/// "file_write"` would spawn an unrestricted worker in place of the restricted one asked for.
#[test]
fn a_name_list_takes_names_and_refuses_what_is_not_one() {
    let input = serde_json::json!({
        "deny_servers": ["notion", "  ", "  linear  "],
        "deny_tools": ["file_write", 7],
        "bare": "notion",
    });
    assert_eq!(
        name_list(&input, "deny_servers").expect("a list"),
        Some(vec!["notion".to_string(), "linear".to_string()]),
    );
    let error = name_list(&input, "deny_tools").expect_err("a number is not a name");
    assert!(error.to_string().contains("deny_tools"), "{error}");
    assert_eq!(name_list(&input, "absent").expect("absent is fine"), None);
    assert_eq!(
        name_list(&input, "bare").expect("one name"),
        Some(vec!["notion".to_string()])
    );
}

#[test]
fn clamp_enabled_permissions_drops_higher_levels() {
    let clamped = clamp_enabled_permissions(EnabledPermissions::ALL, Permission::Read);
    assert!(clamped.is_enabled(Permission::None));
    assert!(clamped.is_enabled(Permission::Read));
    assert!(!clamped.is_enabled(Permission::Workspace));
    assert!(!clamped.is_enabled(Permission::Unrestricted));
}

#[test]
fn clamp_enabled_permissions_falls_back_to_singleton() {
    // Parent enabled only Write; clamping to Read leaves an empty intersection, so we fall back
    // to a singleton set of the ceiling itself rather than an invalid empty set.
    let only_write = EnabledPermissions::from_levels([Permission::Unrestricted]).unwrap();
    let clamped = clamp_enabled_permissions(only_write, Permission::Read);
    assert!(clamped.is_enabled(Permission::Read));
    assert!(!clamped.is_enabled(Permission::Unrestricted));
}

#[test]
fn child_spawn_depth_natural_decrement() {
    let (remaining, absolute, allow) = child_spawn_depth(3, 0, None);
    assert_eq!(remaining, 2);
    assert_eq!(absolute, 1);
    assert!(allow);
}

#[test]
fn child_spawn_depth_leaf_when_budget_exhausted() {
    // remaining_depth = 1 is "root spawns, sub-agents cannot": the child gets 0 and is not
    // granted a nested agent_spawn.
    let (remaining, _absolute, allow) = child_spawn_depth(1, 0, None);
    assert_eq!(remaining, 0);
    assert!(!allow);
}

/// `max_depth` narrows the child's budget and can never widen it. `[subagents].max_depth` is
/// documented as a ceiling, so a model asking for more than the operator allowed gets the
/// operator's answer.
#[test]
fn child_spawn_depth_override_only_narrows() {
    // Asking for more than is left yields what is left, not what was asked for.
    let (remaining, _absolute, allow) = child_spawn_depth(3, 0, Some(9));
    assert_eq!(remaining, 2);
    assert!(allow);

    // At the documented `max_depth = 1`, no override can grant a grandchild.
    let (remaining, _absolute, allow) = child_spawn_depth(1, 0, Some(5));
    assert_eq!(remaining, 0);
    assert!(!allow, "max_depth = 1 must forbid nesting");

    // Asking for less than is left is honored: the agent may still restrict itself.
    let (remaining, _absolute, _allow) = child_spawn_depth(5, 0, Some(1));
    assert_eq!(remaining, 1);

    // max_depth = 0 explicitly forbids the sub-agent from spawning further.
    let (_remaining, _absolute, allow_zero) = child_spawn_depth(3, 0, Some(0));
    assert!(!allow_zero);
}

#[test]
fn child_spawn_depth_absolute_cap_forces_leaf() {
    // Even with a large soft budget, the monotonic absolute counter stops recursion at the cap.
    let (_remaining, absolute, allow) =
        child_spawn_depth(100, SUBAGENT_ABSOLUTE_MAX_DEPTH - 1, Some(100));
    assert_eq!(absolute, SUBAGENT_ABSOLUTE_MAX_DEPTH);
    assert!(!allow);
}

// (Permission gating and "Unknown tool" fold-into-ToolOutput semantics belong to the shared
// `Agent::run_turn` tool-dispatch path, covered by the `crates/meka-agent/src/agent.rs` and
// `crates/meka-tools/src/tools.rs` suites.)

#[tokio::test]
async fn subagent_registry_has_an_independent_checklist() {
    use meka_base::{
        config::BuiltinToolFilter,
        sandbox::{BackendProbe, SandboxCapability},
    };

    let parent_list = meka_base::checklist::SharedChecklist::default();
    let sub_list = meka_base::checklist::SharedChecklist::default();

    let sub_registry = ToolRegistry::build_for_subagent(
        &crate::session::SessionMaterials {
            providers: std::sync::Arc::new(meka_provider::ProviderRegistry::for_test(
                Store::for_test().await.token_store(),
                &["test-profile"],
            )),
            core: crate::session::CoreMaterials {
                web_client: meka_base::config::WebClientConfig::default(),
                sandbox_enabled: true,
                sandbox_capability: SandboxCapability::Unavailable,
                sandbox_backend: meka_base::config::SandboxBackend::Landlock,
                backend_probe: BackendProbe::Missing {
                    reason: "test fixture".to_string(),
                },
                builtin_filter: BuiltinToolFilter::default(),
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: Default::default(),
                directories: meka_base::paths::Directories::new(None, None),
            },
            skills: meka_base::skills::SkillCache::for_root(None),
            memories: meka_store::memory::MemoryStore::detached(),
            ..crate::session::SessionMaterials::for_test(store_for_test().await)
        },
        &crate::session::SessionCells {
            session_id: crate::session::SharedSessionId::default(),
            project: Default::default(),
            checklist: sub_list.clone(),
            ..crate::session::SessionCells::for_test(
                SharedPermission::new(
                    Permission::Read,
                    meka_base::permission::EnabledPermissions::ALL,
                ),
                meka_base::workspace::cwd_for_test(),
                meka_base::workspace::roots_for_test(),
            )
        },
        crate::registry::RegistryScope {
            tool_scope: ToolScope::default(),
            memory_access: MemoryAccess::Write,
            parent_session_id: None,
            inherited_scratchpad_names: Vec::new(),
            context_ceiling_percent: 80,
            auto_compact: false,
        },
    )
    .expect("subagent registry should build");

    let add = sub_registry
        .get("checklist_add")
        .expect("subagent should have checklist_add");
    add.execute(
        serde_json::json!({ "items": ["sub task"] }),
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("the add should succeed");

    assert_eq!(sub_list.get().items.len(), 1);
    assert!(
        parent_list.get().items.is_empty(),
        "parent list must remain untouched"
    );
}

/// Both registry meta-tools reach a worker through the door the root uses, so a worker can
/// find and load the deferred tools its parent's servers gave it.
#[tokio::test]
async fn a_worker_registry_carries_tool_search() {
    use meka_base::{
        config::BuiltinToolFilter,
        sandbox::{BackendProbe, SandboxCapability},
    };

    let sub_registry = ToolRegistry::build_for_subagent(
        &crate::session::SessionMaterials {
            providers: std::sync::Arc::new(meka_provider::ProviderRegistry::for_test(
                Store::for_test().await.token_store(),
                &["test-profile"],
            )),
            core: crate::session::CoreMaterials {
                web_client: meka_base::config::WebClientConfig::default(),
                sandbox_enabled: true,
                sandbox_capability: SandboxCapability::Unavailable,
                sandbox_backend: meka_base::config::SandboxBackend::Landlock,
                backend_probe: BackendProbe::Missing {
                    reason: "test fixture".to_string(),
                },
                builtin_filter: BuiltinToolFilter::default(),
                write_locks: meka_base::workspace::WriteLocks::default(),
                running_subagents: Default::default(),
                directories: meka_base::paths::Directories::new(None, None),
            },
            skills: meka_base::skills::SkillCache::for_root(None),
            memories: meka_store::memory::MemoryStore::detached(),
            ..crate::session::SessionMaterials::for_test(store_for_test().await)
        },
        &crate::session::SessionCells::for_test(
            SharedPermission::new(
                Permission::Read,
                meka_base::permission::EnabledPermissions::ALL,
            ),
            meka_base::workspace::cwd_for_test(),
            meka_base::workspace::roots_for_test(),
        ),
        crate::registry::RegistryScope {
            tool_scope: ToolScope::default(),
            memory_access: MemoryAccess::Write,
            parent_session_id: None,
            inherited_scratchpad_names: Vec::new(),
            context_ceiling_percent: 80,
            auto_compact: false,
        },
    )
    .expect("subagent registry should build");

    // The discovery tools ride only while something is deferred, for a worker as for the root.
    sub_registry.register_deferred_fixture("fixture_alpha");
    let active: Vec<String> = sub_registry
        .definitions_active_with_loaded(&[])
        .into_iter()
        .map(|definition| definition.name)
        .collect();
    assert!(
        active.iter().any(|name| name == "tool_search"),
        "{active:?}"
    );
    assert!(active.iter().any(|name| name == "tool_load"), "{active:?}");
}

#[test]
fn subagent_spec_round_trips_through_json() {
    let spec = spec_for_test(Permission::Read);
    let encoded = serde_json::to_string(&spec).expect("encode");
    let decoded: SubagentSpec = serde_json::from_str(&encoded).expect("decode");
    assert_eq!(spec, decoded);
    // The two enums persist as the lowercase words config uses, so a stored spec is readable.
    assert!(encoded.contains("\"permission\":\"read\""), "{encoded}");
    assert!(encoded.contains("\"memory\":\"none\""), "{encoded}");
}

/// A spec is read only whole: every term its writer writes is required, so a spec that lost
/// one, by hand or in an archive, is a decode error `agent_followup` refuses, never a term filled
/// in for a worker its spawn call did not describe. The spec the ledger's own tests start from is
/// such a spec, and the migration module gives it every term before any reader sees it.
#[test]
fn a_spec_missing_a_term_its_writer_writes_is_refused() {
    let written = serde_json::to_value(spec_for_test(Permission::Read)).expect("encode");
    let terms = [
        "enabled_permissions",
        "denied_servers",
        "denied_tools",
        "allowed_servers",
        "allowed_tools",
        "memory",
        "instructions",
        "inherited_scratchpad",
        "remaining_depth",
        "absolute_depth",
        "network",
    ];
    let mut read = Vec::new();
    for term in terms {
        let mut lacking = written.clone();
        lacking
            .as_object_mut()
            .expect("a spec is an object")
            .remove(term)
            .unwrap_or_else(|| panic!("the writer writes `{term}`: {written}"));
        if serde_json::from_value::<SubagentSpec>(lacking).is_ok() {
            read.push(term);
        }
    }
    assert!(
        read.is_empty(),
        "a spec lacking {read:?} is read rather than refused"
    );
    let older = r#"{"permission":"read","denied_tools":["file_write"],"network":"host","allowed_servers":null,"allowed_tools":null}"#;
    assert!(serde_json::from_str::<SubagentSpec>(older).is_err());
}

/// A spec is read only in the shape this build writes it, its scope and its profile present or
/// left out.
#[test]
fn every_key_a_spec_writes_is_required() {
    let bare = spec_for_test(Permission::Read);
    let scoped = SubagentSpec {
        working_directory: Some(PathBuf::from("/w")),
        additional_workspace_directories: vec![PathBuf::from("/w/x")],
        additional_readable_directories: vec![PathBuf::from("/r")],
        allowed_servers: Some(vec!["s".to_string()]),
        allowed_tools: Some(vec!["file_read".to_string()]),
        profile: Some("work".to_string()),
        ..spec_for_test(Permission::Workspace)
    };
    for spec in [bare, scoped] {
        assert_eq!(
            meka_base::conversation::testing::keys_a_decode_fills_in(&spec),
            Vec::<String>::new()
        );
    }
}

/// `permission` is the one field with no default: a spec that lost it cannot be second-guessed,
/// so the decode fails and `agent_followup` refuses the worker outright.
#[test]
fn subagent_spec_without_a_permission_refuses_to_decode() {
    assert!(serde_json::from_str::<SubagentSpec>(r#"{"memory":"write"}"#).is_err());
}

/// The core follow-up invariant: the worker is rebuilt at the level its spawn call chose. A
/// parent that has since moved to `unrestricted` does not drag the worker up with it.
#[test]
fn spec_permission_survives_a_parent_that_has_since_escalated() {
    let spec = spec_for_test(Permission::Read);
    let rebuilt = spec.shared_permission(Permission::Unrestricted);
    assert_eq!(rebuilt.get(), Permission::Read);
    assert!(!rebuilt.enabled().is_enabled(Permission::Unrestricted));
    assert!(!rebuilt.enabled().is_enabled(Permission::Workspace));
}

/// And the other direction, which matters more: a worker spawned at `unrestricted` must drop to
/// `read` when the user switches the session down. Otherwise pressing Shift+Tab would stop
/// the agent writing while leaving every worker it already has free to write on its behalf.
#[test]
fn spec_permission_follows_a_parent_that_has_since_been_restricted() {
    let spec = SubagentSpec {
        enabled_permissions: vec![Permission::Read, Permission::Unrestricted],
        ..spec_for_test(Permission::Unrestricted)
    };
    let rebuilt = spec.shared_permission(Permission::Read);
    assert_eq!(rebuilt.get(), Permission::Read);
    assert!(
        !rebuilt.enabled().is_enabled(Permission::Unrestricted),
        "the downgrade has to reach the enabled set too, or a switch path could climb back"
    );
    // None is a floor like any other.
    assert_eq!(
        spec.shared_permission(Permission::None).get(),
        Permission::None
    );
    // Unrestricted parent: the spec's own level still governs.
    assert_eq!(
        spec.shared_permission(Permission::Unrestricted).get(),
        Permission::Unrestricted
    );
}

/// The clamp above happens once, at build time. This is the other half: a worker already
/// running when the user presses Shift+Tab has to see the new level on its next tool call, not
/// finish at the level it started with. A `shared_permission` minted from a snapshot
/// would let a downgrade reach the parent's next call and nothing else, while `permissions.md`
/// presents cycling the parent as the way to restrict sub-agents.
#[test]
fn a_running_sub_agent_sees_a_parent_downgrade() {
    let parent = SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL);
    let spec = SubagentSpec {
        enabled_permissions: vec![Permission::Read, Permission::Unrestricted],
        ..spec_for_test(Permission::Unrestricted)
    };

    let worker = spec.shared_permission_bounded(&parent);
    assert_eq!(
        worker.get(),
        Permission::Unrestricted,
        "spawned under a write parent"
    );

    // The user cycles the session down mid-run.
    parent.set_unchecked(Permission::None);
    assert_eq!(
        worker.get(),
        Permission::None,
        "the worker must not outlive the authority it was granted under"
    );

    // And back up: the rule is min(own grant, what the human currently permits), read in both
    // directions. The worker never exceeds its own grant either way.
    parent.set_unchecked(Permission::Unrestricted);
    assert_eq!(worker.get(), Permission::Unrestricted);
}

/// A worker granted less than its parent keeps its own lower level when the parent is raised:
/// the ceiling bounds from above and never lifts.
#[test]
fn a_parent_raise_does_not_lift_a_worker_above_its_own_grant() {
    let parent = SharedPermission::new(Permission::Read, EnabledPermissions::ALL);
    let spec = spec_for_test(Permission::Read);

    let worker = spec.shared_permission_bounded(&parent);
    parent.set_unchecked(Permission::Unrestricted);

    assert_eq!(
        worker.get(),
        Permission::Read,
        "the spec's own grant is still the worker's ceiling"
    );
}

/// A spec whose enabled set is empty or unparseable must not fall back to "everything". The
/// safe floor is the recorded level alone.
#[test]
fn spec_permission_falls_back_narrow_not_wide() {
    let spec = SubagentSpec {
        enabled_permissions: Vec::new(),
        ..spec_for_test(Permission::Read)
    };
    let rebuilt = spec.shared_permission(Permission::Unrestricted);
    assert_eq!(rebuilt.get(), Permission::Read);
    assert!(rebuilt.enabled().is_enabled(Permission::Read));
    assert!(!rebuilt.enabled().is_enabled(Permission::Unrestricted));
}

#[test]
fn spec_denials_reconstruct_both_lists() {
    let tool_scope = spec_for_test(Permission::Read).tool_scope();
    assert!(!tool_scope.admits_server("mekabridge"));
    assert!(!tool_scope.admits_tool("mcp__mekabridge__send_message"));
    assert!(!tool_scope.admits_tool("file_write"));
    assert!(tool_scope.admits_tool("file_read"));
    let allowed = SubagentSpec {
        allowed_servers: Some(vec!["notion".to_string()]),
        allowed_tools: Some(vec!["file_read".to_string()]),
        ..spec_for_test(Permission::Read)
    }
    .tool_scope();
    assert!(allowed.admits_tool("file_read") && !allowed.admits_tool("file_find"));
    assert!(allowed.admits_server("notion") && !allowed.admits_server("linear"));
}

/// A worker whose turn failed still names itself, so the parent can follow up on the work it
/// kept, one cut at its output limit says so ahead of its words, and one its provider declined
/// says why in the provider's words.
#[test]
fn a_worker_s_report_names_it_however_its_turn_ended() {
    let id = Uuid::new_v4();
    let failed = worker_report(
        id,
        "Permission: read",
        ChildEnding {
            outcome: Err(MekaError::Provider(
                "provider temporarily unavailable".to_string(),
            )),
            last_text: None,
        },
        false,
    )
    .expect("a failure is the parent's to read");
    assert!(failed.is_error);
    let text = failed.text_content();
    assert!(text.starts_with(&format!("Agent: {id}\n")), "{text}");
    assert!(
        text.ends_with(
            "\nTool error: its turn failed: provider error: provider temporarily unavailable"
        ),
        "{text}"
    );

    let cut = worker_report(
        id,
        "Permission: read",
        ChildEnding {
            outcome: Ok(ChildStop {
                reason: meka_base::conversation::StopReason::MaxTokens,
                explanation: None,
            }),
            last_text: Some("half a report".to_string()),
        },
        false,
    )
    .expect("report");
    let text = cut.text_content();
    assert!(text.contains("output limit"), "{text}");
    assert!(text.ends_with("half a report"), "{text}");

    let refused = worker_report(
        id,
        "Permission: read",
        ChildEnding {
            outcome: Ok(ChildStop {
                reason: meka_base::conversation::StopReason::Refusal,
                explanation: Some("Safeguards flagged this message.".to_string()),
            }),
            last_text: None,
        },
        false,
    )
    .expect("report");
    let text = refused.text_content();
    assert!(
        text.ends_with(
            "\nIt refused the task.\nIts provider said: Safeguards flagged this \
             message.\n(sub-agent produced no final text)"
        ),
        "{text}"
    );

    assert!(matches!(
        worker_report(
            id,
            "",
            ChildEnding {
                outcome: Err(MekaError::Interrupted),
                last_text: None,
            },
            false
        ),
        Err(MekaError::Interrupted)
    ));
}

/// A report redirected to a scratchpad is the report alone, with no `Agent:` header: the redirect
/// stores the whole result text, so a header would be written into the entry another worker is
/// later handed, and the model, which sees only a reference, would not read the id anyway.
///
/// Not redirected, the id leads, which is how a parent reaches the worker again.
#[test]
fn a_redirected_report_carries_no_agent_header() {
    let id = Uuid::new_v4();
    let ending = || ChildEnding {
        outcome: Ok(ChildStop {
            reason: meka_base::conversation::StopReason::EndTurn,
            explanation: None,
        }),
        last_text: Some("the findings".to_string()),
    };
    let redirected = worker_report(id, "Permission: read", ending(), true)
        .expect("report")
        .text_content();
    assert_eq!(
        redirected, "the findings",
        "a redirected result is the report alone"
    );

    let inline = worker_report(id, "Permission: read", ending(), false)
        .expect("report")
        .text_content();
    assert!(inline.starts_with(&format!("Agent: {id}\n")), "{inline}");
    assert!(inline.ends_with("the findings"), "{inline}");
}

/// Config denials narrow a recorded grant on every axis, not just the ones a test happened to
/// look at.
///
/// Asserted against the combined spec directly. The call site deliberately leaves the stored
/// spec alone so a later loosening restores the original terms, which means the only thing
/// observable there is that the recording did not change, true whether or not the narrowing
/// ran.
#[test]
fn a_followup_narrows_a_recorded_grant_by_config_on_every_axis() {
    let spec = SubagentSpec {
        permission: Permission::Read,
        enabled_permissions: vec![Permission::Read],
        denied_servers: Vec::new(),
        denied_tools: Vec::new(),
        allowed_servers: None,
        allowed_tools: None,
        memory: MemoryAccess::Write,
        instructions: InstructionAccess::None,
        inherited_scratchpad: Vec::new(),
        remaining_depth: 0,
        absolute_depth: 1,
        working_directory: None,
        additional_workspace_directories: Vec::new(),
        additional_readable_directories: Vec::new(),
        network: meka_base::config::Network::Host,
        profile: None,
    };
    let config = ToolScope::new(vec!["mekabridge".to_string()], vec![
        "web_search".to_string(),
    ]);

    // A parent that can load, so what narrows here is the configuration alone.
    let parent = ToolRegistry::new();
    parent.register_load_tool_for_test();
    let (combined, _) = combined_for_followup(
        spec.clone(),
        &config,
        &parent.handle(),
        Permission::Read,
        false,
        MemoryAccess::None,
    )
    .expect("the registry is there");

    assert!(
        combined.denied_servers.contains(&"mekabridge".to_string()),
        "a server denied since the spawn must reach the worker: {:?}",
        combined.denied_servers
    );
    assert!(
        combined.denied_tools.contains(&"web_search".to_string()),
        "and so must a tool: {:?}",
        combined.denied_tools
    );
    assert_eq!(
        combined.memory,
        MemoryAccess::None,
        "memory narrows to the lesser of the grant and config"
    );
    // Never the other direction: config cannot hand back what the spawn call withheld.
    assert_eq!(combined.permission, Permission::Read);
    assert_eq!(
        combined_for_followup(
            spec,
            &ToolScope::default(),
            &parent.handle(),
            Permission::Read,
            false,
            MemoryAccess::Write
        )
        .expect("the registry is there")
        .0
        .memory,
        MemoryAccess::Write,
        "an empty config leaves the recorded grant exactly as it was"
    );
}

/// A spec claiming `Write` cannot produce a worker that can write. `parse_grant` refuses it at
/// the `agent_spawn` boundary, but a spec is persisted JSON and `meka session import` writes it
/// verbatim from a user-supplied archive, so the guarantee is enforced where it is consumed.
#[test]
fn a_spec_claiming_write_is_capped_at_read() {
    let forged = SubagentSpec {
        memory: MemoryAccess::Write,
        ..spec_for_test(Permission::Unrestricted)
    };
    assert_eq!(forged.granted_memory(), MemoryAccess::Read);
    // And the honest values pass through untouched.
    assert_eq!(
        SubagentSpec {
            memory: MemoryAccess::Read,
            ..spec_for_test(Permission::Read)
        }
        .granted_memory(),
        MemoryAccess::Read
    );
    assert_eq!(
        spec_for_test(Permission::Read).granted_memory(),
        MemoryAccess::None
    );
}

/// The listing reproduces the registration rule, so the rule has to answer for both halves of
/// "all four or none" and leave the per-name case to its caller.
#[test]
fn the_agent_family_needs_a_depth_budget_and_an_admitted_agent_spawn() {
    let filter = |disabled: Vec<String>| {
        BuiltinToolFilter::from_config(None, disabled, std::collections::HashMap::new())
    };
    assert!(agent_tools_registered(&BuiltinToolFilter::default(), 1));
    // The documented way to turn delegation off entirely.
    assert!(!agent_tools_registered(&BuiltinToolFilter::default(), 0));
    assert!(!agent_tools_registered(
        &filter(vec!["agent_spawn".to_string()]),
        3
    ));
    // Denying a lifecycle tool alone removes that one and leaves the family, so the predicate
    // has to say yes here and let the caller filter the name.
    assert!(agent_tools_registered(
        &filter(vec!["agent_list".to_string()]),
        3
    ));
    // An exhaustive `allowed_tools` that omits `agent_spawn` takes the family with it.
    assert!(!agent_tools_registered(
        &BuiltinToolFilter::from_config(
            Some(vec!["file_read".to_string()]),
            Vec::new(),
            std::collections::HashMap::new(),
        ),
        3
    ));
}

/// The three id-taking tools resolve one way: the full id, or a prefix no other sub-agent of
/// this session shares, folded for case like every other id Meka resolves.
#[test]
fn a_sub_agent_id_resolves_in_full_or_by_a_prefix_unique_among_the_children() {
    let parent = Uuid::from_u128(0x1);
    let first = Uuid::from_u128(0xaaaaaaaa_0000_4000_8000_000000000001);
    let second = Uuid::from_u128(0xaaaabbbb_0000_4000_8000_000000000002);
    let children = || {
        vec![
            meka_store::SessionMetaRow::child_for_test(first, parent),
            meka_store::SessionMetaRow::child_for_test(second, parent),
        ]
    };

    let resolved = |wanted: &str| match_child(children(), wanted, "agent_steer");
    assert_eq!(resolved(&first.to_string()).expect("full id").id, first);
    assert_eq!(
        resolved(&first.to_string().to_uppercase())
            .expect("uppercase full id")
            .id,
        first
    );
    assert_eq!(resolved("aaaaa").expect("unique prefix").id, first);
    assert_eq!(resolved("AAAAB").expect("uppercase prefix").id, second);

    let ambiguous = resolved("aaaa").expect_err("a shared prefix names two");
    let text = ambiguous.to_string();
    assert!(text.contains("2 of this session's sub-agents"), "{text}");
    assert!(
        text.contains(&first.to_string()) && text.contains(&second.to_string()),
        "both are named so the model can pick: {text}"
    );

    let outsider = Uuid::from_u128(0xcccccccc_0000_4000_8000_000000000003);
    for wanted in ["my-agent", "cccc", &outsider.to_string()] {
        let error = resolved(wanted).expect_err("nothing here is a child");
        assert!(
            error.to_string().contains("belongs to this session"),
            "{error}"
        );
    }
}

/// What `agent_spawn` is registered with: nothing while the choice is closed, and exactly the
/// configured names, in name order, once it is open. Pinned here because the schema test below
/// takes its names as given.
#[tokio::test]
async fn profile_choices_are_the_configured_names_only_while_the_choice_is_open() {
    let store = store_for_test().await;
    let mut materials = crate::session::SessionMaterials::for_test(store.clone());
    materials.providers = Arc::new(meka_provider::ProviderRegistry::for_test(
        store.token_store(),
        &["test-profile", "other"],
    ));
    assert!(
        profile_choices(&materials).is_empty(),
        "closed: the parameter must not exist"
    );
    materials.subagents.agent_chosen_profile = true;
    assert_eq!(
        profile_choices(&materials),
        vec!["other".to_string(), "test-profile".to_string()],
        "open: every configured name, sorted"
    );
}

/// The `profile` parameter exists only while `[subagents].agent_chosen_profile` is on, so a
/// model is never offered a choice the operator closed, and is offered exactly the configured
/// names when it is open.
#[test]
fn the_schema_offers_profile_only_when_the_choice_is_open() {
    let closed = agent_spawn_definition(&[]);
    assert!(
        closed.parameters["properties"].get("profile").is_none(),
        "{closed:?}"
    );
    assert!(
        !closed.description.contains("`profile`"),
        "{}",
        closed.description
    );

    let open = agent_spawn_definition(&["deep".to_string(), "fast".to_string()]);
    assert_eq!(
        open.parameters["properties"]["profile"]["enum"],
        serde_json::json!(["deep", "fast"]),
        "{open:?}"
    );
    assert!(
        open.description.contains("`profile`"),
        "{}",
        open.description
    );
}

/// Two parallel follow-ups on one worker would hydrate the same event log and append to it
/// independently, so the second's view of the conversation is already stale when it starts. The
/// guard refuses rather than interleaving.
#[test]
fn followup_guard_admits_one_holder_at_a_time() {
    let in_flight: InFlightFollowups =
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let agent = Uuid::new_v4();
    let other = Uuid::new_v4();

    let first = FollowupGuard::claim(&in_flight, agent).expect("first claim succeeds");
    assert!(
        FollowupGuard::claim(&in_flight, agent).is_none(),
        "a second follow-up on the same worker must be refused"
    );
    // A different worker is unaffected: the guard is per-agent, not a global lock.
    let sibling = FollowupGuard::claim(&in_flight, other);
    assert!(sibling.is_some());

    // Released on drop, so a turn that errors or is canceled doesn't strand the worker.
    drop(first);
    assert!(FollowupGuard::claim(&in_flight, agent).is_some());
}

/// The schema names the three directory fields and neither `writable_roots` nor
/// `readable_roots`, and each list says it needs the working directory, which is the one rule
/// where a field affects another.
#[test]
fn the_schema_names_the_three_directory_fields() {
    let properties = &agent_spawn_definition(&[]).parameters["properties"];
    for old in ["writable_roots", "readable_roots"] {
        assert!(properties.get(old).is_none(), "{old} must be gone");
    }
    let description = |field: &str| {
        properties[field]["description"]
            .as_str()
            .unwrap_or_else(|| panic!("{field} has a description"))
            .to_string()
    };
    assert!(description("working_directory").contains("Required beside either list"));
    for list in [
        "additional_workspace_directories",
        "additional_readable_directories",
    ] {
        assert!(
            description(list).contains("Needs `working_directory`"),
            "{list}"
        );
        assert!(
            description(list).contains("Relative to your working directory"),
            "{list}"
        );
    }
}

/// A worker's network is an ordering check on the ladder: anything at or below the parent's
/// setting is admitted, anything above it is refused naming what would have been, and any cut
/// beside `unrestricted` is refused since nothing sandboxes the shell there.
#[test]
fn a_worker_s_network_is_admitted_at_or_below_its_parent_s() {
    use meka_base::config::Network;
    let resolve = |requested: Option<&str>, parent, level| {
        resolve_subagent_network(requested, parent, level).map_err(|error| error.to_string())
    };
    // Admitted pairs spelled out, so the test does not borrow the ordering it checks.
    let admitted = |requested, parent| {
        matches!(
            (requested, parent),
            (_, Network::Host)
                | (Network::Remote | Network::None, Network::Remote)
                | (Network::None, Network::None)
        )
    };
    for parent in Network::ALL {
        assert_eq!(resolve(None, parent, Permission::Unrestricted), Ok(parent));
        for requested in Network::ALL {
            let outcome = resolve(Some(requested.name()), parent, Permission::Workspace);
            if admitted(requested, parent) {
                assert_eq!(outcome, Ok(requested), "{requested} under {parent}");
            } else {
                let refusal = outcome.expect_err("wider than the parent");
                assert!(
                    refusal.contains(&format!("is above your own `{parent}`"))
                        && refusal.contains(&format!("name `{parent}`")),
                    "{requested} under {parent}: {refusal}"
                );
            }
        }
    }
    assert!(
        resolve(Some("host"), Network::Remote, Permission::Workspace)
            .expect_err("wider")
            .contains("name `remote` or `none`, or leave it out")
    );
    for requested in ["remote", "none"] {
        let refusal = resolve(Some(requested), Network::Host, Permission::Unrestricted)
            .expect_err("a cut beside `unrestricted`");
        assert!(
            refusal.contains("cannot hold at `unrestricted`"),
            "{refusal}"
        );
    }
    assert_eq!(
        resolve(Some("host"), Network::Host, Permission::Unrestricted),
        Ok(Network::Host)
    );
}

/// The schema offers `network` with its three spellings.
#[test]
fn the_schema_offers_the_network_setting() {
    let property = &agent_spawn_definition(&[]).parameters["properties"]["network"];
    assert_eq!(
        property["enum"],
        serde_json::json!(["host", "none", "remote"])
    );
    assert!(
        property["description"]
            .as_str()
            .expect("description")
            .contains("`allow_servers`")
    );
}

/// What `agent_list` says a worker was asked is text a model wrote, its first prompt or, until that
/// is saved, the label of the task running it: shown on one line, without control characters,
/// and no longer than its column's bound.
#[test]
fn what_agent_list_says_a_worker_was_asked_is_one_clean_bounded_line() {
    let forged = format!("\u{1b}[2Jrun\u{7}\nthis {}", "x".repeat(2000));
    let task = meka_base::task::BackgroundTask {
        id: "7f3a1c22-0000-0000-0000-000000000000".to_string(),
        session_id: uuid::Uuid::nil(),
        tool: "agent_spawn".to_string(),
        label: forged.clone(),
        status: meka_base::task::TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: Some(uuid::Uuid::nil()),
    };
    for (source, asked) in [
        ("the task's label", asked_excerpt(None, Some(&task))),
        (
            "the saved prompt",
            asked_excerpt(Some(&forged), Some(&task)),
        ),
    ] {
        assert!(!asked.chars().any(char::is_control), "{source}: {asked:?}");
        assert!(
            asked.chars().count() <= ASKED_EXCERPT_CHARS + 3,
            "{source}: {} characters",
            asked.chars().count()
        );
        assert!(asked.contains("run"), "{source}: {asked:?}");
    }
}
