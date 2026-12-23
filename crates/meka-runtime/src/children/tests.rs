use std::path::PathBuf;

use meka_base::{
    config::{BuiltinToolFilter, MemoryAccess},
    permission::{EnabledPermissions, Permission, SharedPermission},
    workspace::SharedCwd,
};
use meka_provider::{Provider, mock::text_round};
use meka_store::Store;
use meka_tools::{
    Tool, ToolScope,
    subagent::{
        testing::{
            InFlightFollowups, agent_delete_for_test, agent_followup_for_test, agent_list_for_test,
            agent_steer_for_test, binding_on, claim_followup_for_test, store_for_test,
        },
        worker_binding,
    },
};
use tokio_util::sync::CancellationToken;

use super::*;

/// A published profile wrapping one provider, for a test that does not care about the profile.
fn binding_for_test() -> meka_provider::PublishedProfile {
    binding_on(Arc::new(meka_provider::mock::MockProvider::from_rounds(
        Vec::new(),
    )))
}

/// A parent agent's `ToolBuilderParams` pointing at `store`, with `parent_permission`
/// as the ceiling and no MCP manager attached.
fn params_for_test(
    store: Store,
    parent_session: meka_tools::session::SharedSessionId,
) -> ToolBuilderParams {
    let mut cells = meka_tools::session::SessionCells::new(
        SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        meka_base::workspace::cwd_for_test(),
        meka_base::workspace::roots_for_test(),
        binding_for_test(),
        Arc::new(meka_base::ports::Unattended),
        Arc::new(meka_base::ports::Unattended),
        Arc::new(meka_base::ports::Unattended),
        &meka_base::paths::Directories::new(None, None),
    );
    cells.session_id = parent_session;
    ToolBuilderParams {
        materials: meka_tools::session::SessionMaterials::for_test(store),
        root_session: cells.session_id.clone(),
        cells,
        // A root agent: holds the whole store, and has instructions it could pass on.
        memory_access: MemoryAccess::Write,
        config_scope: ToolScope::default(),
        parent_options: AgentOptions {
            one_shot: false,
            streaming: false,
            sandboxed_shell: false,
            gate_tools: None,
            context_ceiling_percent: 80,
            auto_compact: false,
            compact_checkpoint: false,
            turn_retention: None,
            user_instructions: Some("never inherited by a worker".to_string()),
            user_instructions_count: 1,
            mcp_grace: std::time::Duration::ZERO,
            system_prompt_override: None,
        },
        children: meka_tools::subagent::no_children_for_test(),
    }
}

/// `agent_list` tells its workers apart: a running worker names the task running it and,
/// before its first prompt is saved, what that task asked; `task_list` names the sub-agent a
/// task drives, by the prefix `agent_steer` takes.
#[tokio::test]
async fn the_listings_say_which_task_runs_which_worker() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent session");
    let (worker, _lock) = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a worker");
    let task_id = "7f3a1c22-0000-4000-8000-000000000000";
    store
        .background_store()
        .start_background_task(&meka_base::task::BackgroundTask {
            id: task_id.to_string(),
            session_id: parent_sid,
            tool: "agent_spawn".to_string(),
            label: "count the files".to_string(),
            status: meka_base::task::TaskStatus::Running,
            outcome: None,
            scratchpad_entry: None,
            started_at: chrono::Utc::now(),
            finished_at: None,
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        })
        .await
        .expect("the task");
    store
        .background_store()
        .record_task_subagent(task_id, worker)
        .await
        .expect("the link the dispatcher records once the start step names the worker");
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    let _running = params.materials.core.running_subagents.run(worker);

    let listed = agent_list_for_test(params)
        .execute(
            serde_json::json!({}),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("list")
        .text_content();
    let row = listed
        .lines()
        .find(|line| line.starts_with(&worker.to_string()))
        .unwrap_or_else(|| panic!("a row for the worker: {listed}"));
    let cells: Vec<&str> = row.split_whitespace().collect();
    assert_eq!(cells[1..4], ["running", "7f3a1c22", "0"], "{listed}");
    assert!(row.ends_with("count the files"), "{listed}");

    let tasks = meka_tools::subagent::testing::task_tools_for_test(
        store.clone(),
        meka_tools::session::ToolSite::for_test()
            .with_session_id(meka_tools::session::SharedSessionId::new(Some(parent_sid))),
        meka_tools::background::BackgroundTasks::default(),
    );
    let task_list = tasks
        .iter()
        .find(|tool| tool.definition().name == "task_list")
        .expect("task_list");
    let listed = task_list
        .execute(
            serde_json::json!({}),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("list")
        .text_content();
    let short = worker.to_string()[..meka_base::text::ID_PREFIX].to_string();
    assert!(
        listed.lines().any(|line| {
            let cells: Vec<&str> = line.split_whitespace().collect();
            cells.first() == Some(&"7f3a1c22") && cells.get(3) == Some(&short.as_str())
        }),
        "{listed}"
    );
}

/// Drive a spawn that must be refused and hand back its error. No worker can start under
/// `no_children_for_test`, so a refusal is all a spawn here can answer.
async fn refusal_of_a_spawn(
    params: ToolBuilderParams,
    parent_permission: Permission,
    input: serde_json::Value,
) -> MekaError {
    let registry = ToolRegistry::for_test(Vec::new());
    let spawn = AgentSpawnTool {
        registry: registry.handle(),
        parent_permission: SharedPermission::new(parent_permission, EnabledPermissions::ALL),
        tool_builder_params: params.on_provider(Arc::new(
            meka_provider::mock::MockProvider::from_rounds(vec![text_round("done")]),
        )),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    match spawn
        .execute(
            input,
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
    {
        Ok(output) => panic!("the spawn must be refused; got {}", output.text_content()),
        Err(error) => error,
    }
}

/// `write` is refused rather than clamped to `read`, so a parent asking for it learns that no
/// sub-agent can have it instead of quietly getting something else.
#[tokio::test]
async fn memory_write_is_refused_not_clamped() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );

    let error = refusal_of_a_spawn(
        params,
        Permission::Unrestricted,
        serde_json::json!({ "prompt": "go", "memory": "write" }),
    )
    .await;
    assert!(error.to_string().contains("not available to sub-agents"));
    // A refused spawn leaves nothing behind.
    assert_eq!(
        store
            .load_session_tree(parent_sid)
            .await
            .expect("tree")
            .len(),
        1
    );
}

/// The grant reaches the prompt, and its absence leaves no trace of the section.
#[test]
fn system_prompt_carries_instructions_only_when_granted() {
    let ungranted = crate::children::build_subagent_system_prompt(
        meka_agent::prompt::SystemPromptInputs::for_test(false, None),
        &meka_agent::prompt::AvailableTools::default(),
        &[],
    );
    assert!(!ungranted.contains("Standing instructions"));

    let granted = crate::children::build_subagent_system_prompt(
        meka_agent::prompt::SystemPromptInputs::for_test(
            false,
            Some("Never use pip. Always prefer uv."),
        ),
        &meka_agent::prompt::AvailableTools::default(),
        &[],
    );
    assert!(granted.contains("## Standing instructions"));
    assert!(granted.contains("Never use pip. Always prefer uv."));
    // The worker is told whose rules these are, so persona clauses read as context rather than
    // as an instruction to address the user directly; without a grant there is nothing to say.
    assert!(
        granted.contains("The standing instructions above address the parent's user."),
        "{granted}"
    );
    assert!(
        !ungranted.contains("address the parent's user"),
        "{ungranted}"
    );

    // Whitespace-only instructions are treated as absent, matching the root agent.
    assert!(
        !crate::children::build_subagent_system_prompt(
            meka_agent::prompt::SystemPromptInputs::for_test(false, Some("  \n ")),
            &meka_agent::prompt::AvailableTools::default(),
            &[],
        )
        .contains("Standing instructions")
    );
}

/// Denying `agent_spawn` means "no delegation", so the three tools that only ever act on what
/// it produced go with it. Leaving them behind would give an agent that cannot spawn a worker
/// the ability to drive workers a previous run left in the database.
#[tokio::test]
async fn denying_agent_spawn_takes_the_lifecycle_tools_with_it() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    let spawn = |params: ToolBuilderParams, registry: &ToolRegistry| AgentSpawnTool {
        registry: registry.handle(),
        parent_permission: SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        tool_builder_params: params.on_provider(Arc::new(
            meka_provider::mock::MockProvider::from_rounds(Vec::new()),
        )),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };

    let permitted = ToolRegistry::for_test(Vec::new());
    register_subagent_tools(&permitted, spawn(params.clone(), &permitted)).expect("register");
    for name in [
        "agent_spawn",
        "agent_list",
        "agent_followup",
        "agent_delete",
        "agent_steer",
    ] {
        assert!(permitted.get(name).is_some(), "expected '{name}'");
    }

    let filtered = ToolRegistry::new_with_filter_for_test(BuiltinToolFilter::from_config(
        None,
        vec!["agent_spawn".to_string()],
        std::collections::HashMap::new(),
    ));
    register_subagent_tools(&filtered, spawn(params, &filtered)).expect("register");
    for name in [
        "agent_spawn",
        "agent_list",
        "agent_followup",
        "agent_delete",
        "agent_steer",
    ] {
        assert!(
            filtered.get(name).is_none(),
            "'{name}' must go with agent_spawn"
        );
    }
}

/// Each registered tool has to actually describe itself: `meka tool list` reads the same
/// registration a session does, so a definition that lost its description or its schema would
/// tell the model and the listing nothing while still registering cleanly.
#[tokio::test]
async fn every_agent_tool_describes_itself_and_the_arguments_it_requires() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    let registry = ToolRegistry::for_test(Vec::new());
    register_subagent_tools(&registry, AgentSpawnTool {
        registry: registry.handle(),
        parent_permission: SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        tool_builder_params: params.on_provider(Arc::new(
            meka_provider::mock::MockProvider::from_rounds(Vec::new()),
        )),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    })
    .expect("register");
    for name in [
        "agent_spawn",
        "agent_list",
        "agent_followup",
        "agent_delete",
    ] {
        let definition = registry
            .get(name)
            .unwrap_or_else(|| panic!("'{name}' is registered"))
            .definition();
        let name = &definition.name;
        assert!(name.starts_with("agent_"), "'{name}' is not in the family");
        // A floor rather than an exact length: the point is that a sentence survived, and the
        // shortest of the four runs to several hundred characters.
        assert!(
            definition.description.len() > 40,
            "'{name}' has no usable description"
        );
        assert_eq!(
            definition.parameters["type"], "object",
            "'{name}' must declare an object schema"
        );
        let properties = definition.parameters["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("'{name}' must declare properties"));
        // `agent_list` takes nothing, so an empty set is legal; a required name that no
        // property defines is not, and would reach the model as an unfillable argument.
        for required in definition.parameters["required"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let required = required.as_str().unwrap_or_default();
            assert!(
                properties.contains_key(required),
                "'{name}' requires '{required}' but declares no such property"
            );
        }
    }
}

/// A worker spawned with `background: true` holds its own session lock for as long as it runs
/// and never enters the follow-up guard, so the lock is what has to refuse the delete.
#[tokio::test]
async fn a_delete_is_refused_while_the_worker_is_held() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some(r#"{"permission":"read"}"#.to_string()),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    let delete = agent_delete_for_test(params, InFlightFollowups::default());

    // Stands in for the worker's own running turn, which holds this lock from inside the
    // spawn's task.
    let held = store.lock_session(child).expect("hold the worker");
    let error = delete
        .execute(
            serde_json::json!({ "id": child.to_string() }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a running worker must not be deleted");
    assert!(error.to_string().contains("still running"), "{error}");
    assert!(
        store.session_exists(child).await.expect("exists"),
        "and its row is untouched"
    );

    drop(held);
    delete
        .execute(
            serde_json::json!({ "id": child.to_string() }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("delete succeeds once the worker has finished");
    assert!(!store.session_exists(child).await.expect("exists"));
}

/// A worker at work in a session of the runtime refuses its delete as a sub-agent at work, which
/// reads as the worker still running, as a held lock does.
#[tokio::test]
async fn a_delete_refused_as_a_sub_agent_at_work_says_the_worker_is_still_running() {
    struct AtWork;

    #[async_trait::async_trait]
    impl meka_tools::subagent::ChildSessions for AtWork {
        async fn start(
            &self,
            _parent: &ToolBuilderParams,
            _parent_session: Uuid,
            _terms: meka_tools::subagent::ChildTerms,
            _task: meka_base::conversation::ContentBlock,
            _call: &meka_tools::ToolContext,
        ) -> Result<meka_tools::subagent::StartedChild> {
            Err(MekaError::Leaving)
        }

        async fn follow_up(
            &self,
            _parent: &ToolBuilderParams,
            _parent_session: Uuid,
            _child: Uuid,
            _terms: meka_tools::subagent::ChildTerms,
            _prompt: String,
            _call: &meka_tools::ToolContext,
        ) -> Result<meka_tools::subagent::StartedChild> {
            Err(MekaError::Leaving)
        }

        async fn delete(&self, _parent: &ToolBuilderParams, child: Uuid) -> Result<()> {
            Err(MekaError::SubagentAtWork { id: child })
        }
    }

    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some(r#"{"permission":"read"}"#.to_string()),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    let params = ToolBuilderParams {
        children: Arc::new(AtWork),
        ..params_for_test(
            store.clone(),
            meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        )
    };

    let error = agent_delete_for_test(params, InFlightFollowups::default())
        .execute(
            serde_json::json!({ "id": child.to_string() }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("refused");

    let still =
        format!("sub-agent '{child}' is still running; wait for it to finish before deleting it.");
    assert!(error.to_string().contains(&still), "{error}");
}

/// A delete through a session of the runtime whose process is gone goes through the store's door
/// as every other host's does.
#[tokio::test]
async fn a_delete_with_no_process_goes_through_the_store_s_door() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some(r#"{"permission":"read"}"#.to_string()),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    let (reports, _unread) = crate::sink::Sink::channel();
    let asking = crate::prompt::Asking::new(
        reports,
        crate::prompt::ClientAnswers::default(),
        Arc::default(),
    );
    let children = crate::tree::SessionChildren::new(
        crate::process::WeakRuntime::gone_for_test(),
        Arc::new(asking),
        tokio::sync::mpsc::unbounded_channel().0,
    );
    let params = ToolBuilderParams {
        children: Arc::new(children),
        ..params_for_test(
            store.clone(),
            meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        )
    };

    let said = agent_delete_for_test(params, InFlightFollowups::default())
        .execute(
            serde_json::json!({ "id": child.to_string() }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("deleted")
        .text_content();

    assert_eq!(said, format!("deleted agent {child}"));
    assert!(!store.session_exists(child).await.expect("read"));
}

/// `agent_delete` shares the follow-up guard, so the two cannot run on one worker at once.
/// Without it, a delete landing between a follow-up's ownership check and its first write makes
/// the follow-up fail on a foreign-key violation, a raw database error, on a path where the
/// model did nothing wrong.
#[tokio::test]
async fn delete_is_refused_while_a_followup_holds_the_worker() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some(r#"{"permission":"read"}"#.to_string()),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    let in_flight: InFlightFollowups =
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));

    let delete = agent_delete_for_test(params, Arc::clone(&in_flight));

    // Stand in for a follow-up in progress on this worker.
    let held = claim_followup_for_test(&in_flight, child).expect("claim");
    let error = delete
        .execute(
            serde_json::json!({ "id": child.to_string() }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a busy worker must not be deleted mid-follow-up");
    assert!(error.to_string().contains("busy"), "{error}");
    assert_eq!(
        store
            .load_session_tree(parent_sid)
            .await
            .expect("tree")
            .len(),
        2,
        "and it is still there"
    );

    // Once the follow-up returns, the delete goes through.
    drop(held);
    delete
        .execute(
            serde_json::json!({ "id": child.to_string() }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("delete succeeds once the worker is free");
}

/// `turns` counts the sub-agent's turn rows, not its messages: a single task that took three
/// tool rounds, with a steer beside one round's results and its prompt taken back to join a
/// message to it, reads as one turn.
#[tokio::test]
async fn agent_list_turns_counts_turn_rows_not_messages() {
    use meka_base::conversation::{ContentBlock, Event, Message, Role, ToolResultContent};

    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some(r#"{"permission":"read"}"#.to_string()),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    let tool_result = Event::Append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "u1".to_string(),
            content: vec![ToolResultContent::Text {
                text: "ok".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
    let steered = Event::Append(Message {
        role: Role::User,
        content: vec![
            ContentBlock::ToolResult {
                tool_use_id: "u2".to_string(),
                content: vec![ToolResultContent::Text {
                    text: "ok".to_string(),
                }],
                is_error: false,
                display: None,
            },
            ContentBlock::Text {
                text: "and hurry".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    });
    let turn = uuid::Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            child,
            turn,
            meka_base::turn::TurnSource::Parent,
            meka_base::permission::Permission::Read,
            &chrono::Utc::now().to_rfc3339(),
        )
        .await
        .expect("the turn's row");
    let joined = Event::Append(Message {
        role: Role::User,
        content: vec![
            ContentBlock::Text {
                text: "the one and only task".to_string(),
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "and one thing more".to_string(),
                provider_fields: None,
            },
        ],
        provider_fields: None,
    });
    for event in [
        Event::Append(Message::user("the one and only task")),
        Event::Repair {
            replaced_count: 1,
            messages: Vec::new(),
        },
        joined,
        Event::Append(Message::assistant_text("working")),
        tool_result,
        Event::Append(Message::assistant_text("still working")),
        steered,
        Event::Append(Message::assistant_text("done")),
    ] {
        store
            .save_event_marking_inbox(child, &event, &[], Some(turn))
            .await
            .expect("save");
    }

    let list = agent_list_for_test(params_for_test(
        store,
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    ));
    let rendered = list
        .execute(
            serde_json::json!({}),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("list")
        .text_content();
    let row: Vec<&str> = rendered
        .lines()
        .find(|line| line.starts_with(&child.to_string()))
        .unwrap_or_else(|| panic!("a row for the worker: {rendered}"))
        .split_whitespace()
        .collect();
    assert_eq!(
        row[1..4],
        ["idle", "-", "1"],
        "one task through two tool rounds is one turn, and nothing runs it: {rendered}"
    );
}

/// A skill that resolves by name but fails to load must not leave a childless session row
/// behind: `agent_list` would advertise it as a worker, and following it up would resume a
/// conversation that never happened.
///
/// Unix-only because it needs a directory the process cannot read.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_skill_load_leaves_no_orphan_session() {
    use std::os::unix::fs::PermissionsExt;

    let temporary = tempfile::tempdir().expect("tempdir");
    let root = temporary.path().join("skills");
    let skill_dir = root.join("broken");
    std::fs::create_dir_all(&skill_dir).expect("skill dir");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: broken\ndescription: a skill whose body goes away\n---\n\nbody\n",
    )
    .expect("write skill");

    let skills = meka_base::skills::SkillCache::for_root(Some(root.clone()));
    assert_eq!(
        skills.current().await.skills.len(),
        1,
        "skill is discoverable"
    );
    // Making the root unreadable makes `disk_snapshot` return `None`, and `SkillCache::current`
    // then serves its cached list rather than wiping it. So the name still resolves and only
    // the body read fails: the ordering this test is about, and a real race with a
    // `git checkout` or an editor moving a skill mid-turn. (Removing the root instead would not
    // do: a *missing* root is deliberately read as an empty store, which fails resolution.)
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o000))
        .expect("seal skills root");
    if std::fs::read_dir(&root).is_ok() {
        // Running as root, where the mode is advisory. Nothing to assert.
        return;
    }
    assert_eq!(
        skills.current().await.skills.len(),
        1,
        "resolution still succeeds"
    );

    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    params.materials.skills = skills;

    let registry = ToolRegistry::for_test(Vec::new());
    let spawn = AgentSpawnTool {
        registry: registry.handle(),
        parent_permission: SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        tool_builder_params: params.on_provider(Arc::new(
            meka_provider::mock::MockProvider::from_rounds(vec![text_round("never runs")]),
        )),
        inherited_scope: ToolScope::default(),
        remaining_depth: 0,
        absolute_depth: 0,
    };
    let error = spawn
        .execute(
            serde_json::json!({ "skill": "broken" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("an unreadable skill body must fail the spawn");
    assert!(
        error.to_string().contains("failed to load skill"),
        "{error}"
    );

    assert_eq!(
        store
            .load_session_tree(parent_sid)
            .await
            .expect("tree")
            .len(),
        1,
        "the parent alone: a failed spawn must not leave a child row behind"
    );

    // Let the tempdir clean itself up.
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
        .expect("unseal skills root");
}

/// Delegating a skill whose `SKILL.md` will not parse must say so, not offer substitutes.
///
/// The `skill_read` wording exists because a model told "not found" improvises the procedure.
/// `agent_spawn` is the same audience with more at stake (the improvisation runs in a worker,
/// out of sight), and "skill 'x' not found. Available skills: ..." reads as an invitation to
/// pick one of those instead.
#[tokio::test]
async fn spawning_a_broken_skill_names_the_file_rather_than_offering_alternatives() {
    let temporary = tempfile::tempdir().expect("tempdir");
    let root = temporary.path().join("skills");
    for (name, body) in [
        (
            "wrecked",
            "---\nname: wrecked\ndescription: [unclosed\n---\nbody\n",
        ),
        (
            "fine",
            "---\nname: fine\ndescription: a working one\n---\nbody\n",
        ),
    ] {
        std::fs::create_dir_all(root.join(name)).expect("skill dir");
        std::fs::write(root.join(name).join("SKILL.md"), body).expect("write skill");
    }

    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    params.materials.skills = meka_base::skills::SkillCache::for_root(Some(root));

    let registry = ToolRegistry::for_test(Vec::new());
    let spawn = AgentSpawnTool {
        registry: registry.handle(),
        parent_permission: SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        tool_builder_params: params.on_provider(Arc::new(
            meka_provider::mock::MockProvider::from_rounds(vec![text_round("never runs")]),
        )),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let output = spawn
        .execute(
            serde_json::json!({ "skill": "wrecked" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a broken skill is a tool result, not a tool error");
    assert!(output.is_error);
    let text = output.text_content();
    assert!(
        text.contains("failed to load"),
        "a present-but-unparseable file must not read as absent: {text}"
    );
    assert!(
        !text.contains("Available skills"),
        "naming substitutes invites the model to delegate one: {text}"
    );
    assert_eq!(
        store
            .load_session_tree(parent_sid)
            .await
            .expect("tree")
            .len(),
        1,
        "the refusal happens before any child session exists"
    );
}

#[tokio::test]
async fn agent_steer_refuses_a_session_that_is_not_the_parent() {
    let store = store_for_test().await;
    let owner = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("owner");
    let stranger = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("stranger");
    let child = store
        .create_child_session_for_test(
            owner,
            None,
            Vec::new(),
            Some("{\"permission\":\"read\"}".to_string()),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(stranger)),
    );
    let steer = agent_steer_for_test(params);
    let error = steer
        .execute(
            serde_json::json!({ "id": child.to_string(), "message": "hello" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a stranger's worker must be refused");
    assert!(error.to_string().contains("belongs to this session"));
    assert!(
        store
            .inbox_store()
            .list_open(child)
            .await
            .expect("list")
            .is_empty(),
        "a refused steer writes nothing"
    );
}

#[tokio::test]
async fn followup_and_delete_refuse_a_session_that_is_not_the_parent() {
    let store = store_for_test().await;
    let owner = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("owner");
    let stranger = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("stranger");
    let child = store
        .create_child_session_for_test(
            owner,
            None,
            Vec::new(),
            Some("{\"permission\":\"read\"}".to_string()),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    let provider: Arc<dyn Provider> =
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("should never run"),
        ]));
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(stranger)),
    );

    let registry = ToolRegistry::for_test(Vec::new());
    let followup = agent_followup_for_test(
        SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        params.clone().on_provider(provider),
        &registry,
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    let error = followup
        .execute(
            serde_json::json!({ "id": child.to_string(), "prompt": "hello" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a stranger's worker must be refused");
    assert!(error.to_string().contains("belongs to this session"));

    let delete = agent_delete_for_test(
        params,
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    assert!(
        delete
            .execute(
                serde_json::json!({ "id": child.to_string() }),
                meka_tools::ToolContext::for_test(CancellationToken::new())
            )
            .await
            .is_err(),
        "and must not be deletable either"
    );
    // Still there.
    assert!(
        store
            .load_session_tree(owner)
            .await
            .expect("tree")
            .iter()
            .any(|row| row.id == child)
    );
}

/// The resolution reaches every door that takes an id: a steer by the printed short form lands
/// in the inbox of the sub-agent it names, and a delete by it removes that one.
#[tokio::test]
async fn a_steer_and_a_delete_by_id_prefix_act_on_the_sub_agent_named() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some("{\"permission\":\"read\"}".to_string()),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;
    let short = child.to_string()[..meka_base::text::ID_PREFIX].to_string();
    let params = || {
        params_for_test(
            store.clone(),
            meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        )
    };

    let steer = agent_steer_for_test(params());
    let queued = steer
        .execute(
            serde_json::json!({ "id": short, "message": "hello" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a steer by prefix")
        .text_content();
    assert!(queued.contains(&child.to_string()), "{queued}");
    assert_eq!(
        store
            .inbox_store()
            .list_open(child)
            .await
            .expect("list")
            .len(),
        1
    );

    let delete = agent_delete_for_test(
        params(),
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    delete
        .execute(
            serde_json::json!({ "id": short }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a delete by prefix");
    assert!(
        store
            .load_session_tree(parent_sid)
            .await
            .expect("tree")
            .iter()
            .all(|row| row.id != child),
        "the sub-agent the prefix named is gone"
    );
}

/// A worker whose row records no spawn terms is refused rather than rebuilt from the parent,
/// which is exactly the escalation the spec exists to prevent.
#[tokio::test]
async fn followup_refuses_a_worker_with_no_recorded_spec() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let child = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    let provider: Arc<dyn Provider> =
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("should never run"),
        ]));
    let registry = ToolRegistry::for_test(Vec::new());
    let followup = agent_followup_for_test(
        SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        params_for_test(
            store,
            meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        )
        .on_provider(provider),
        &registry,
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    let error = followup
        .execute(
            serde_json::json!({ "id": child.to_string(), "prompt": "hello" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a spec-less worker must be refused");
    assert!(
        error.to_string().contains("no recorded spawn terms"),
        "{error}"
    );
}

/// A parent at `level` working in `cwd`, for the scope tests. The spawn tool's
/// ceiling and the cells' handle are one and the same, as `register_subagent_tools` wires
/// them, so the acceptor and the worker's live clamp read the same level.
fn params_at(
    store: Store,
    parent_session: meka_tools::session::SharedSessionId,
    level: Permission,
    cwd: PathBuf,
) -> ToolBuilderParams {
    let mut params = params_for_test(store, parent_session);
    params.cells.permission = SharedPermission::new(level, EnabledPermissions::ALL);
    params.cells.cwd = SharedCwd::new(cwd);
    params
}

/// A provider that replays `rounds`, handed back concrete so a test can also read what the
/// worker was sent.
fn mock(
    rounds: Vec<Vec<meka_provider::mock::MockEvent>>,
) -> Arc<meka_provider::mock::MockProvider> {
    Arc::new(meka_provider::mock::MockProvider::from_rounds(rounds))
}

fn spawn_tool_for(
    params: ToolBuilderParams,
    provider: Arc<dyn Provider>,
    registry: &ToolRegistry,
) -> AgentSpawnTool {
    AgentSpawnTool {
        registry: registry.handle(),
        parent_permission: params.cells.permission.clone(),
        tool_builder_params: params.on_provider(provider),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    }
}

/// Params whose installation configures `other` beside `test-profile` with the choice open,
/// and `provider` standing in for every profile, the way `MEKA_MOCK_PROVIDER` does.
fn params_with_profile_choice(
    store: Store,
    parent_session: meka_tools::session::SharedSessionId,
    provider: Arc<dyn Provider>,
) -> ToolBuilderParams {
    let mut params = params_for_test(store.clone(), parent_session);
    let providers =
        meka_provider::ProviderRegistry::for_test(store.token_store(), &["other", "test-profile"]);
    providers.install_scripted(provider);
    params.materials.providers = Arc::new(providers);
    params.materials.subagents.agent_chosen_profile = true;
    params
}

/// The registered tool's schema, not just the free function behind it: the tool derives its
/// choices from the session materials, so what the model is offered follows the switch and
/// the configured names.
#[tokio::test]
async fn the_registered_tool_offers_profiles_only_while_the_choice_is_open() {
    let store = store_for_test().await;
    let provider: Arc<dyn Provider> = mock(Vec::new());
    let registry = ToolRegistry::for_test(Vec::new());
    let open = spawn_tool_for(
        params_with_profile_choice(
            store.clone(),
            meka_tools::session::SharedSessionId::new(None),
            Arc::clone(&provider),
        ),
        Arc::clone(&provider),
        &registry,
    );
    assert_eq!(
        open.definition().parameters["properties"]["profile"]["enum"],
        serde_json::json!(["other", "test-profile"])
    );
    let closed = spawn_tool_for(
        params_for_test(store, meka_tools::session::SharedSessionId::new(None)),
        provider,
        &registry,
    );
    assert!(
        closed.definition().parameters["properties"]
            .get("profile")
            .is_none(),
        "closed: the parameter must not exist"
    );
}

/// The one door both `agent_spawn` and `agent_followup` build from: a chosen profile resolves
/// by name, an unnamed one is the parent's own profile, a fallback serving the parent's turn
/// notwithstanding, and a name the installation does not configure is refused by name.
#[tokio::test]
async fn a_worker_binding_follows_the_spec_then_the_parent() {
    let store = store_for_test().await;
    let provider: Arc<dyn Provider> = mock(Vec::new());
    let params = params_with_profile_choice(
        store,
        meka_tools::session::SharedSessionId::new(None),
        Arc::clone(&provider),
    )
    .on_provider(provider);

    let pinned = worker_binding(&params, Some("other"), "agent_spawn")
        .await
        .expect("a configured profile resolves");
    assert_eq!(pinned.profile, "other");

    let following = worker_binding(&params, None, "agent_spawn")
        .await
        .expect("the parent's own profile resolves");
    assert_eq!(following.profile, "test-profile");

    params.cells.profile.serve(&pinned);
    let during_a_fallback = worker_binding(&params, None, "agent_spawn")
        .await
        .expect("the parent's own profile resolves");
    assert_eq!(
        during_a_fallback.profile, "test-profile",
        "a fallback serving the parent's turn is not what a worker is bound to"
    );
    params.cells.profile.restore();

    let refused = match worker_binding(&params, Some("missing"), "agent_followup").await {
        Ok(binding) => panic!(
            "an unconfigured profile must be refused, got '{}'",
            binding.profile
        ),
        Err(error) => error,
    };
    assert!(refused.to_string().contains("missing"), "{refused}");
}

/// With the choice closed the parameter is not offered, so a value is a model reaching for
/// something it was not given: refused rather than read as absent, and nothing is written.
#[tokio::test]
async fn a_profile_is_refused_while_the_choice_is_closed() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    let registry = ToolRegistry::for_test(Vec::new());
    let spawn = spawn_tool_for(params, mock(vec![text_round("never runs")]), &registry);
    let error = spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "profile": "other" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("the choice is closed");
    assert!(
        error.to_string().contains("agent_chosen_profile"),
        "{error}"
    );
    assert!(
        only_the_parent(&store, parent_sid).await,
        "a refused spawn must leave no child row behind"
    );
}

/// The parent's params with its reads confined to its own roots, which every worker it
/// spawns inherits.
fn confine_reads(params: &mut ToolBuilderParams) {
    params.cells.read_boundary = meka_base::workspace::ReadBoundary {
        confined: true,
        base: Vec::new(),
        directories: params.cells.read_boundary.directories.clone(),
    };
}

/// A parent's tree with only the parent in it: a refused spawn left no row behind.
async fn only_the_parent(store: &Store, parent_sid: Uuid) -> bool {
    store
        .load_session_tree(parent_sid)
        .await
        .expect("tree")
        .len()
        == 1
}

/// The directories the scope tests share: a parent working in `work`, and one beside it that the
/// parent's workspace does not contain.
struct Workspaces {
    _temp: tempfile::TempDir,
    work: PathBuf,
    elsewhere: PathBuf,
}

fn workspaces() -> Workspaces {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    let elsewhere = base.join("elsewhere");
    for directory in [&work, &elsewhere] {
        std::fs::create_dir_all(directory).expect("dirs");
    }
    Workspaces {
        _temp: temp,
        work,
        elsewhere,
    }
}

/// Spawn under `level` in `cwd` with `input`, expecting a refusal, and hand back its text once
/// the store shows the refusal came before the row.
async fn refused_spawn(level: Permission, cwd: PathBuf, input: serde_json::Value) -> String {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        level,
        cwd,
    );
    let registry = ToolRegistry::for_test(Vec::new());
    let spawn = spawn_tool_for(params, mock(vec![text_round("never runs")]), &registry);
    let error = spawn
        .execute(
            input,
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("the spawn must be refused");
    assert!(
        only_the_parent(&store, parent_sid).await,
        "a refused spawn must leave no child row behind"
    );
    error.to_string()
}

/// A `workspace` parent cannot name a directory its own workspace does not contain: the
/// refusal names the field and the entry, and comes before the row.
#[tokio::test]
async fn a_directory_outside_the_parents_workspace_is_refused_before_any_row_exists() {
    let dirs = workspaces();
    let refusal = refused_spawn(
        Permission::Workspace,
        dirs.work.clone(),
        serde_json::json!({
            "prompt": "write",
            "working_directory": dirs.elsewhere.to_string_lossy(),
        }),
    )
    .await;
    assert!(
        refusal.contains("`working_directory`")
            && refusal.contains(&dirs.elsewhere.display().to_string())
            && refusal.contains("outside this session's workspace"),
        "{refusal}"
    );
}

/// A level above the parent's is refused by name rather than clamped: a worker at a level the
/// call did not ask for is a worker whose scope the parent misreads.
#[tokio::test]
async fn a_level_above_the_parents_is_refused() {
    let dirs = workspaces();
    let refusal = refused_spawn(
        Permission::Read,
        dirs.work.clone(),
        serde_json::json!({ "prompt": "write", "permission": "workspace" }),
    )
    .await;
    assert!(
        refusal.contains("above your own level `read`") && refusal.contains("name `read`"),
        "{refusal}"
    );
}

/// A parent whose reads are confined cannot grant a worker a directory outside what it reads,
/// and the refusal leaves no row behind.
#[tokio::test]
async fn a_readable_directory_outside_the_parents_reach_is_refused() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Read,
        dirs.work.clone(),
    );
    confine_reads(&mut params);
    let registry = ToolRegistry::for_test(Vec::new());
    let spawn = spawn_tool_for(params, mock(vec![text_round("never runs")]), &registry);
    let error = spawn
        .execute(
            serde_json::json!({
                "prompt": "read",
                "working_directory": ".",
                "additional_readable_directories": [dirs.elsewhere.to_string_lossy()],
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("the spawn must be refused");
    assert!(
        error
            .to_string()
            .contains("outside what this session reads"),
        "{error}"
    );
    assert!(only_the_parent(&store, parent_sid).await);
}

/// An empty allow-list is refused before any row.
#[tokio::test]
async fn an_empty_allow_list_is_refused() {
    let dirs = workspaces();
    for key in ["allow_tools", "allow_servers"] {
        let refusal = refused_spawn(
            Permission::Read,
            dirs.work.clone(),
            serde_json::json!({ "prompt": "x", key: [] }),
        )
        .await;
        assert!(refusal.contains("names no"), "{key}: {refusal}");
    }
}
