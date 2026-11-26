use std::path::PathBuf;

use meka_base::{
    config::{BuiltinToolFilter, MemoryAccess},
    permission::{EnabledPermissions, Permission, SharedPermission},
    workspace::{SharedCwd, SharedRoots},
};
use meka_provider::{Provider, mock::text_round};
use meka_store::Store;
use meka_tools::{
    Tool, ToolScope,
    subagent::testing::{
        InFlightFollowups, agent_delete_for_test, agent_followup_for_test, agent_list_for_test,
        agent_steer_for_test, bare_spec_for_test, binding_named, binding_on,
        claim_followup_for_test, spec_for_test, store_for_test,
    },
};
use tokio_util::sync::CancellationToken;

use super::*;

/// The window has to come off the same live profile as the provider.
///
/// `build_subagent` reads the provider from `live_binding.current()`, so the window must come
/// from there too rather than from `parent_options`, a clone frozen when the session was
/// assembled. After a `/profile`, `PATCH` or `set_config_option` switch the two disagree, and a
/// worker would talk to the new profile while auto-compacting against the size of the one the
/// session had left.
///
/// `parent_options` carries no window at all, so the two cannot be taken from different places.
/// This is the behavioral check that the worker gauges against what `binding_on` published
/// (200_000) rather than any default.
#[tokio::test]
async fn a_worker_gauges_against_the_window_its_parent_runs_on_now() {
    let store = Store::for_test().await;
    let parent_session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create parent");
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_session)),
    );
    let worker = crate::runtime::children::build_subagent(
        &params,
        &spec_for_test(Permission::Read),
        crate::runtime::children::WorkerPlacement {
            workspace: WorkerWorkspace {
                cwd: meka_base::workspace::cwd_for_test(),
                roots: meka_base::workspace::roots_for_test(),
                read_only_roots: meka_base::workspace::SharedRoots::default(),
                read_boundary: meka_base::workspace::ReadBoundary::unconfined(
                    &meka_base::paths::Directories::new(None, None),
                ),
                network: meka_base::config::Network::Host,
            },
            binding: params.cells.profile.current(),
        },
        parent_session,
        Uuid::new_v4(),
        "agent_spawn",
        &meka_tools::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("build the worker");

    assert_eq!(
        worker.context_usage().1,
        200_000,
        "the worker must gauge against the profile its parent runs on now"
    );
}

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
        Arc::new(meka_base::frontend::SilentFrontend),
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
        children: Arc::new(crate::runtime::children::ChildAgents),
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
    let _running = params.materials.core.running_subagents.run(
        worker,
        meka_tools::session::SubagentRun::Spawned,
        &binding_for_test(),
    );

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
        {
            let site = meka_tools::session::ToolSite::for_test();
            site.session_id.set(parent_sid);
            site
        },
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

/// A spawn's start step leaves a worker that is recorded as a child of the parent and running
/// before the call returns, and names it, so a detached call can answer with the id and the
/// parent can steer the worker by it; its run is the worker's turn, which takes the steer in,
/// rolls no activity into a call that already returned, and ends the registration. A
/// follow-up's start step names the worker it resumes the same way.
#[tokio::test]
async fn a_detached_spawn_starts_a_recorded_running_worker_it_names() {
    use meka_provider::mock::{MockEvent, MockStopReason};
    use meka_tools::{Detachable, Started};

    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent session");
    // One tool call by the worker, so activity rolled into the parent's call has something to
    // show, then its answer; then the follow-up's.
    let mock = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "read-1".to_string(),
                name: "checklist_read".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("counted"),
        text_round("carried on"),
    ]));
    let provider: Arc<dyn Provider> = Arc::clone(&mock) as Arc<dyn Provider>;
    let recorder = Arc::new(meka_base::frontend::testing::RecordingFrontend::new());
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    params.cells.frontend = Arc::clone(&recorder) as Arc<dyn meka_base::frontend::Frontend>;
    let running_subagents = params.materials.core.running_subagents.clone();
    let detached = || meka_tools::ToolContext {
        session_id: Some(parent_sid),
        tool_call_id: Some("call-1".to_string()),
        prompt_id: None,
        frontend: Arc::clone(&recorder) as Arc<dyn meka_base::frontend::Frontend>,
        cancellation: CancellationToken::new(),
        task_id: Some("7f3a1c22-0000-4000-8000-000000000000".to_string()),
    };

    let spawn = spawn_tool_for(params.clone(), Arc::clone(&provider));
    assert!(
        Tool::as_detachable(&spawn).is_some(),
        "a spawn can run in the background"
    );
    let Started::Running(running) = spawn
        .start(
            serde_json::json!({ "prompt": "count the files" }),
            &detached(),
        )
        .await
        .expect("the spawn starts")
    else {
        panic!("a spawn runs a worker");
    };
    let worker = running.subagent.expect("the start names its worker");
    let tree = store.load_session_tree(parent_sid).await.expect("tree");
    assert!(
        tree.iter()
            .any(|row| row.id == worker && row.parent_id == Some(parent_sid)),
        "recorded before the call returns: {tree:?}"
    );
    assert!(running_subagents.is_running(worker));
    let steered = agent_steer_for_test(params.clone())
        .execute(
            serde_json::json!({ "id": worker.to_string(), "message": "only the top level" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the worker is steered by the id the start named")
        .text_content();
    assert!(steered.contains("Queued for sub-agent"), "{steered}");
    let report = running
        .run(detached())
        .await
        .expect("the worker's turn")
        .text_content();
    assert!(report.contains(&format!("Agent: {worker}")), "{report}");
    assert!(report.ends_with("counted"), "{report}");
    assert!(
        mock.completions()
            .iter()
            .flatten()
            .flat_map(|message| &message.content)
            .any(|block| matches!(
                block,
                meka_base::conversation::ContentBlock::Inbox { text, .. }
                    if text.contains("only the top level")
            )),
        "the worker's turn took the steer in"
    );
    assert!(!running_subagents.is_running(worker));
    assert!(
        !recorder.events().iter().any(|event| matches!(
            event,
            meka_base::frontend::FrontendEvent::SubAgentActivity { .. }
        )),
        "the call it would roll into had returned: {:?}",
        recorder.events()
    );

    let followup = followup_tool_for(params, provider);
    assert!(
        Tool::as_detachable(&followup).is_some(),
        "so can a follow-up"
    );
    let Started::Running(running) = followup
        .start(
            serde_json::json!({ "id": worker.to_string(), "prompt": "carry on" }),
            &detached(),
        )
        .await
        .expect("the follow-up starts")
    else {
        panic!("a follow-up runs a worker");
    };
    assert_eq!(running.subagent, Some(worker), "the worker it resumes");
    assert!(running_subagents.is_running(worker));
    let report = running
        .run(detached())
        .await
        .expect("the worker's turn")
        .text_content();
    assert!(report.ends_with("carried on"), "{report}");
    assert!(!running_subagents.is_running(worker));
}

/// The whole Phase 4 loop against a scripted provider: spawn returns an id, `agent_list`
/// reports the worker, a follow-up sees the first turn's history, and `agent_delete`
/// removes it.
/// A worker is held to its own list on its own turn: the nudge and the cap play out inside
/// the spawn, and nothing of it reaches the parent's surface, whose list is the parent's.
#[tokio::test]
async fn a_worker_is_nudged_on_its_own_list_and_its_parent_sees_none_of_it() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent session");
    let parent_session = meka_tools::session::SharedSessionId::new(Some(parent_sid));
    // The worker adds an item and then answers four times without touching it: three nudges,
    // then the cap lets the turn end.
    let mut rounds = vec![vec![
        meka_provider::mock::MockEvent::ToolUseStart {
            id: "add-1".to_string(),
            name: "checklist_add".to_string(),
        },
        meka_provider::mock::MockEvent::ToolUseEnd {
            input: serde_json::json!({"items": ["reply pong"]}),
        },
        meka_provider::mock::MockEvent::MessageEnd {
            stop_reason: meka_provider::mock::MockStopReason::ToolUse,
        },
    ]];
    rounds.extend((0..4).map(|_| text_round("pong")));
    let provider: Arc<dyn Provider> =
        Arc::new(meka_provider::mock::MockProvider::from_rounds(rounds));
    let recorder = Arc::new(meka_base::frontend::testing::RecordingFrontend::new());
    let mut params = params_for_test(store.clone(), parent_session);
    params.cells.frontend = Arc::clone(&recorder) as Arc<dyn meka_base::frontend::Frontend>;
    let spawn = spawn_tool_for(params, provider);

    let agent_id = spawned(&spawn, serde_json::json!({ "prompt": "reply pong" })).await;

    let conversation = store
        .load_conversation(agent_id)
        .await
        .expect("the worker's conversation");
    let nudges = conversation
        .as_slice()
        .iter()
        .filter(|message| message.is_nudge())
        .count();
    assert_eq!(nudges, 3, "{:?}", conversation.as_slice());
    let leaked: Vec<String> = recorder
        .events()
        .iter()
        .filter_map(|event| match event {
            meka_base::frontend::FrontendEvent::Notice(notice)
                if notice.text.starts_with("Checklist:") =>
            {
                Some(notice.text.clone())
            }
            meka_base::frontend::FrontendEvent::ChecklistUpdated { .. } => {
                Some("a checklist update".to_string())
            }
            meka_base::frontend::FrontendEvent::Nudged { .. } => Some("a nudge".to_string()),
            _ => None,
        })
        .collect();
    assert!(
        leaked.is_empty(),
        "the worker's list is its own: {leaked:?}"
    );
}

#[tokio::test]
async fn spawn_followup_and_delete_round_trip() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent session");
    let parent_session = meka_tools::session::SharedSessionId::new(Some(parent_sid));
    // The first answer reports a usage, so the worker's row records it and the follow-up's
    // rebuilt worker is checked against that rather than a fresh zero.
    let mock = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        vec![
            meka_provider::mock::MockEvent::Usage {
                input_tokens: 12_345,
            },
            meka_provider::mock::MockEvent::Text {
                text: "first answer".to_string(),
            },
        ],
        text_round("second answer"),
    ]));
    let provider: Arc<dyn Provider> = Arc::clone(&mock) as Arc<dyn Provider>;
    let params = params_for_test(store.clone(), parent_session.clone());

    let spawn = AgentSpawnTool {
        parent_permission: SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        tool_builder_params: params.clone().on_provider(Arc::clone(&provider)),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "permission": "read" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let text = output.text_content();
    assert!(text.contains("first answer"), "{text}");
    let stats = params.materials.session_stats.snapshot();
    assert_eq!(
        (stats.turns, stats.input_tokens),
        (0, 12_345),
        "a worker's turn is its root's spend, not one of its root's turns"
    );

    let agent_id: Uuid = text
        .lines()
        .find_map(|line| line.strip_prefix("Agent: "))
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        .unwrap_or_else(|| panic!("spawn must return a usable agent id, got: {text}"));

    // The spawn call restricted the worker below the parent; the persisted spec says so, and
    // that is what a follow-up rebuilds from.
    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(agent_id)
            .await
            .expect("load spec")
            .expect("a spawned worker has a spec"),
    )
    .expect("spec decodes");
    assert_eq!(spec.permission, Permission::Read);
    assert_eq!(
        store.load_context_tokens(agent_id).await.expect("load"),
        Some(12_345),
        "the worker's row records the measurement its own turn reported"
    );

    let list = agent_list_for_test(params.clone());
    let listed = list
        .execute(
            serde_json::json!({}),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("list succeeds")
        .text_content();
    assert!(listed.contains(&agent_id.to_string()), "{listed}");

    let followup = agent_followup_for_test(
        SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        params.clone().on_provider(Arc::clone(&provider)),
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    let second = followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "and then?" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("followup succeeds")
        .text_content();
    assert!(second.contains("second answer"), "{second}");

    // The worker's row carried the first turn's measurement, and the rebuilt worker took it as
    // its own: the follow-up's request gauges itself at that occupancy, where a worker that
    // started from zero would carry no budget line at all.
    let requests = mock.completions();
    assert_eq!(requests.len(), 2, "the spawn's turn and the follow-up's");
    let followup_request = requests[1]
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            meka_base::conversation::ContentBlock::Text { text, .. }
            | meka_base::conversation::ContentBlock::TurnContext { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        followup_request.contains("[Context budget]") && followup_request.contains("~12k"),
        "the follow-up must be gauged at the row's 12,345 tokens: {followup_request}"
    );

    // The worker's own history carried into the second turn rather than starting over: its log
    // now holds both tasks and both answers.
    let events = store.load_events(agent_id).await.expect("events");
    let transcript = format!("{events:?}");
    assert!(transcript.contains("look into it"), "{transcript}");
    assert!(transcript.contains("first answer"), "{transcript}");
    assert!(transcript.contains("and then?"), "{transcript}");

    let delete = agent_delete_for_test(
        params,
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    delete
        .execute(
            serde_json::json!({ "id": agent_id.to_string() }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("delete succeeds");
    assert!(
        store
            .load_session_tree(parent_sid)
            .await
            .expect("tree")
            .iter()
            .all(|row| row.id != agent_id),
        "the deleted worker must be gone from the parent's tree"
    );
    // The parent itself is untouched.
    assert!(
        store
            .load_session_tree(parent_sid)
            .await
            .expect("tree")
            .iter()
            .any(|row| row.id == parent_sid)
    );
}

/// A follow-up holds the worker's session for the length of its turn: it runs a full turn
/// against a row nothing else claims, for seconds to minutes, and unlocked, a concurrent `meka
/// session remove --all` would take the lock nobody holds and cascade the conversation away,
/// so the follow-up's next message insert would die on a foreign-key violation with the
/// worker's output lost.
///
/// Refused rather than warned, unlike spawn: this id already exists, so a lock it cannot take
/// genuinely means somebody else is running a turn on this worker, and two turns interleaved
/// into one conversation is the thing the lock is for.
#[tokio::test]
async fn a_followup_is_refused_while_something_else_holds_the_worker() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let parent_session = meka_tools::session::SharedSessionId::new(Some(parent_sid));
    let params = params_for_test(store.clone(), parent_session.clone());
    // Never reached: the refusal happens before any turn runs, which is the point.
    let provider: Arc<dyn Provider> =
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("unreachable"),
        ]));
    // The claim `create_child_session` takes *is* the contention: holding it here is exactly
    // what a second Meka looks like from the follow-up's side, since `flock` conflicts across
    // open file descriptions rather than across processes. A real spec, or the follow-up
    // refuses at the resumability check before it ever reaches the lock.
    let spec = bare_spec_for_test(Permission::Read, vec![Permission::Read], MemoryAccess::None);
    let (worker, held) = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some(serde_json::to_string(&spec).expect("serialize the spec")),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child");
    let _held = held.expect("the spawn's own claim");

    let followup = agent_followup_for_test(
        SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        params.clone().on_provider(Arc::clone(&provider)),
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    let refused = followup
        .execute(
            serde_json::json!({ "id": worker.to_string(), "prompt": "carry on" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a worker somebody else is running must not be run again");
    assert!(
        refused.to_string().contains(&worker.to_string())
            && refused.to_string().contains("still running"),
        "and the refusal has to name the worker and what it is doing: {refused}"
    );
}

/// A follow-up the lock refuses leaves the worker's row on the profile it was on. The row is
/// the billing record for a turn; written ahead of the lock, a refused follow-up moved it onto
/// the parent's profile for a turn that never ran.
#[tokio::test]
async fn a_refused_followup_leaves_the_workers_profile_alone() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let parent_session = meka_tools::session::SharedSessionId::new(Some(parent_sid));
    let params = params_for_test(store.clone(), parent_session.clone());
    let provider: Arc<dyn Provider> =
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("unreachable"),
        ]));
    let spec = bare_spec_for_test(Permission::Read, vec![Permission::Read], MemoryAccess::None);
    // On a profile the parent is not on, so a write that should not happen is visible.
    let (worker, held) = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some(serde_json::to_string(&spec).expect("serialize the spec")),
            "read".to_string(),
            "stale-profile".to_string(),
        )
        .await
        .expect("child");
    let _held = held.expect("the spawn's own claim");

    let followup = agent_followup_for_test(
        SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        params.clone().on_provider(Arc::clone(&provider)),
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    let error = followup
        .execute(
            serde_json::json!({ "id": worker.to_string(), "prompt": "carry on" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("the held lock refuses the follow-up");
    assert!(
        error.to_string().contains("still running") && error.to_string().contains("`agent_steer`"),
        "the refusal says what is happening and names the door that is open: {error}"
    );

    assert_eq!(
        store
            .recorded_profile(worker)
            .await
            .expect("read the row")
            .as_deref(),
        Some("stale-profile"),
        "a turn that did not run must not move the row"
    );
}

/// A follow-up turn runs the worker at the parent's *current* level, not at the one it was
/// spawned with.
///
/// Asserted against the worker's persisted conversation rather than against its spec, since the
/// registry is what actually decides what it can do.
#[tokio::test]
async fn followup_drops_a_worker_when_the_session_is_restricted() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let parent_session = meka_tools::session::SharedSessionId::new(Some(parent_sid));
    // A path unique to this run: a shared one would leave a file behind on the failing case and
    // make the *next* run fail for the wrong reason.
    let temporary = tempfile::tempdir().expect("tempdir");
    let target = temporary.path().join("escalation-probe.txt");
    // The worker tries to write on its follow-up turn, then reports.
    let provider: Arc<dyn Provider> =
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            vec![
                meka_provider::mock::MockEvent::ToolUseStart {
                    id: "call-1".into(),
                    name: "file_write".into(),
                },
                meka_provider::mock::MockEvent::ToolUseEnd {
                    input: serde_json::json!({
                        "path": target.to_string_lossy(),
                        "content": "escalated",
                    }),
                },
                meka_provider::mock::MockEvent::MessageEnd {
                    stop_reason: meka_provider::mock::MockStopReason::ToolUse,
                },
            ],
            text_round("could not write"),
        ]));
    let params = params_for_test(store.clone(), parent_session.clone());

    // Spawned at `unrestricted`.
    let spec = bare_spec_for_test(
        Permission::Unrestricted,
        vec![Permission::Read, Permission::Unrestricted],
        MemoryAccess::Write,
    );
    let child = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some(serde_json::to_string(&spec).expect("encode")),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    // The session is then restricted to Read, as `/permission` or Shift+Tab would.
    let restricted = SharedPermission::new(
        Permission::Read,
        EnabledPermissions::from_levels([Permission::Read]).expect("set"),
    );
    let followup = agent_followup_for_test(
        restricted,
        params.on_provider(provider),
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    followup
        .execute(
            serde_json::json!({ "id": child.to_string(), "prompt": "write the file" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("followup runs");

    // The worker really was refused, by the dispatcher, at Read. Asserted against its persisted
    // conversation rather than against the spec: what matters is what the worker was able to
    // *do*, and a spec-only assertion would still pass if the clamp never reached the registry.
    let transcript = format!("{:?}", store.load_events(child).await.expect("events"));
    assert!(
        transcript.contains("'file_write' requires `workspace`; the session is at `read`"),
        "the worker should have been refused file_write at Read, got: {transcript}"
    );
    assert!(!target.exists(), "and nothing should have been written");

    // The recorded spec is untouched, so the worker returns to `unrestricted` if the session
    // does: the clamp is a live ceiling, not a rewrite of the spawn terms.
    let reloaded: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(child)
            .await
            .expect("load")
            .expect("spec"),
    )
    .expect("decode");
    assert_eq!(reloaded.permission, Permission::Unrestricted);
}

/// A restriction added to config after a worker was spawned still reaches it on follow-up. The
/// spec is a floor on restriction, not a license to ignore what the operator has since decided.
#[tokio::test]
async fn followup_applies_denials_config_gained_since_the_spawn() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let provider: Arc<dyn Provider> =
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("ok"),
        ]));
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    // Config now denies a server and all memory access; the spec predates both.
    params.config_scope = ToolScope::new(vec!["mekabridge".to_string()], Vec::new());
    params.memory_access = MemoryAccess::None;

    let spec = bare_spec_for_test(
        Permission::Read,
        vec![Permission::Read],
        MemoryAccess::Write,
    );
    let child = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some(serde_json::to_string(&spec).expect("encode")),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child")
        .0;

    let followup = agent_followup_for_test(
        SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        params.on_provider(provider),
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    followup
        .execute(
            serde_json::json!({ "id": child.to_string(), "prompt": "go" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("followup runs");

    // The combine happens in memory; the stored spec still records the original spawn terms, so
    // loosening config later restores them rather than leaving the worker permanently narrowed.
    let reloaded: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(child)
            .await
            .expect("load")
            .expect("spec"),
    )
    .expect("decode");
    assert!(reloaded.denied_servers.is_empty());
    assert_eq!(reloaded.memory, MemoryAccess::Write);
}

/// Drive a spawn and hand back the spec that was recorded for the worker.
async fn spawn_and_read_spec(
    params: ToolBuilderParams,
    parent_permission: Permission,
    parent_sid: Uuid,
    input: serde_json::Value,
) -> Result<SubagentSpec> {
    let store = params.materials.store.clone();
    let spawn = AgentSpawnTool {
        parent_permission: SharedPermission::new(parent_permission, EnabledPermissions::ALL),
        tool_builder_params: params.on_provider(Arc::new(
            meka_provider::mock::MockProvider::from_rounds(vec![text_round("done")]),
        )),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let output = spawn
        .execute(
            input,
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await?;
    let text = output.text_content();
    let agent_id: Uuid = text
        .lines()
        .find_map(|line| line.strip_prefix("Agent: "))
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        .unwrap_or_else(|| panic!("no agent id in: {text}"));
    let _ = parent_sid;
    let json = store
        .load_subagent_spec(agent_id)
        .await?
        .expect("a spawned worker has a spec");
    Ok(serde_json::from_str(&json).expect("spec decodes"))
}

/// A worker's row records the profile its parent is *running on*, not the one its parent's row
/// says.
///
/// The sibling of [`a_worker_gauges_against_the_window_its_parent_runs_on_now`]: provider,
/// window and the recorded profile all have to come off the one live cell, not the parent's
/// row.
///
/// The two come apart for as long as a repin that could not take the runtime lock. ACP's
/// `session/set_config_option` moves the row mid-turn and `try_lock`s the runtime; when a turn
/// is in flight that fails, and the agent stays where it was until the next turn. A worker
/// spawned in that window runs on the previous profile and bills its account while its row
/// claims the new one, so a later `agent_followup` on that child would resolve a different
/// account from the one that did the work.
///
/// The row here is deliberately left on `stale-row-profile` while the live profile says
/// `live-profile`, because a test where the two agree cannot tell the fix from the bug.
#[tokio::test]
async fn a_spawned_worker_records_the_profile_its_parent_runs_on_now() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "stale-row-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    params.cells.profile = binding_named(
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("done"),
        ])),
        "live-profile",
    );

    let spawn = AgentSpawnTool {
        parent_permission: SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        tool_builder_params: params,
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let output = spawn
        .execute(
            serde_json::json!({"prompt": "do a thing", "permission": "read"}),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn");
    let text = output.text_content();
    let agent_id: Uuid = text
        .lines()
        .find_map(|line| line.strip_prefix("Agent: "))
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        .unwrap_or_else(|| panic!("no agent id in: {text}"));

    assert_eq!(
        store
            .recorded_profile(agent_id)
            .await
            .expect("read the child's row"),
        Some("live-profile".to_string()),
        "the worker's row must name what it was built on, not what the parent's row still says"
    );
    assert_eq!(
        store
            .recorded_profile(parent_sid)
            .await
            .expect("read the parent's row"),
        Some("stale-row-profile".to_string()),
        "and spawning must not rewrite the parent's own row on the way past"
    );
}

/// A worker's row records the project its parent is on when it is spawned, as its profile
/// is recorded, so its memories file where the parent's do.
#[tokio::test]
async fn a_spawned_worker_records_the_project_its_parent_is_on() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    params.cells.profile = binding_named(
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("done"),
        ])),
        "test-profile",
    );
    params.cells.project = meka_tools::session::SharedProject::new(Some("webdev".to_string()));

    let spawn = AgentSpawnTool {
        parent_permission: SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        tool_builder_params: params,
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let output = spawn
        .execute(
            serde_json::json!({"prompt": "do a thing", "permission": "read"}),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn");
    let text = output.text_content();
    let agent_id: Uuid = text
        .lines()
        .find_map(|line| line.strip_prefix("Agent: "))
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        .unwrap_or_else(|| panic!("no agent id in: {text}"));
    assert_eq!(
        store
            .recorded_project(agent_id)
            .await
            .expect("the child's row"),
        Some("webdev".to_string())
    );
}

/// A follow-up runs the worker in the project its parent is on then, and rewrites its row to
/// say so, as it does for the parent's profile.
#[tokio::test]
async fn a_follow_up_runs_the_worker_in_its_parent_s_current_project_and_records_it() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let provider: Arc<dyn Provider> =
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("first"),
            text_round("second"),
        ]));
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    )
    .on_provider(Arc::clone(&provider));
    params.cells.project = meka_tools::session::SharedProject::new(Some("webdev".to_string()));
    let spawn = AgentSpawnTool {
        parent_permission: SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        tool_builder_params: params.clone(),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let text = spawn
        .execute(
            serde_json::json!({"prompt": "do a thing", "permission": "read"}),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn")
        .text_content();
    let agent_id: Uuid = text
        .lines()
        .find_map(|line| line.strip_prefix("Agent: "))
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        .unwrap_or_else(|| panic!("no agent id in: {text}"));
    assert_eq!(
        store.recorded_project(agent_id).await.expect("row"),
        Some("webdev".to_string())
    );

    // The parent moves; the shared cell is what the follow-up reads.
    params.cells.project.set(Some("movie".to_string()));
    let followup = agent_followup_for_test(
        SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        params,
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    let second = followup
        .execute(
            serde_json::json!({"id": agent_id.to_string(), "prompt": "and then?"}),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("follow-up")
        .text_content();
    assert!(second.contains("second"), "{second}");
    assert_eq!(
        store.recorded_project(agent_id).await.expect("row"),
        Some("movie".to_string()),
        "the row follows the parent, as it does for the profile"
    );
}

/// The sibling of the test above, on the follow-up door.
///
/// `build_subagent` takes the parent's live profile for a follow-up exactly as it does for a
/// spawn, so unless the follow-up writes it down too, a worker spawned on `first-profile` and
/// followed up after a `/profile` switch runs on and bills `second-profile` while its row still
/// says `first-profile`: a session whose turns do not run on the profile its row names, which
/// Meka otherwise forbids.
///
/// The switch between the two calls is the whole point; a test where the profile never moves
/// passes with the write deleted.
#[tokio::test]
async fn a_followed_up_worker_records_the_profile_it_is_now_running_on() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "first-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    params.cells.profile = binding_named(
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("spawned"),
            text_round("followed up"),
        ])),
        "first-profile",
    );

    let spawn = AgentSpawnTool {
        parent_permission: SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        tool_builder_params: params.clone(),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let output = spawn
        .execute(
            serde_json::json!({"prompt": "do a thing", "permission": "read"}),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn");
    let text = output.text_content();
    let agent_id: Uuid = text
        .lines()
        .find_map(|line| line.strip_prefix("Agent: "))
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        .unwrap_or_else(|| panic!("no agent id in: {text}"));

    // What `/profile`, `PATCH /v1/sessions/{id}` and ACP's `session/set_config_option` all
    // leave behind: the cell `build_subagent` reads now names a different profile.
    params.cells.profile = binding_named(
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("followed up"),
        ])),
        "second-profile",
    );

    let followup = agent_followup_for_test(
        SharedPermission::new(Permission::Read, EnabledPermissions::ALL),
        params,
        InFlightFollowups::default(),
    );
    followup
        .execute(
            serde_json::json!({"id": agent_id.to_string(), "prompt": "again"}),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("follow up");

    assert_eq!(
        store
            .recorded_profile(agent_id)
            .await
            .expect("read the worker's row"),
        Some("second-profile".to_string()),
        "a follow-up runs the worker on the parent's profile now, so the row has to say so"
    );
}

/// A worker starts with nothing it was not given. Both grants default to the restrictive end,
/// so a parent that never considers the question produces a clean slate rather than a copy of
/// itself.
#[tokio::test]
async fn grants_default_to_nothing() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_for_test(
        store,
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );

    let spec = spawn_and_read_spec(
        params,
        Permission::Unrestricted,
        parent_sid,
        serde_json::json!({ "prompt": "go" }),
    )
    .await
    .expect("spawn");
    assert_eq!(spec.memory, MemoryAccess::None);
    assert_eq!(spec.instructions, InstructionAccess::None);
}

/// And gets exactly what it was given when the parent asks.
#[tokio::test]
async fn grants_are_recorded_when_asked_for() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_for_test(
        store,
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );

    let spec = spawn_and_read_spec(
        params,
        Permission::Unrestricted,
        parent_sid,
        serde_json::json!({ "prompt": "go", "memory": "read", "instructions": "inherit" }),
    )
    .await
    .expect("spawn");
    assert_eq!(spec.memory, MemoryAccess::Read);
    assert_eq!(spec.instructions, InstructionAccess::Inherit);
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

    let error = spawn_and_read_spec(
        params,
        Permission::Unrestricted,
        parent_sid,
        serde_json::json!({ "prompt": "go", "memory": "write" }),
    )
    .await
    .expect_err("write is not grantable");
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

/// A worker cannot hand a grandchild more than it holds. Memory clamps against the spawning
/// agent's own level; instructions clamp against whether it has the text at all.
#[tokio::test]
async fn a_worker_cannot_grant_more_than_it_holds() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store,
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    // Stand in for a worker that was itself granted nothing: no memory, and no copy of the
    // instructions to pass on. This is exactly what `build_subagent` hands a nested
    // `AgentSpawnTool`.
    params.memory_access = MemoryAccess::None;
    params.parent_options.user_instructions = None;

    let spec = spawn_and_read_spec(
        params,
        Permission::Unrestricted,
        parent_sid,
        serde_json::json!({ "prompt": "go", "memory": "read", "instructions": "inherit" }),
    )
    .await
    .expect("spawn");
    assert_eq!(
        spec.memory,
        MemoryAccess::None,
        "a worker with no memory cannot grant read"
    );
    assert_eq!(
        spec.instructions,
        InstructionAccess::None,
        "and one with no instructions cannot pass them on"
    );
}

/// The same clamp, but through `build_subagent` rather than a hand-built `ToolBuilderParams`.
///
/// A worker granted nothing spawns a grandchild and asks for everything. Written this way
/// because the clamp is only as good as the params the nested `AgentSpawnTool` is handed, and a
/// test that sets those params itself would pass even if `build_subagent` set them wrong.
#[tokio::test]
async fn a_worker_granted_nothing_cannot_grant_its_own_child_anything() {
    use meka_provider::mock::{MockEvent, MockStopReason};

    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );

    // Worker turn 1 asks for a grandchild with both grants; then the grandchild runs; then the
    // worker reports. All three drain from the one shared script, in that order.
    let provider: Arc<dyn Provider> =
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "nest-1".into(),
                    name: "agent_spawn".into(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({
                        "prompt": "grandchild task",
                        "memory": "read",
                        "instructions": "inherit",
                    }),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::ToolUse,
                },
            ],
            text_round("grandchild done"),
            text_round("worker done"),
        ]));

    let spawn = AgentSpawnTool {
        parent_permission: SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        tool_builder_params: params.on_provider(provider),
        inherited_scope: ToolScope::default(),
        // Deep enough that the worker gets its own `agent_spawn`.
        remaining_depth: 2,
        absolute_depth: 0,
    };
    // The worker itself is granted nothing, which is the default.
    spawn
        .execute(
            serde_json::json!({ "prompt": "worker task" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn");

    let tree = store.load_session_tree(parent_sid).await.expect("tree");
    assert_eq!(tree.len(), 3, "parent, worker, grandchild");
    let worker = tree
        .iter()
        .find(|row| row.parent_id == Some(parent_sid))
        .expect("worker");
    let grandchild = tree
        .iter()
        .find(|row| row.parent_id == Some(worker.id))
        .expect("the worker really spawned one");

    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(grandchild.id)
            .await
            .expect("load")
            .expect("spec"),
    )
    .expect("decode");
    assert_eq!(
        spec.memory,
        MemoryAccess::None,
        "the worker held no memory, so it had none to grant"
    );
    assert_eq!(
        spec.instructions,
        InstructionAccess::None,
        "and no copy of the instructions to pass on"
    );
}

/// The report handed to a scratchpad must be the report, with no `agent:` header bolted on.
///
/// The redirect is universal and stores the whole result text, so a header would end up inside
/// the entry that `inherit_scratchpad` later hands to another worker, and the model would not
/// even receive the id, since it sees only a reference once the redirect fires.
#[tokio::test]
async fn a_redirected_report_carries_no_agent_header() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    let spawn = AgentSpawnTool {
        parent_permission: SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        tool_builder_params: params.on_provider(Arc::new(
            meka_provider::mock::MockProvider::from_rounds(vec![
                text_round("the findings"),
                text_round("the findings"),
            ]),
        )),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };

    let redirected = spawn
        .execute(
            serde_json::json!({ "prompt": "go", "scratchpad": "findings" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn")
        .text_content();
    assert_eq!(
        redirected.trim(),
        "the findings",
        "a redirected result is the report alone"
    );
    assert!(!redirected.contains("agent:"), "{redirected}");

    // Without the redirect the id leads, which is how a parent reaches the worker again.
    let inline = spawn
        .execute(
            serde_json::json!({ "prompt": "go" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn")
        .text_content();
    assert!(inline.starts_with("Agent: "), "{inline}");
    assert!(inline.contains("the findings"));
}

/// The grant reaches the prompt, and its absence leaves no trace of the section.
#[test]
fn system_prompt_carries_instructions_only_when_granted() {
    let ungranted = crate::runtime::children::build_subagent_system_prompt(
        meka_agent::prompt::SystemPromptInputs::for_test(false, None),
        &meka_agent::prompt::AvailableTools::default(),
        &[],
    );
    assert!(!ungranted.contains("Standing instructions"));

    let granted = crate::runtime::children::build_subagent_system_prompt(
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
        !crate::runtime::children::build_subagent_system_prompt(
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
    let spawn = |params: ToolBuilderParams| AgentSpawnTool {
        parent_permission: SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        tool_builder_params: params.on_provider(Arc::new(
            meka_provider::mock::MockProvider::from_rounds(Vec::new()),
        )),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };

    let permitted = ToolRegistry::new();
    register_subagent_tools(&permitted, spawn(params.clone())).expect("register");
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
    register_subagent_tools(&filtered, spawn(params)).expect("register");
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
    let registry = ToolRegistry::new();
    register_subagent_tools(&registry, AgentSpawnTool {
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

/// A worker at work in a session of the runtime refuses its delete as a turn in flight, which
/// reads as the worker still running, as a held lock does.
#[tokio::test]
async fn a_delete_refused_as_a_turn_in_flight_says_the_worker_is_still_running() {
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

        async fn delete(&self, _parent: &ToolBuilderParams, _child: Uuid) -> Result<()> {
            Err(MekaError::TurnInFlight {
                doing: "delete the session",
            })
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
    let (reports, _unread) = crate::runtime::sink::Sink::channel();
    let asking = crate::runtime::prompt::Asking::new(
        reports,
        crate::runtime::prompt::ClientAnswers::default(),
        Arc::default(),
    );
    let children = crate::runtime::tree::SessionChildren::new(
        crate::runtime::process::WeakRuntime::gone_for_test(),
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
            .save_event(child, &event, Some(turn))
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

    let spawn = AgentSpawnTool {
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

    let spawn = AgentSpawnTool {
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

/// A session may only drive its own workers. This also covers a forked parent, whose copied
/// conversation names children that are still linked to the original session.
/// The text blocks of the last user message of a request, in order.
fn last_user_text_blocks(request: &[meka_base::conversation::Message]) -> Vec<String> {
    request
        .iter()
        .rev()
        .find(|message| message.role == meka_base::conversation::Role::User)
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    meka_base::conversation::ContentBlock::Text { text, .. }
                    | meka_base::conversation::ContentBlock::Inbox { text, .. } => {
                        Some(text.clone())
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A steer written to a worker that has finished waits in its inbox; the next follow-up's
/// opening carries it after the follow-up's own words, so nothing is stranded.
#[tokio::test]
async fn a_steer_written_after_a_worker_finished_opens_its_next_followup() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent session");
    let parent_session = meka_tools::session::SharedSessionId::new(Some(parent_sid));
    let mock = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        text_round("first answer"),
        text_round("second answer"),
    ]));
    let provider: Arc<dyn Provider> = Arc::clone(&mock) as Arc<dyn Provider>;
    let params = params_for_test(store.clone(), parent_session.clone());
    let permission = SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL);

    let spawn = AgentSpawnTool {
        parent_permission: permission.clone(),
        tool_builder_params: params.clone().on_provider(Arc::clone(&provider)),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let text = spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "permission": "read" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds")
        .text_content();
    let agent_id: Uuid = text
        .lines()
        .find_map(|line| line.strip_prefix("Agent: "))
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        .unwrap_or_else(|| panic!("spawn must return a usable agent id, got: {text}"));

    let steer = agent_steer_for_test(params.clone());
    let queued = steer
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "message": "check the dates too" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("steer succeeds")
        .text_content();
    assert!(queued.contains("Queued for sub-agent"), "{queued}");
    assert_eq!(
        store
            .inbox_store()
            .list_open(agent_id)
            .await
            .expect("list")
            .len(),
        1,
        "the message waits in the worker's inbox"
    );

    let followup = agent_followup_for_test(
        permission,
        params.clone().on_provider(Arc::clone(&provider)),
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    );
    followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "and then?" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("followup succeeds");

    let requests = mock.completions();
    let blocks = last_user_text_blocks(&requests[1]);
    assert_eq!(blocks.len(), 2, "the words, then the steer: {blocks:?}");
    assert_eq!(blocks[0], "and then?");
    assert!(
        blocks[1].starts_with("[Message from your parent agent, arrived ")
            && blocks[1].ends_with("]\ncheck the dates too"),
        "{}",
        blocks[1]
    );
    assert!(
        store
            .inbox_store()
            .list_open(agent_id)
            .await
            .expect("list")
            .is_empty(),
        "the follow-up's accepted request delivered it"
    );
}

/// A steer written while the worker runs lands at its next round boundary, after that
/// round's tool results, without the parent waiting for anything.
#[tokio::test]
async fn a_steer_written_while_a_worker_runs_lands_after_its_next_round() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent session");
    let parent_session = meka_tools::session::SharedSessionId::new(Some(parent_sid));
    // The worker's first round holds until the steer is written, so its tool runs after it;
    // the boundary after that tool is where the steer lands.
    let steer_written = CancellationToken::new();
    let mock = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        vec![
            meka_provider::mock::MockEvent::Hold {
                gate: steer_written.clone(),
            },
            meka_provider::mock::MockEvent::ToolUseStart {
                id: "call-0".to_string(),
                name: "does_not_exist".to_string(),
            },
            meka_provider::mock::MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            meka_provider::mock::MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::ToolUse,
            },
        ],
        text_round("done"),
    ]));
    let provider: Arc<dyn Provider> = Arc::clone(&mock) as Arc<dyn Provider>;
    let mut params = params_for_test(store.clone(), parent_session.clone());
    params.parent_options.streaming = true;

    let spawn = AgentSpawnTool {
        parent_permission: SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        tool_builder_params: params.clone().on_provider(Arc::clone(&provider)),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let running = tokio::spawn(async move {
        spawn
            .execute(
                serde_json::json!({ "prompt": "look into it", "permission": "read" }),
                meka_tools::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("spawn succeeds")
            .text_content()
    });

    // The worker's row exists before its turn runs, which is when the parent can name it.
    let mut child = None;
    for _ in 0..250 {
        let tree = store.load_session_tree(parent_sid).await.expect("tree");
        child = tree
            .iter()
            .find(|row| row.parent_id == Some(parent_sid))
            .map(|row| row.id);
        if child.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let child = child.expect("the worker's row appears while it runs");
    // The row is there before the worker's turn opens, and a steer written ahead of the
    // opening is part of it, which no round boundary then carries. So the steer waits for the
    // first request to be out, where the gate holds it.
    for _ in 0..250 {
        if !mock.streams().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(mock.streams().len(), 1, "the worker's first request is out");
    let steer = agent_steer_for_test(params.clone());
    steer
        .execute(
            serde_json::json!({ "id": child.to_string(), "message": "narrow it to 2026" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("steer succeeds");
    steer_written.cancel();

    let text = running.await.expect("the spawn task");
    assert!(text.contains("done"), "{text}");
    let requests = mock.streams();
    assert_eq!(requests.len(), 2, "the tool round and the request after it");
    let boundary = requests[1]
        .messages
        .last()
        .expect("the second request ends on the round's results");
    assert!(
        matches!(
            boundary.content.first(),
            Some(meka_base::conversation::ContentBlock::ToolResult { .. })
        ),
        "the results lead the message: {boundary:?}"
    );
    let blocks = last_user_text_blocks(&requests[1].messages);
    assert_eq!(blocks.len(), 1, "one steer, one block: {blocks:?}");
    assert!(
        blocks[0].contains("while you were working]\nnarrow it to 2026"),
        "{}",
        blocks[0]
    );
}

/// With `interrupt`, the parent does not wait for the worker's current answer either: the
/// stream is cut, what had streamed stays as the worker's answer so far, and the message is
/// the next thing the worker reads, all inside the worker's one turn.
#[tokio::test]
async fn an_interrupt_from_the_parent_cuts_the_answer_a_worker_is_writing() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent session");
    let parent_session = meka_tools::session::SharedSessionId::new(Some(parent_sid));
    let mock = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        vec![
            meka_provider::mock::MockEvent::Text {
                text: "half of the report".to_string(),
            },
            meka_provider::mock::MockEvent::Sleep { ms: 5000 },
            meka_provider::mock::MockEvent::Text {
                text: " and the rest, never sent".to_string(),
            },
            meka_provider::mock::MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::EndTurn,
            },
        ],
        text_round("done"),
    ]));
    let provider: Arc<dyn Provider> = Arc::clone(&mock) as Arc<dyn Provider>;
    let mut params = params_for_test(store.clone(), parent_session.clone());
    params.parent_options.streaming = true;

    let spawn = AgentSpawnTool {
        parent_permission: SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        tool_builder_params: params.clone().on_provider(Arc::clone(&provider)),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let running = tokio::spawn(async move {
        spawn
            .execute(
                serde_json::json!({ "prompt": "write the report", "permission": "read" }),
                meka_tools::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("spawn succeeds")
            .text_content()
    });

    let mut child = None;
    for _ in 0..250 {
        let tree = store.load_session_tree(parent_sid).await.expect("tree");
        child = tree
            .iter()
            .find(|row| row.parent_id == Some(parent_sid))
            .map(|row| row.id);
        if child.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let child = child.expect("the worker's row appears while it runs");
    // Past the first text, so there is an answer under way to cut.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let steer = agent_steer_for_test(params.clone());
    let queued = steer
        .execute(
            serde_json::json!({
                "id": child.to_string(),
                "message": "stop, summarize instead",
                "interrupt": true
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("steer succeeds")
        .text_content();
    assert!(
        queued.contains("stops the answer it is writing"),
        "{queued}"
    );
    let cut_at = std::time::Instant::now();

    let text = running.await.expect("the spawn task");
    assert!(text.contains("done"), "{text}");
    assert!(
        cut_at.elapsed() < std::time::Duration::from_secs(3),
        "the worker did not wait out its stalled answer: {:?}",
        cut_at.elapsed()
    );
    let requests = mock.streams();
    assert_eq!(requests.len(), 2, "the cut request and the one after it");
    let tail = &requests[1].messages;
    let partial = &tail[tail.len() - 2];
    assert_eq!(partial.role, meka_base::conversation::Role::Assistant);
    assert_eq!(partial.text_content(), "half of the report");
    let blocks = last_user_text_blocks(tail);
    assert_eq!(
        blocks.len(),
        1,
        "the message is the next thing it reads: {blocks:?}"
    );
    assert!(
        blocks[0].starts_with("[Message from your parent agent, arrived ")
            && blocks[0].contains("while you were working]\nstop, summarize instead"),
        "{}",
        blocks[0]
    );
    assert!(
        store
            .inbox_store()
            .list_open(child)
            .await
            .expect("list")
            .is_empty(),
        "the request after the cut delivered it"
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

    let followup = agent_followup_for_test(
        SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        params.clone().on_provider(provider),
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

/// A worker spawned before the spec column existed has no recorded terms. Refuse rather than
/// rebuild it from the parent, which is exactly the escalation the spec exists to prevent.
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
    let followup = agent_followup_for_test(
        SharedPermission::new(Permission::Unrestricted, EnabledPermissions::ALL),
        params_for_test(
            store,
            meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        )
        .on_provider(provider),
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

fn spawn_tool_for(params: ToolBuilderParams, provider: Arc<dyn Provider>) -> AgentSpawnTool {
    AgentSpawnTool {
        parent_permission: params.cells.permission.clone(),
        tool_builder_params: params.on_provider(provider),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    }
}

fn followup_tool_for(
    params: ToolBuilderParams,
    provider: Arc<dyn Provider>,
) -> impl Tool + meka_tools::Detachable {
    agent_followup_for_test(
        params.cells.permission.clone(),
        params.on_provider(provider),
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    )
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
    let open = spawn_tool_for(
        params_with_profile_choice(
            store.clone(),
            meka_tools::session::SharedSessionId::new(None),
            Arc::clone(&provider),
        ),
        Arc::clone(&provider),
    );
    assert_eq!(
        open.definition().parameters["properties"]["profile"]["enum"],
        serde_json::json!(["other", "test-profile"])
    );
    let closed = spawn_tool_for(
        params_for_test(store, meka_tools::session::SharedSessionId::new(None)),
        provider,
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

/// A spawn that names a profile records it on the worker's row and in its spec, and leaves the
/// parent where it was.
#[tokio::test]
async fn a_chosen_profile_is_recorded_on_the_row_and_in_the_spec() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let provider: Arc<dyn Provider> = mock(vec![text_round("done on the other profile")]);
    let params = params_with_profile_choice(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Arc::clone(&provider),
    );
    let spawn = spawn_tool_for(params, provider);
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "profile": "other" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());

    assert_eq!(
        store
            .recorded_profile(agent_id)
            .await
            .expect("row")
            .as_deref(),
        Some("other"),
        "the row is the billing record"
    );
    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(agent_id)
            .await
            .expect("load spec")
            .expect("a worker has a spec"),
    )
    .expect("decode");
    assert_eq!(
        spec.profile.as_deref(),
        Some("other"),
        "the spec carries the choice for every follow-up"
    );
    assert_eq!(
        store
            .recorded_profile(parent_sid)
            .await
            .expect("row")
            .as_deref(),
        Some("test-profile"),
        "the parent stays where it was"
    );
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
    let spawn = spawn_tool_for(params, mock(vec![text_round("never runs")]));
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

/// A name the installation does not configure is refused ahead of the row, with the text every
/// other door gives an unknown profile.
#[tokio::test]
async fn an_unconfigured_profile_is_refused_before_the_row() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let provider: Arc<dyn Provider> = mock(vec![text_round("never runs")]);
    let params = params_with_profile_choice(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Arc::clone(&provider),
    );
    let spawn = spawn_tool_for(params, provider);
    let error = spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "profile": "missing" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("an unconfigured profile is refused");
    assert!(error.to_string().contains("missing"), "{error}");
    assert!(
        only_the_parent(&store, parent_sid).await,
        "a refused spawn must leave no child row behind"
    );
}

/// A worker spawned with a profile is rebuilt on it by every follow-up, whatever its parent
/// runs on by then, and its row stays on it; one spawned without keeps following the
/// parent, which the follow-up tests above pin.
#[tokio::test]
async fn a_pinned_worker_keeps_its_profile_on_followup() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let parent_session = meka_tools::session::SharedSessionId::new(Some(parent_sid));
    let provider: Arc<dyn Provider> = mock(vec![
        text_round("first answer"),
        text_round("second answer"),
    ]);
    let params = params_with_profile_choice(store.clone(), parent_session, Arc::clone(&provider));
    let spawn = spawn_tool_for(params.clone(), Arc::clone(&provider));
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "profile": "other" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());

    // The parent runs on `test-profile`, which is what an unpinned worker would be moved to.
    let followup = followup_tool_for(params, provider);
    let output = followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "carry on" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the follow-up runs");
    assert!(output.text_content().contains("second answer"));
    assert_eq!(
        store
            .recorded_profile(agent_id)
            .await
            .expect("row")
            .as_deref(),
        Some("other"),
        "a pinned worker's row does not follow the parent"
    );
}

/// The same rule at every depth: a pinned worker's own child, spawned without a choice, runs on
/// the pinned profile rather than on what the root runs on, so the choice holds through the
/// subtree.
#[tokio::test]
async fn a_pinned_workers_child_defaults_to_the_pinned_profile() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    // The mock serves every agent in call order: the worker asks for a child, the child
    // answers, the worker reports.
    let provider: Arc<dyn Provider> = mock(vec![
        vec![
            meka_provider::mock::MockEvent::ToolUseStart {
                id: "call-1".into(),
                name: "agent_spawn".into(),
            },
            meka_provider::mock::MockEvent::ToolUseEnd {
                input: serde_json::json!({ "prompt": "the smaller task" }),
            },
            meka_provider::mock::MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::ToolUse,
            },
        ],
        text_round("the child's answer"),
        text_round("the worker's report"),
    ]);
    let params = params_with_profile_choice(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Arc::clone(&provider),
    );
    let spawn = AgentSpawnTool {
        // Room for one more level, so the worker holds an `agent_spawn` of its own.
        remaining_depth: 2,
        ..spawn_tool_for(params, provider)
    };
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "profile": "other" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let worker = agent_id_in(&output.text_content());

    let tree = store.load_session_tree(parent_sid).await.expect("tree");
    let grandchild = tree
        .iter()
        .find(|row| row.parent_id == Some(worker))
        .unwrap_or_else(|| panic!("the worker must have spawned a child: {output:?}"));
    assert_eq!(
        store
            .recorded_profile(grandchild.id)
            .await
            .expect("row")
            .as_deref(),
        Some("other"),
        "a pinned worker's child runs on the pinned profile"
    );
}

/// [`followup_tool_for`], with the parent running on `profile` rather than `test-profile`: the
/// switch a `/profile` between the spawn and the follow-up makes.
fn followup_tool_on(
    mut params: ToolBuilderParams,
    provider: Arc<dyn Provider>,
    profile: &str,
) -> impl Tool {
    params.cells.profile = binding_named(provider, profile);
    agent_followup_for_test(
        params.cells.permission.clone(),
        params,
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
    )
}

/// One spawn with `input`, returning the worker's id.
async fn spawned(spawn: &AgentSpawnTool, input: serde_json::Value) -> Uuid {
    let output = spawn
        .execute(
            input,
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    agent_id_in(&output.text_content())
}

/// One follow-up on `agent_id`, returning what the worker said.
async fn followed_up(followup: &impl Tool, agent_id: Uuid) -> String {
    followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "carry on" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the follow-up runs")
        .text_content()
}

async fn row_profile(store: &Store, id: Uuid) -> Option<String> {
    store.recorded_profile(id).await.expect("read the row")
}

/// The parent switches profile after spawning two workers. The one it pinned, even to the
/// profile the parent was on at the time, stays; the one it left unpinned follows.
#[tokio::test]
async fn after_the_parent_switches_a_pinned_worker_stays_and_an_unpinned_one_follows() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let provider: Arc<dyn Provider> = mock(vec![
        text_round("pinned spawned"),
        text_round("unpinned spawned"),
        text_round("pinned followed"),
        text_round("unpinned followed"),
    ]);
    let params = params_with_profile_choice(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Arc::clone(&provider),
    );
    let spawn = spawn_tool_for(params.clone(), Arc::clone(&provider));
    let pinned = spawned(
        &spawn,
        serde_json::json!({ "prompt": "hold still", "profile": "test-profile" }),
    )
    .await;
    let unpinned = spawned(&spawn, serde_json::json!({ "prompt": "come along" })).await;
    assert_eq!(
        row_profile(&store, pinned).await.as_deref(),
        Some("test-profile")
    );
    assert_eq!(
        row_profile(&store, unpinned).await.as_deref(),
        Some("test-profile")
    );

    // `/profile other` in the parent.
    let followup = followup_tool_on(params, provider, "other");
    followed_up(&followup, pinned).await;
    followed_up(&followup, unpinned).await;
    assert_eq!(
        row_profile(&store, pinned).await.as_deref(),
        Some("test-profile"),
        "a pinned worker stays where its spawn put it"
    );
    assert_eq!(
        row_profile(&store, unpinned).await.as_deref(),
        Some("other"),
        "an unpinned worker follows the parent"
    );
}

/// A session runs on the profile its row names. When an explicit act (an import onto another
/// profile) moves a pinned worker's row, the next follow-up runs there and leaves the row
/// there, rather than dragging it back to the name the spawn recorded.
#[tokio::test]
async fn a_pinned_workers_row_moved_by_an_explicit_act_is_where_it_runs() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let provider: Arc<dyn Provider> = mock(vec![text_round("spawned"), text_round("followed")]);
    let params = params_with_profile_choice(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Arc::clone(&provider),
    );
    let spawn = spawn_tool_for(params.clone(), Arc::clone(&provider));
    let worker = spawned(
        &spawn,
        serde_json::json!({ "prompt": "look into it", "profile": "other" }),
    )
    .await;

    store
        .update_session(worker, meka_store::SessionPatch {
            profile: Some("test-profile".to_string()),
            ..Default::default()
        })
        .await
        .expect("move the row");
    // The parent is on `other` now, so following the parent and reverting to the spec would
    // both land on `other`; only honoring the row lands on `test-profile`.
    let followup = followup_tool_on(params, provider, "other");
    followed_up(&followup, worker).await;
    assert_eq!(
        row_profile(&store, worker).await.as_deref(),
        Some("test-profile"),
        "the row is where the worker runs, and the follow-up leaves it there"
    );
    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(worker)
            .await
            .expect("load spec")
            .expect("a worker has a spec"),
    )
    .expect("decode");
    assert_eq!(
        spec.profile.as_deref(),
        Some("other"),
        "the spec keeps recording the choice the spawn made"
    );
}

/// The pinned profile is removed from the config between the spawn and the follow-up: the
/// follow-up is refused by name, as resuming a root session on a deleted profile is, and the
/// row is left alone rather than moved onto whatever the parent runs on.
#[tokio::test]
async fn a_pinned_profile_gone_from_the_config_refuses_the_followup_and_leaves_the_row() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let provider: Arc<dyn Provider> = mock(vec![text_round("spawned")]);
    let params = params_with_profile_choice(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Arc::clone(&provider),
    );
    let spawn = spawn_tool_for(params.clone(), Arc::clone(&provider));
    let worker = spawned(
        &spawn,
        serde_json::json!({ "prompt": "look into it", "profile": "other" }),
    )
    .await;

    // The operator removes `[profiles.other]` and restarts.
    let mut params = params;
    let providers =
        meka_provider::ProviderRegistry::for_test(store.token_store(), &["test-profile"]);
    providers.install_scripted(Arc::clone(&provider));
    params.materials.providers = Arc::new(providers);
    let followup = followup_tool_for(params, provider);
    let error = followup
        .execute(
            serde_json::json!({ "id": worker.to_string(), "prompt": "carry on" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a profile that is gone refuses the follow-up");
    assert!(error.to_string().contains("other"), "{error}");
    assert_eq!(
        row_profile(&store, worker).await.as_deref(),
        Some("other"),
        "a refused follow-up moves nothing"
    );
}

/// A configured profile whose provider cannot be built (here, an account with no credential)
/// refuses the spawn ahead of the row, like an unconfigured name does.
#[tokio::test]
async fn a_profile_whose_provider_cannot_be_built_is_refused_before_the_row() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    // Configured, but nothing scripted stands in for it and no credential was ever stored.
    params.materials.providers = Arc::new(meka_provider::ProviderRegistry::for_test(
        store.token_store(),
        &["other", "test-profile"],
    ));
    params.materials.subagents.agent_chosen_profile = true;
    let spawn = spawn_tool_for(params, mock(vec![text_round("never runs")]));
    let error = spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "profile": "other" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a provider that cannot be built refuses the spawn");
    assert!(error.to_string().contains("other"), "{error}");
    assert!(
        only_the_parent(&store, parent_sid).await,
        "a refused spawn must leave no child row behind"
    );
}

/// The same choice at every depth: a pinned worker may pin its own child to a third profile,
/// and neither row moves the other.
#[tokio::test]
async fn a_pinned_worker_may_pin_its_own_child_elsewhere() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let provider: Arc<dyn Provider> = mock(vec![
        vec![
            meka_provider::mock::MockEvent::ToolUseStart {
                id: "call-1".into(),
                name: "agent_spawn".into(),
            },
            meka_provider::mock::MockEvent::ToolUseEnd {
                input: serde_json::json!({
                    "prompt": "the smaller task",
                    "profile": "test-profile",
                }),
            },
            meka_provider::mock::MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::ToolUse,
            },
        ],
        text_round("the child's answer"),
        text_round("the worker's report"),
    ]);
    let params = params_with_profile_choice(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Arc::clone(&provider),
    );
    let spawn = AgentSpawnTool {
        remaining_depth: 2,
        ..spawn_tool_for(params, provider)
    };
    let worker = spawned(
        &spawn,
        serde_json::json!({ "prompt": "look into it", "profile": "other" }),
    )
    .await;

    let tree = store.load_session_tree(parent_sid).await.expect("tree");
    let grandchild = tree
        .iter()
        .find(|row| row.parent_id == Some(worker))
        .expect("the worker must have spawned a child");
    assert_eq!(row_profile(&store, worker).await.as_deref(), Some("other"));
    assert_eq!(
        row_profile(&store, grandchild.id).await.as_deref(),
        Some("test-profile"),
        "the grandchild runs where its own spawn call put it"
    );
}

/// An unpinned worker's children follow the root's live profile too: the root switches after
/// the worker exists, and a child the worker spawns on its next follow-up lands on the new
/// profile, as does the worker itself.
#[tokio::test]
async fn an_unpinned_workers_child_follows_the_roots_switch() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let provider: Arc<dyn Provider> = mock(vec![
        text_round("spawned"),
        vec![
            meka_provider::mock::MockEvent::ToolUseStart {
                id: "call-1".into(),
                name: "agent_spawn".into(),
            },
            meka_provider::mock::MockEvent::ToolUseEnd {
                input: serde_json::json!({ "prompt": "the smaller task" }),
            },
            meka_provider::mock::MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::ToolUse,
            },
        ],
        text_round("the child's answer"),
        text_round("the worker's report"),
    ]);
    let params = params_with_profile_choice(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Arc::clone(&provider),
    );
    let spawn = AgentSpawnTool {
        remaining_depth: 2,
        ..spawn_tool_for(params.clone(), Arc::clone(&provider))
    };
    let worker = spawned(&spawn, serde_json::json!({ "prompt": "look into it" })).await;
    assert_eq!(
        row_profile(&store, worker).await.as_deref(),
        Some("test-profile")
    );

    // `/profile other` in the root, then the worker is asked again and delegates.
    let followup = followup_tool_on(params, provider, "other");
    followed_up(&followup, worker).await;
    let tree = store.load_session_tree(parent_sid).await.expect("tree");
    let grandchild = tree
        .iter()
        .find(|row| row.parent_id == Some(worker))
        .expect("the worker must have spawned a child");
    assert_eq!(
        row_profile(&store, worker).await.as_deref(),
        Some("other"),
        "the worker followed the root"
    );
    assert_eq!(
        row_profile(&store, grandchild.id).await.as_deref(),
        Some("other"),
        "and so did the child it spawned afterwards"
    );
}

/// A blank `profile` is "not specified", like every other optional string: the worker follows
/// its parent and nothing is pinned.
#[tokio::test]
async fn a_blank_profile_leaves_the_worker_unpinned() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let provider: Arc<dyn Provider> = mock(vec![text_round("spawned")]);
    let params = params_with_profile_choice(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Arc::clone(&provider),
    );
    let spawn = spawn_tool_for(params, provider);
    let worker = spawned(
        &spawn,
        serde_json::json!({ "prompt": "look into it", "profile": "   " }),
    )
    .await;
    assert_eq!(
        row_profile(&store, worker).await.as_deref(),
        Some("test-profile")
    );
    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(worker)
            .await
            .expect("load spec")
            .expect("a worker has a spec"),
    )
    .expect("decode");
    assert_eq!(spec.profile, None, "blank is not a choice");
}

/// An unpinned worker hands its children the root's *live* handle, not a snapshot taken when
/// the worker was built: the root switches while the worker's turn is under way, and the child
/// the worker spawns during that turn lands on the new profile.
#[tokio::test]
async fn a_root_switch_during_a_workers_turn_reaches_the_child_it_spawns() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    // The worker delegates once, the child answers, the worker reports.
    let provider: Arc<dyn Provider> = mock(vec![
        vec![
            meka_provider::mock::MockEvent::ToolUseStart {
                id: "call-1".into(),
                name: "agent_spawn".into(),
            },
            meka_provider::mock::MockEvent::ToolUseEnd {
                input: serde_json::json!({ "prompt": "the smaller task" }),
            },
            meka_provider::mock::MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::ToolUse,
            },
        ],
        text_round("the child's answer"),
        text_round("the worker's report"),
    ]);
    let params = params_with_profile_choice(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Arc::clone(&provider),
    )
    .on_provider(Arc::clone(&provider));
    let mut spec = spec_for_test(Permission::Read);
    spec.inherited_scratchpad = Vec::new();
    let (worker_id, lock) = store
        .create_child_session_for_test(
            parent_sid,
            None,
            Vec::new(),
            Some(serde_json::to_string(&spec).expect("encode the spec")),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("child row");
    let _lock = lock.expect("the spawn's own claim");
    let worker = crate::runtime::children::build_subagent(
        &params,
        &spec,
        crate::runtime::children::WorkerPlacement {
            workspace: WorkerWorkspace {
                cwd: meka_base::workspace::cwd_for_test(),
                roots: meka_base::workspace::roots_for_test(),
                read_only_roots: meka_base::workspace::SharedRoots::default(),
                read_boundary: meka_base::workspace::ReadBoundary::unconfined(
                    &meka_base::paths::Directories::new(None, None),
                ),
                network: meka_base::config::Network::Host,
            },
            binding: params.cells.profile.current(),
        },
        parent_sid,
        worker_id,
        "agent_spawn",
        &meka_tools::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("build the worker");

    // `/profile other` in the root, after the worker exists and before it delegates.
    params
        .cells
        .profile
        .store(&binding_named(Arc::clone(&provider), "other").current());
    let mut messages = meka_base::conversation::Conversation::new();
    worker
        .run_turn(
            &mut messages,
            meka_agent::TurnInput::from_parts("look into it".to_string(), Vec::new())
                .expect("a prompt"),
            meka_agent::TurnCancellation::new(),
        )
        .await
        .expect("the worker's turn runs");

    let tree = store.load_session_tree(parent_sid).await.expect("tree");
    let grandchild = tree
        .iter()
        .find(|row| row.parent_id == Some(worker_id))
        .expect("the worker must have spawned a child");
    assert_eq!(
        row_profile(&store, grandchild.id).await.as_deref(),
        Some("other"),
        "the child took the root's live profile, not the worker's snapshot"
    );
}

/// One round in which the worker writes `content` to `path` through `file_write`.
fn write_file_round(
    id: &str,
    path: &std::path::Path,
    content: &str,
) -> Vec<meka_provider::mock::MockEvent> {
    vec![
        meka_provider::mock::MockEvent::ToolUseStart {
            id: id.to_string(),
            name: "file_write".to_string(),
        },
        meka_provider::mock::MockEvent::ToolUseEnd {
            input: serde_json::json!({ "path": path.to_string_lossy(), "content": content }),
        },
        meka_provider::mock::MockEvent::MessageEnd {
            stop_reason: meka_provider::mock::MockStopReason::ToolUse,
        },
    ]
}

fn read_file_round(id: &str, path: &std::path::Path) -> Vec<meka_provider::mock::MockEvent> {
    vec![
        meka_provider::mock::MockEvent::ToolUseStart {
            id: id.to_string(),
            name: "file_read".to_string(),
        },
        meka_provider::mock::MockEvent::ToolUseEnd {
            input: serde_json::json!({ "path": path.to_string_lossy() }),
        },
        meka_provider::mock::MockEvent::MessageEnd {
            stop_reason: meka_provider::mock::MockStopReason::ToolUse,
        },
    ]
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

fn agent_id_in(text: &str) -> Uuid {
    text.lines()
        .find_map(|line| line.strip_prefix("Agent: "))
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        .unwrap_or_else(|| panic!("spawn must return a usable agent id, got: {text}"))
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

/// The directories the scope tests share: a parent working in `work`, two
/// candidate roots under it, and one beside it that the parent's workspace does not contain.
struct Workspaces {
    _temp: tempfile::TempDir,
    work: PathBuf,
    sub: PathBuf,
    extra: PathBuf,
    elsewhere: PathBuf,
}

fn workspaces() -> Workspaces {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = meka_base::workspace::canonical_for_test(temp.path());
    let work = base.join("work");
    let sub = work.join("sub");
    let extra = work.join("extra");
    let elsewhere = base.join("elsewhere");
    for directory in [&sub, &extra, &elsewhere] {
        std::fs::create_dir_all(directory).expect("dirs");
    }
    Workspaces {
        _temp: temp,
        work,
        sub,
        extra,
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
    let spawn = spawn_tool_for(params, mock(vec![text_round("never runs")]));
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

/// The feature end to end: a `workspace` parent hands a worker a working directory and a
/// second workspace directory inside its own workspace, and the worker writes under those and
/// nowhere else: not beside them in the parent's directory, and not under a directory the
/// parent holds and did not pass on. Its environment context says where it works, the row
/// and the spec both record the scope, and the result opens with it.
#[tokio::test]
async fn a_shaped_worker_writes_under_its_workspace_and_nowhere_else() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Workspace,
        dirs.work.clone(),
    );
    // A root of the parent's own, so a worker that inherited the parent's roots rather than
    // taking the list would be caught reaching it.
    params.cells.roots = SharedRoots::new(vec![dirs.elsewhere.clone()]);
    let inside = dirs.sub.join("inside.txt");
    let also = dirs.extra.join("also.txt");
    let beside = dirs.work.join("beside.txt");
    let leak = dirs.elsewhere.join("leak.txt");
    let provider = mock(vec![
        write_file_round("call-1", &inside, "in"),
        write_file_round("call-2", &also, "also"),
        write_file_round("call-3", &beside, "beside"),
        write_file_round("call-4", &leak, "leak"),
        text_round("done"),
    ]);
    let spawn = spawn_tool_for(params, Arc::clone(&provider) as Arc<dyn Provider>);
    let output = spawn
        .execute(
            serde_json::json!({
                "prompt": "write",
                "working_directory": dirs.sub.to_string_lossy(),
                "additional_workspace_directories": [dirs.extra.to_string_lossy()],
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());

    assert_eq!(
        std::fs::read_to_string(&inside).expect("a write under the first root lands"),
        "in"
    );
    assert_eq!(
        std::fs::read_to_string(&also).expect("a write under the second root lands"),
        "also"
    );
    assert!(
        !beside.exists(),
        "a write beside the roots, inside the parent's own workspace, must be refused"
    );
    assert!(
        !leak.exists(),
        "a root the parent holds but did not pass on is outside the worker's boundary"
    );
    let transcript = format!("{:?}", store.load_events(agent_id).await.expect("events"));
    assert!(
        transcript.contains("outside the workspace"),
        "the worker must have been told why: {transcript}"
    );

    // What the worker was told about its workspace on its first turn: its own directory and
    // roots, and nothing of the parent's.
    // The text as the worker read it, not a `Debug` rendering: that would escape every
    // backslash and no Windows path could match.
    let first_turn = provider
        .completions()
        .first()
        .expect("the worker's first request")
        .iter()
        .map(meka_base::conversation::Message::wire_text)
        .collect::<Vec<_>>()
        .join("\n");
    // The worker names the canonical spelling the acceptor produced, which on Windows differs
    // from the temp directory as created (8.3 short names, verbatim prefixes).
    let canonical = |path: &std::path::Path| {
        meka_base::workspace::accept_cwd(path)
            .expect("the test directory exists")
            .display()
            .to_string()
    };
    let sub = canonical(&dirs.sub);
    let extra = canonical(&dirs.extra);
    let elsewhere = canonical(&dirs.elsewhere);
    assert!(
        first_turn.contains(&format!("Working directory: {sub}")),
        "the first root is the working directory the worker is told about: {first_turn}"
    );
    assert!(
        first_turn.contains(&extra) && !first_turn.contains(&elsewhere),
        "the worker is told its own additional root and not the parent's: {first_turn}"
    );
    // Once, in the turn's own context block. The words the parent hands over used to carry a
    // second copy from before workers ran through the shared turn path.
    assert_eq!(
        first_turn.matches("[Environment context]").count(),
        1,
        "the worker reads its environment once: {first_turn}"
    );

    let row = store
        .load_session_tree(parent_sid)
        .await
        .expect("tree")
        .into_iter()
        .find(|row| row.id == agent_id)
        .expect("the worker's row");
    assert_eq!(
        row.cwd.as_deref(),
        Some(dirs.sub.as_path()),
        "the first root is the worker's working directory"
    );
    assert_eq!(row.additional_roots, vec![dirs.extra.clone()]);
    assert_eq!(row.permission, Some(Permission::Workspace));
    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(agent_id)
            .await
            .expect("load")
            .expect("spec"),
    )
    .expect("decode");
    assert_eq!(
        spec.permission,
        Permission::Workspace,
        "a shaped worker with no `permission` given runs at the parent's level"
    );
    assert_eq!(
        spec.working_directory_for_test().as_deref(),
        Some(dirs.sub.as_path())
    );
    assert_eq!(spec.additional_workspace_directories, vec![
        dirs.extra.clone()
    ]);
    let text = output.text_content();
    assert!(
        text.starts_with(&format!(
            "Agent: {agent_id}\nPermission: workspace\nWorking directory: {}\nAdditional \
                 workspace directories:\n  {}\n",
            dirs.sub.display(),
            dirs.extra.display()
        )),
        "the result opens with the scope the worker holds: {text}"
    );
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

/// `unrestricted` is confined by nothing, so a list beside it, asked for or inherited, is a
/// contradiction rather than a worker that silently runs at one or the other; a working
/// directory alone is where the worker starts.
#[tokio::test]
async fn a_list_beside_an_unrestricted_level_is_refused() {
    let dirs = workspaces();
    for input in [
        serde_json::json!({
            "prompt": "write",
            "permission": "unrestricted",
            "working_directory": dirs.work.to_string_lossy(),
            "additional_workspace_directories": [dirs.sub.to_string_lossy()],
        }),
        serde_json::json!({
            "prompt": "read",
            "working_directory": ".",
            "additional_readable_directories": [dirs.sub.to_string_lossy()],
        }),
    ] {
        let refusal = refused_spawn(Permission::Unrestricted, dirs.work.clone(), input).await;
        assert!(refusal.contains("name a lower level"), "{refusal}");
    }

    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Unrestricted,
        dirs.work.clone(),
    );
    let spawn = spawn_tool_for(params, mock(vec![text_round("done")]));
    let output = spawn
        .execute(
            serde_json::json!({
                "prompt": "look",
                "working_directory": dirs.elsewhere.to_string_lossy(),
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a working directory alone places an unrestricted worker");
    let agent_id = agent_id_in(&output.text_content());
    let row = store
        .load_session_tree(parent_sid)
        .await
        .expect("tree")
        .into_iter()
        .find(|row| row.id == agent_id)
        .expect("the worker's row");
    assert_eq!(row.cwd.as_deref(), Some(dirs.elsewhere.as_path()));
    assert_eq!(row.permission, Some(Permission::Unrestricted));
}

/// An empty list counts as absent, so a call carrying one is a bare spawn; a list that names
/// something beside no working directory is refused with the remedy, before any row; and a
/// list with an entry that is not a string is refused rather than read as empty, since empty
/// beside no working directory would be a bare spawn with the parent's whole scope.
#[tokio::test]
async fn an_empty_list_counts_as_absent_and_a_list_needs_a_working_directory() {
    let dirs = workspaces();
    let refusal = refused_spawn(
        Permission::Workspace,
        dirs.work.clone(),
        serde_json::json!({
            "prompt": "read",
            "additional_readable_directories": [dirs.elsewhere.to_string_lossy()],
        }),
    )
    .await;
    assert!(
        refusal.contains("name `working_directory`") && refusal.contains("\".\""),
        "{refusal}"
    );
    let refusal = refused_spawn(
        Permission::Workspace,
        dirs.work.clone(),
        serde_json::json!({
            "prompt": "read",
            "additional_readable_directories": [{"path": dirs.elsewhere.to_string_lossy()}],
        }),
    )
    .await;
    assert!(
        refusal.contains("must be a string"),
        "a malformed list is refused, never read as a bare spawn: {refusal}"
    );

    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Workspace,
        dirs.work.clone(),
    );
    let spawn = spawn_tool_for(params, mock(vec![text_round("done")]));
    let output = spawn
        .execute(
            serde_json::json!({
                "prompt": "look",
                "additional_workspace_directories": [],
                "additional_readable_directories": [],
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("empty lists are a bare spawn");
    let agent_id = agent_id_in(&output.text_content());
    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(agent_id)
            .await
            .expect("load")
            .expect("spec"),
    )
    .expect("decode");
    assert_eq!(spec.stated_scope_for_test().expect("readable"), None);
}

/// An `unrestricted` parent may write anywhere, so it may place a worker in a directory its
/// own working directory does not contain; asked for `workspace`, the worker is confined to
/// that directory.
#[tokio::test]
async fn an_unrestricted_parent_may_place_a_worker_outside_its_own_directory() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Unrestricted,
        dirs.work.clone(),
    );
    let inside = dirs.elsewhere.join("out.txt");
    let beside = dirs.work.join("beside.txt");
    let spawn = spawn_tool_for(
        params,
        mock(vec![
            write_file_round("call-1", &inside, "out"),
            write_file_round("call-2", &beside, "beside"),
            text_round("done"),
        ]),
    );
    let output = spawn
        .execute(
            serde_json::json!({
                "prompt": "write",
                "permission": "workspace",
                "working_directory": dirs.elsewhere.to_string_lossy(),
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());

    assert_eq!(
        std::fs::read_to_string(&inside).expect("the named directory is writable"),
        "out"
    );
    assert!(
        !beside.exists(),
        "the parent's own directory is not in the worker's scope"
    );
    let row = store
        .load_session_tree(parent_sid)
        .await
        .expect("tree")
        .into_iter()
        .find(|row| row.id == agent_id)
        .expect("the worker's row");
    assert_eq!(row.cwd.as_deref(), Some(dirs.elsewhere.as_path()));
    assert_eq!(row.permission, Some(Permission::Workspace));
}

/// A relative entry names a directory under the parent's working directory, not the process's.
#[tokio::test]
async fn a_relative_working_directory_resolves_against_the_parents_directory() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Workspace,
        dirs.work.clone(),
    );
    let spawn = spawn_tool_for(params, mock(vec![text_round("done")]));
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "look", "working_directory": "sub" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());
    let row = store
        .load_session_tree(parent_sid)
        .await
        .expect("tree")
        .into_iter()
        .find(|row| row.id == agent_id)
        .expect("the worker's row");
    assert_eq!(row.cwd.as_deref(), Some(dirs.sub.as_path()));
}

/// Spawn a worker placed in `dirs.sub` under a `workspace` parent in `dirs.work` that also
/// holds `dirs.elsewhere` as a workspace directory of its own, for the follow-up tests.
/// Returns the parent's params (whose cells the follow-up shares) and the worker's id.
async fn spawn_bounded_to_sub(store: &Store, dirs: &Workspaces) -> (ToolBuilderParams, Uuid) {
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Workspace,
        dirs.work.clone(),
    );
    params.cells.roots = SharedRoots::new(vec![dirs.elsewhere.clone()]);
    let spawn = spawn_tool_for(params.clone(), mock(vec![text_round("spawned")]));
    let output = spawn
        .execute(
            serde_json::json!({
                "prompt": "wait",
                "working_directory": dirs.sub.to_string_lossy(),
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    (params, agent_id_in(&output.text_content()))
}

/// A follow-up rebuilds a shaped worker from its recorded scope, not from the parent's
/// workspace: it still writes under its directory, and is still refused beside it and under a
/// directory the parent holds.
#[tokio::test]
async fn a_followup_keeps_a_workers_scope() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let (params, agent_id) = spawn_bounded_to_sub(&store, &dirs).await;
    let beside = dirs.work.join("beside.txt");
    let leak = dirs.elsewhere.join("leak.txt");
    let later = dirs.sub.join("later.txt");
    let followup = followup_tool_for(
        params,
        mock(vec![
            write_file_round("call-1", &beside, "beside"),
            write_file_round("call-2", &leak, "leak"),
            write_file_round("call-3", &later, "later"),
            text_round("done"),
        ]),
    );
    followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "write all three" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the follow-up runs");

    assert!(
        !beside.exists(),
        "the parent's directory is still outside the worker's boundary on a follow-up"
    );
    assert!(
        !leak.exists(),
        "and so is a root the parent holds: the bounds come off the spec, not the parent"
    );
    assert_eq!(
        std::fs::read_to_string(&later).expect("the worker's own root is still writable"),
        "later"
    );
    let transcript = format!("{:?}", store.load_events(agent_id).await.expect("events"));
    assert!(transcript.contains("outside the workspace"), "{transcript}");
}

/// The scope is put back through the acceptor against the parent's reach *now*, at the level
/// the worker runs at now. A parent that has moved out from over it is refused rather than
/// resuming a writer it could not spawn today, and the worker's conversation is left alone;
/// one that has dropped to `read` resumes the worker as a reader.
#[tokio::test]
async fn a_followup_on_a_shaped_worker_follows_what_the_parent_can_still_grant() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let (params, agent_id) = spawn_bounded_to_sub(&store, &dirs).await;
    let events_before = store.load_events(agent_id).await.expect("events").len();
    let ask = || serde_json::json!({ "id": agent_id.to_string(), "prompt": "carry on" });

    // The parent `/cd`s to a directory that does not contain the worker's root.
    params.cells.cwd.set(dirs.elsewhere.clone());
    let followup = followup_tool_for(params.clone(), mock(vec![text_round("never runs")]));
    let refusal = followup
        .execute(
            ask(),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a parent whose workspace no longer contains the scope cannot resume")
        .to_string();
    assert!(
        refusal.contains("can no longer grant")
            && refusal.contains("outside this session's workspace"),
        "{refusal}"
    );
    assert_eq!(
        store.load_events(agent_id).await.expect("events").len(),
        events_before,
        "a refusal may not have run a turn"
    );

    // Back over the directory, but dropped to `read`, as `/permission` or Shift+Tab would: the
    // scope is re-admitted at the level the worker runs at now, so the follow-up runs, and
    // the worker that could write its directory can only read it.
    params.cells.cwd.set(dirs.work.clone());
    params.cells.permission.set_unchecked(Permission::Read);
    let later = dirs.sub.join("later.txt");
    let followup = followup_tool_for(
        params,
        mock(vec![
            write_file_round("call-1", &later, "later"),
            text_round("tried"),
        ]),
    );
    let output = followup
        .execute(
            ask(),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a parent dropped to `read` resumes the worker as a reader");
    assert!(
        !later.exists(),
        "the worker's own directory is read-only at `read`"
    );
    assert!(
        output.text_content().contains("Permission: read"),
        "the result says the level the worker ran at: {}",
        output.text_content()
    );
}

/// The two follow-up doors judge a parent's move the same way. A plain worker keeps the
/// directory it was spawned in, and once that directory lies outside the parent's reach at
/// `workspace` the follow-up is refused as a bounded worker's is, rather than writing where the
/// parent itself no longer can. An `unrestricted` parent reaches everywhere and is unaffected.
#[tokio::test]
async fn a_followup_on_a_plain_worker_is_refused_once_the_parent_has_moved_out_from_over_it() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Workspace,
        dirs.work.clone(),
    );
    let spawn = spawn_tool_for(params.clone(), mock(vec![text_round("spawned")]));
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "wait" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());
    let events_before = store.load_events(agent_id).await.expect("events").len();
    let leak = dirs.work.join("leak.txt");
    let ask = || serde_json::json!({ "id": agent_id.to_string(), "prompt": "write it" });

    // The parent `/cd`s to a directory that does not contain the worker's.
    params.cells.cwd.set(dirs.elsewhere.clone());
    let followup = followup_tool_for(
        params.clone(),
        mock(vec![
            write_file_round("call-1", &leak, "leak"),
            text_round("never runs"),
        ]),
    );
    let refusal = followup
        .execute(
            ask(),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a parent that has moved out from over the worker cannot resume it")
        .to_string();
    assert!(
        refusal.contains("can no longer grant")
            && refusal.contains("outside this session's workspace"),
        "{refusal}"
    );
    assert!(
        !leak.exists(),
        "the refused follow-up must not have written"
    );
    assert_eq!(
        store.load_events(agent_id).await.expect("events").len(),
        events_before,
        "the refusal may not have run a turn"
    );

    // The control: an `unrestricted` parent may write anywhere, so its move bounds nothing.
    params
        .cells
        .permission
        .set_unchecked(Permission::Unrestricted);
    let followup = followup_tool_for(params, mock(vec![text_round("resumed")]));
    followup
        .execute(
            ask(),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("an unrestricted parent resumes the worker wherever it has moved");
}

/// A worker answers its parent's prompt, so every request it makes carries the prompt id the
/// spawning call was handed, on the spawn and again on a follow-up. The Claude subscription
/// backend bills by it, and nothing in the worker's answer shows whether it arrived.
#[tokio::test]
async fn a_workers_requests_carry_the_prompt_id_of_the_call_that_spawned_it() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    let provider = mock(vec![text_round("spawned"), text_round("followed up")]);
    let call = |prompt_id: Uuid| meka_tools::ToolContext {
        session_id: None,
        tool_call_id: None,
        prompt_id: Some(prompt_id),
        frontend: Arc::new(meka_base::frontend::SilentFrontend),
        cancellation: CancellationToken::new(),
        task_id: None,
    };

    let spawning_prompt = Uuid::new_v4();
    let spawn = spawn_tool_for(params.clone(), provider.clone());
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "permission": "read" }),
            call(spawning_prompt),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());
    assert_eq!(
        provider.completion_prompt_ids(),
        vec![Some(spawning_prompt)],
        "the spawned worker's request must bill to the prompt that spawned it"
    );
    // The id alone: Claude Code's sub-agent requests name neither an origin nor a position.
    assert_eq!(provider.completion_turn_origins(), vec![None]);
    assert_eq!(provider.completion_turn_positions(), vec![None]);
    // And they name the worker itself, in Claude Code's sub-agent id shape; a first-level
    // worker has no worker above it to name.
    let workers = provider.completion_workers();
    let identity = workers[0].as_ref().expect("a worker names itself");
    assert_eq!(identity.agent_id.len(), 17, "{}", identity.agent_id);
    assert!(identity.agent_id.starts_with('a'));
    assert!(
        identity.agent_id[1..]
            .chars()
            .all(|c| c.is_ascii_hexdigit())
    );
    assert_eq!(identity.parent_agent_id, None);

    let followup_prompt = Uuid::new_v4();
    let followup = followup_tool_for(params, provider.clone());
    followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "and then?" }),
            call(followup_prompt),
        )
        .await
        .expect("the follow-up runs");
    assert_eq!(
        provider.completion_prompt_ids(),
        vec![Some(spawning_prompt), Some(followup_prompt)],
        "a follow-up's request must bill to the prompt that asked for it"
    );
}

/// A worker spawned by a worker names its spawner, the way Claude Code's nested sub-agent
/// carries its parent's agent id; the spawner's id is the one its own requests carry.
#[tokio::test]
async fn a_nested_workers_requests_name_the_worker_that_spawned_it() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    let provider = mock(vec![text_round("spawned")]);
    let spawn = AgentSpawnTool {
        // The spawner sits one level down: it is a worker itself.
        absolute_depth: 1,
        remaining_depth: 2,
        ..spawn_tool_for(params, provider.clone())
    };
    spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "permission": "read" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let workers = provider.completion_workers();
    let identity = workers[0].as_ref().expect("a worker names itself");
    assert_eq!(
        identity.parent_agent_id.as_deref(),
        Some(meka_provider::WorkerIdentity::agent_id_for(parent_sid).as_str())
    );
    assert_ne!(
        Some(identity.agent_id.as_str()),
        identity.parent_agent_id.as_deref()
    );
}

/// A worker's requests name the conversation they belong to, which is the session at the root
/// of its family at any depth: the root's, not the worker's own, and not its spawner's when
/// the spawner is a worker itself.
#[tokio::test]
async fn a_workers_requests_name_the_session_at_the_root_of_its_family() {
    use meka_provider::mock::{MockEvent, MockStopReason};

    let store = store_for_test().await;
    let root = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("root");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(root)),
    );
    // Streamed, so the mock records what each request named.
    params.parent_options.streaming = true;
    // The worker spawns a worker of its own, which answers, and then answers itself.
    let provider = mock(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "spawn-1".to_string(),
                name: "agent_spawn".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({ "prompt": "look closer", "permission": "read" }),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("looked"),
        text_round("spawned"),
    ]);
    let spawn = AgentSpawnTool {
        remaining_depth: 2,
        ..spawn_tool_for(params, provider.clone())
    };
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "look into it", "permission": "read" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    assert!(!output.is_error, "{}", output.text_content());

    let named: Vec<_> = provider
        .streams()
        .iter()
        .map(|request| request.root_session_id)
        .collect();
    assert_eq!(
        named,
        vec![Some(root); 3],
        "the worker's two requests and its own worker's one"
    );
}

/// Whether a sub-agent streams is its parent's setting, not a rule of its own. `--no-stream`
/// is the one lever for an endpoint that has no SSE, so a sub-agent that streamed regardless
/// would fail on exactly the endpoint the flag was set for; and nothing of the sub-agent's
/// output is rendered, so the flag is about the wire alone. Both directions, because a
/// constant passes either one on its own.
#[tokio::test]
async fn a_sub_agent_streams_exactly_when_its_parent_does() {
    for parent_streams in [false, true] {
        let store = store_for_test().await;
        let parent_session_id = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("parent");
        let mut params = params_for_test(
            store.clone(),
            meka_tools::session::SharedSessionId::new(Some(parent_session_id)),
        );
        params.parent_options.streaming = parent_streams;
        let provider = mock(vec![text_round("done")]);
        let spawn = spawn_tool_for(params, provider.clone());
        spawn
            .execute(
                serde_json::json!({ "prompt": "draft a chapter", "permission": "read" }),
                meka_tools::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("spawn succeeds");
        assert_eq!(
            provider.streams().len(),
            usize::from(parent_streams),
            "streamed requests under a parent with streaming = {parent_streams}"
        );
        assert_eq!(
            provider.completions().len(),
            usize::from(!parent_streams),
            "whole-reply requests under a parent with streaming = {parent_streams}"
        );
    }
}

/// The row answers for a worker wherever a row is read (`meka session show`, `GET
/// /v1/sessions`, an export), so after a follow-up under a tightened parent it records the
/// level the worker ran at, not the one it was spawned at. The recorded spawn terms are what
/// keep the grant, so the row is free to follow the live answer.
#[tokio::test]
async fn a_followup_records_the_level_the_worker_ran_at_on_its_row() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Unrestricted,
        meka_base::workspace::cwd_for_test().get(),
    );
    let spawn = spawn_tool_for(params.clone(), mock(vec![text_round("spawned")]));
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "wait" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());
    let recorded_level = |rows: Vec<meka_store::SessionMetaRow>| {
        rows.into_iter()
            .find(|row| row.id == agent_id)
            .expect("the worker's row")
            .permission
    };
    assert_eq!(
        recorded_level(store.load_session_tree(parent_sid).await.expect("tree")),
        Some(Permission::Unrestricted),
        "spawned at the parent's level"
    );

    // The session is then restricted, as `/permission` or Shift+Tab would.
    params.cells.permission.set_unchecked(Permission::Read);
    let followup = followup_tool_for(params, mock(vec![text_round("resumed")]));
    followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "carry on" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the follow-up runs");
    assert_eq!(
        recorded_level(store.load_session_tree(parent_sid).await.expect("tree")),
        Some(Permission::Read),
        "the row must say what the worker ran at"
    );
}

#[tokio::test]
async fn a_worker_retains_its_live_world_after_mid_turn_compaction() {
    let store = store_for_test().await;
    let parent = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent)),
    );
    params.parent_options.streaming = true;
    params.parent_options.auto_compact = true;
    params.parent_options.compact_checkpoint = true;
    params.materials.memories =
        store.memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
    params
        .materials
        .memories
        .write(meka_store::memory::WriteRequest {
            name: "worker-note".into(),
            description: Some("Review constraints".into()),
            priority: Some(0),
            tags: None,
            body: Some("Keep the fixture unchanged.".into()),
            load: Some(meka_base::memory::Load::Inline),
            ..meka_store::memory::WriteRequest::default()
        })
        .await
        .expect("memory");
    let manager = meka_mcp::McpClientManager::prepare(
        &[
            meka_base::config::McpServerConfig::for_test("visible"),
            meka_base::config::McpServerConfig::for_test("hidden"),
        ],
        None,
        None,
        meka_mcp::McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("manager");
    manager
        .server_entry("visible")
        .expect("visible")
        .record_instructions(Some("VISIBLE SERVER GUIDANCE".into()));
    manager
        .server_entry("hidden")
        .expect("hidden")
        .record_instructions(Some("HIDDEN SERVER GUIDANCE".into()));
    params.materials.mcp_manager = Some(Arc::downgrade(&manager));
    use meka_provider::mock::{MockEvent, MockStopReason};
    let mock = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        vec![
            MockEvent::Usage {
                input_tokens: 190_000,
            },
            MockEvent::ToolUseStart {
                id: "load".into(),
                name: "tool_load".into(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name":"file_read"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![
            MockEvent::ToolUseStart {
                id: "summary".into(),
                name: "context_replace".into(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"summary":"Continue reviewing the fixture."}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("report"),
    ]));
    let spawn = AgentSpawnTool {
        parent_permission: params.cells.permission.clone(),
        tool_builder_params: params.on_provider(mock.clone()),
        inherited_scope: ToolScope::default(),
        remaining_depth: 1,
        absolute_depth: 0,
    };
    let output = spawn.execute(serde_json::json!({"prompt":"Review the fixture", "memory":"read",
        "deny_servers":["hidden"], "deny_tools":["checklist_add","checklist_edit","checklist_read","memory_search"]}),
        meka_tools::ToolContext::for_test(CancellationToken::new())).await.expect("spawn");
    assert!(!output.is_error, "{}", output.text_content());
    let requests = mock.streams();
    assert_eq!(
        requests.len(),
        2,
        "the worker continues after the checkpoint"
    );
    assert_eq!(mock.completions().len(), 1, "one checkpoint");
    assert!(
        requests[1].messages[0]
            .wire_text()
            .contains("[Conversation summary from session compaction]")
    );
    for request in &requests {
        let context = request
            .messages
            .iter()
            .map(meka_base::conversation::Message::wire_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(context.contains("[Execution context]"), "{context}");
        assert!(context.contains("Image input: enabled"), "{context}");
        assert!(context.contains("[Tool discovery]"), "{context}");
        assert!(context.contains("mcp_resource_list"), "{context}");
        assert!(context.contains("worker-note"), "{context}");
        assert!(context.contains("Keep the fixture unchanged."), "{context}");
        assert_eq!(
            context.matches("VISIBLE SERVER GUIDANCE").count(),
            1,
            "{context}"
        );
        assert!(!context.contains("HIDDEN SERVER GUIDANCE"), "{context}");
        for name in [
            "checklist_add",
            "checklist_edit",
            "checklist_read",
            "memory_search",
        ] {
            assert!(
                !request.system_prompt.contains(name),
                "{}",
                request.system_prompt
            );
            assert!(!context.contains(name), "{context}");
            assert!(!request.tools.iter().any(|tool| tool.name == name));
        }
        let read = request
            .tools
            .iter()
            .find(|tool| tool.name == "file_read")
            .expect("read tool");
        assert!(!request.system_prompt.contains(&read.description));
    }
}

/// A worker placed in a directory and granted additional readable directories reads the
/// granted one and is refused one the parent reads but did not pass on; the scope is recorded
/// with the spawn terms.
#[tokio::test]
async fn a_worker_reads_its_additional_readable_directories_and_nothing_beyond() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Workspace,
        dirs.work.clone(),
    );
    confine_reads(&mut params);
    let granted = dirs.extra.join("granted.txt");
    let beside = dirs.work.join("beside.txt");
    std::fs::write(&granted, "GRANTED-WORDS").expect("write");
    std::fs::write(&beside, "BESIDE-WORDS").expect("write");
    let provider = mock(vec![
        read_file_round("call-1", &granted),
        read_file_round("call-2", &beside),
        text_round("done"),
    ]);
    let spawn = spawn_tool_for(params, Arc::clone(&provider) as Arc<dyn Provider>);
    let output = spawn
        .execute(
            serde_json::json!({
                "prompt": "read",
                "working_directory": dirs.sub.to_string_lossy(),
                "additional_readable_directories": [dirs.extra.to_string_lossy()],
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());

    let transcript = format!("{:?}", store.load_events(agent_id).await.expect("events"));
    assert!(
        transcript.contains("GRANTED-WORDS"),
        "the granted directory is readable: {transcript}"
    );
    assert!(
        !transcript.contains("BESIDE-WORDS")
            && transcript.contains("outside the readable directories"),
        "a directory the parent reads but did not grant is refused: {transcript}"
    );
    let row = store
        .load_session_tree(parent_sid)
        .await
        .expect("tree")
        .into_iter()
        .find(|row| row.id == agent_id)
        .expect("the worker's row");
    let spec: SubagentSpec =
        serde_json::from_str(row.subagent_spec_json.as_deref().expect("spec")).expect("decode");
    assert_eq!(
        spec.working_directory_for_test().as_deref(),
        Some(dirs.sub.as_path())
    );
    assert_eq!(spec.additional_readable_directories_for_test(), vec![
        dirs.extra.clone()
    ]);
    assert!(spec.additional_workspace_directories.is_empty());
    let text = output.text_content();
    assert!(
        text.starts_with(&format!("Agent: {agent_id}\nPermission: workspace\n"))
            && text.contains(&format!(
                "Additional readable directories:\n  {}\n",
                dirs.extra.display()
            )),
        "the result opens with the scope the worker holds: {text}"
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
    let spawn = spawn_tool_for(params, mock(vec![text_round("never runs")]));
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

/// With the process's reads unconfined, a stated scope confines the worker on its own: a
/// parent at `unrestricted` hands a worker a read boundary the way it hands one a write
/// boundary. The worker reads the granted directory and the system directories, and is
/// refused beside them.
#[tokio::test]
async fn a_scope_confines_a_workers_reads_when_the_process_does_not() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Unrestricted,
        dirs.work.clone(),
    );
    // The real base, resolved with the switch off, so the platform's paths come along.
    params.cells.read_boundary = meka_base::workspace::ReadBoundary::new(
        false,
        &[],
        &[],
        &meka_base::paths::Directories::new(None, None),
    );
    assert!(!params.cells.read_boundary.confined);
    let granted = dirs.extra.join("granted.txt");
    let beside = dirs.work.join("beside.txt");
    std::fs::write(&granted, "GRANTED-WORDS").expect("write");
    std::fs::write(&beside, "BESIDE-WORDS").expect("write");
    let platform = meka_base::workspace::SYSTEM_READ_PATHS
        .iter()
        .map(std::path::Path::new)
        .find_map(|path| {
            std::fs::read_dir(path).ok()?.flatten().find_map(|entry| {
                let path = entry.path();
                (path.is_file() && std::fs::read(&path).is_ok()).then_some(path)
            })
        });
    let mut rounds = vec![
        read_file_round("call-1", &granted),
        read_file_round("call-2", &beside),
    ];
    if let Some(platform) = &platform {
        rounds.push(read_file_round("call-3", platform));
    }
    rounds.push(text_round("done"));
    let provider = mock(rounds);
    let spawn = spawn_tool_for(params, Arc::clone(&provider) as Arc<dyn Provider>);
    let output = spawn
        .execute(
            serde_json::json!({
                "prompt": "read",
                "permission": "workspace",
                "working_directory": dirs.sub.to_string_lossy(),
                "additional_readable_directories": [dirs.extra.to_string_lossy()],
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());

    let transcript = format!("{:?}", store.load_events(agent_id).await.expect("events"));
    assert!(transcript.contains("GRANTED-WORDS"), "{transcript}");
    assert!(
        !transcript.contains("BESIDE-WORDS")
            && transcript.contains("outside the readable directories"),
        "the scope alone confines the worker: {transcript}"
    );
    if let Some(platform) = &platform {
        let refused_platform = transcript
            .matches("outside the readable directories")
            .count()
            > 1;
        assert!(
            !refused_platform,
            "the system file {} stays readable: {transcript}",
            platform.display()
        );
    }
}

/// The tool names a worker's first request carried, sorted: what its registry held.
/// The tools the worker's first request carried, sorted. `context_replace` is compaction's
/// plumbing and rides on every catalog, so every expectation lists it.
fn tools_sent(provider: &meka_provider::mock::MockProvider) -> Vec<String> {
    let mut names: Vec<String> = provider.streams()[0]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    names.sort();
    names
}

/// `allow_tools` gives the worker exactly the tools it names, and a `deny_tools` entry among
/// them still wins; both lists are recorded with the spawn terms.
#[tokio::test]
async fn an_allow_list_gives_the_worker_exactly_those_tools_less_any_denied() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    // Streamed, since only a streamed request records the tools it carried.
    params.parent_options.streaming = true;
    let provider = mock(vec![text_round("done")]);
    let spawn = spawn_tool_for(params, Arc::clone(&provider) as Arc<dyn Provider>);
    let output = spawn
        .execute(
            serde_json::json!({
                "prompt": "look",
                "allow_tools": ["file_read", "file_write"],
                "deny_tools": ["file_write"],
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    assert_eq!(tools_sent(&provider), vec!["context_replace", "file_read"]);
    let agent_id = agent_id_in(&output.text_content());
    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(agent_id)
            .await
            .expect("load")
            .expect("spec"),
    )
    .expect("decode");
    assert_eq!(
        spec.allowed_tools,
        Some(vec!["file_read".to_string(), "file_write".to_string()])
    );
    assert_eq!(spec.denied_tools, vec!["file_write".to_string()]);
    assert_eq!(spec.allowed_servers, None);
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

/// A nested spawn's allow-list intersects with what its parent holds: a worker allowed two
/// tools can hand a child one of them, never a third.
#[tokio::test]
async fn a_nested_spawn_cannot_widen_its_parents_allow_list() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    // Streamed, since only a streamed request records the tools it carried.
    params.parent_options.streaming = true;
    let provider = mock(vec![text_round("done")]);
    let mut spawn = spawn_tool_for(params, Arc::clone(&provider) as Arc<dyn Provider>);
    spawn.inherited_scope = ToolScope::default().allowing_for_test(
        None::<Vec<String>>,
        Some(vec!["file_read".to_string(), "file_find".to_string()]),
    );
    let output = spawn
        .execute(
            serde_json::json!({
                "prompt": "look",
                "allow_tools": ["file_read", "file_write"],
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    assert_eq!(tools_sent(&provider), vec!["context_replace", "file_read"]);
    let agent_id = agent_id_in(&output.text_content());
    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(agent_id)
            .await
            .expect("load")
            .expect("spec"),
    )
    .expect("decode");
    assert_eq!(spec.allowed_tools, Some(vec!["file_read".to_string()]));
}

/// A follow-up rebuilds the worker under its recorded allow-list.
#[tokio::test]
async fn a_followup_keeps_a_workers_allow_lists() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    // Streamed, since only a streamed request records the tools it carried.
    params.parent_options.streaming = true;
    let spawn = spawn_tool_for(params.clone(), mock(vec![text_round("spawned")]));
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "wait", "allow_tools": ["file_read"] }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());
    let provider = mock(vec![text_round("resumed")]);
    let followup = followup_tool_for(params, Arc::clone(&provider) as Arc<dyn Provider>);
    followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "carry on" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("follow-up succeeds");
    assert_eq!(tools_sent(&provider), vec!["context_replace", "file_read"]);
}

/// A bare spawn is the parent's whole scope: its working directory, its additional workspace
/// and readable directories and its level, so a parent in a multi-directory session spawns a
/// worker like itself with nothing named. The spec records no scope, so a follow-up keeps
/// following the parent.
#[tokio::test]
async fn a_bare_spawn_has_the_parents_whole_scope() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Workspace,
        dirs.work.clone(),
    );
    confine_reads(&mut params);
    // A readable directory beside the parent's workspace, since one inside it is the
    // workspace's own and would be named nowhere.
    let readable = dirs.work.parent().expect("base").join("readable");
    std::fs::create_dir_all(&readable).expect("mkdir");
    params.cells.roots = SharedRoots::new(vec![dirs.elsewhere.clone()]);
    params.cells.read_only_roots = SharedRoots::new(vec![readable.clone()]);
    let reference = readable.join("reference.txt");
    std::fs::write(&reference, "REFERENCE-WORDS").expect("write");
    let shared = dirs.elsewhere.join("shared.txt");
    let spawn = spawn_tool_for(
        params,
        mock(vec![
            read_file_round("call-1", &reference),
            write_file_round("call-2", &shared, "shared"),
            text_round("done"),
        ]),
    );
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "work like me" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());

    let transcript = format!("{:?}", store.load_events(agent_id).await.expect("events"));
    assert!(
        transcript.contains("REFERENCE-WORDS"),
        "the parent's readable directory is the worker's: {transcript}"
    );
    assert_eq!(
        std::fs::read_to_string(&shared).expect("the parent's workspace directory is the worker's"),
        "shared"
    );
    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(agent_id)
            .await
            .expect("load")
            .expect("spec"),
    )
    .expect("decode");
    assert_eq!(spec.stated_scope_for_test().expect("readable"), None);
    let text = output.text_content();
    assert!(
        text.contains(&format!("Working directory: {}\n", dirs.work.display()))
            && text.contains(&format!(
                "Additional workspace directories:\n  {}\n",
                dirs.elsewhere.display()
            ))
            && text.contains(&format!(
                "Additional readable directories:\n  {}\n",
                readable.display()
            )),
        "the result states the scope the worker inherited: {text}"
    );
}

/// A readable directory inside the workspace adds nothing and is merged rather than refused:
/// inside the working directory, and inside an additional workspace directory alike.
#[tokio::test]
async fn a_readable_directory_inside_the_workspace_is_merged() {
    let dirs = workspaces();
    let inner = dirs.sub.join("inner");
    std::fs::create_dir_all(&inner).expect("mkdir");
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Workspace,
        dirs.work.clone(),
    );
    for input in [
        serde_json::json!({
            "prompt": "look",
            "working_directory": ".",
            "additional_readable_directories": [dirs.sub.to_string_lossy()],
        }),
        serde_json::json!({
            "prompt": "look",
            "working_directory": dirs.extra.to_string_lossy(),
            "additional_workspace_directories": [dirs.sub.to_string_lossy()],
            "additional_readable_directories": [inner.to_string_lossy()],
        }),
    ] {
        let spawn = spawn_tool_for(params.clone(), mock(vec![text_round("done")]));
        let output = spawn
            .execute(
                input,
                meka_tools::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("merged, never refused");
        let agent_id = agent_id_in(&output.text_content());
        let spec: SubagentSpec = serde_json::from_str(
            &store
                .load_subagent_spec(agent_id)
                .await
                .expect("load")
                .expect("spec"),
        )
        .expect("decode");
        assert!(
            spec.additional_readable_directories_for_test().is_empty(),
            "{spec:?}"
        );
        assert!(
            output
                .text_content()
                .contains("Additional readable directories: none\n"),
            "{}",
            output.text_content()
        );
    }
}

/// A bare worker's recorded directory is judged against the parent's readable reach on a
/// follow-up, as a shaped worker's scope is against its write reach: a parent at `read`
/// whose reads are confined and that has moved elsewhere cannot resume a reader it could not
/// spawn today.
#[tokio::test]
async fn a_followup_refuses_a_workers_directory_the_parent_can_no_longer_read() {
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
    let spawn = spawn_tool_for(params.clone(), mock(vec![text_round("spawned")]));
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "wait" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());

    // The parent `/cd`s to a directory that does not contain the worker's.
    params.cells.cwd.set(dirs.elsewhere.clone());
    let followup = followup_tool_for(params, mock(vec![text_round("never runs")]));
    let refusal = followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "carry on" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("a parent that can no longer read the worker's directory cannot resume it")
        .to_string();
    assert!(
        refusal.contains("can no longer grant")
            && refusal.contains("outside what this session reads"),
        "{refusal}"
    );
}

/// A follow-up replays the recorded scope: the worker still reads the granted directory and
/// is still refused beside it.
#[tokio::test]
async fn a_followup_keeps_a_workers_readable_directories() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Workspace,
        dirs.work.clone(),
    );
    confine_reads(&mut params);
    let granted = dirs.extra.join("granted.txt");
    let beside = dirs.work.join("beside.txt");
    std::fs::write(&granted, "GRANTED-WORDS").expect("write");
    std::fs::write(&beside, "BESIDE-WORDS").expect("write");
    let spawn = spawn_tool_for(params.clone(), mock(vec![text_round("spawned")]));
    let output = spawn
        .execute(
            serde_json::json!({
                "prompt": "wait",
                "working_directory": dirs.sub.to_string_lossy(),
                "additional_readable_directories": [dirs.extra.to_string_lossy()],
            }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let agent_id = agent_id_in(&output.text_content());

    let followup = followup_tool_for(
        params,
        mock(vec![
            read_file_round("call-1", &granted),
            read_file_round("call-2", &beside),
            text_round("read both"),
        ]),
    );
    followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "read both" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("follow-up succeeds");
    let transcript = format!("{:?}", store.load_events(agent_id).await.expect("events"));
    assert!(transcript.contains("GRANTED-WORDS"), "{transcript}");
    assert!(
        !transcript.contains("BESIDE-WORDS")
            && transcript.contains("outside the readable directories"),
        "{transcript}"
    );
}

/// `network: "none"` is recorded with the spawn terms, withholds `web_fetch` from the worker
/// and is stated in the result; a bare spawn under a parent at `none` holds `none` too.
#[tokio::test]
async fn a_worker_at_network_none_loses_web_fetch_and_the_result_says_so() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    params.parent_options.streaming = true;
    let provider = mock(vec![text_round("done")]);
    let spawn = spawn_tool_for(params.clone(), Arc::clone(&provider) as Arc<dyn Provider>);
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "look", "network": "none" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    let sent = tools_sent(&provider);
    assert!(
        !sent.iter().any(|name| name == "web_fetch") && sent.iter().any(|name| name == "file_read"),
        "{sent:?}"
    );
    assert!(
        output
            .text_content()
            .contains("Network: none (shell and web_fetch)\n"),
        "{}",
        output.text_content()
    );
    let agent_id = agent_id_in(&output.text_content());
    let spec: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(agent_id)
            .await
            .expect("load")
            .expect("spec"),
    )
    .expect("decode");
    assert_eq!(spec.network, meka_base::config::Network::None);

    params.cells.network = meka_base::config::Network::None;
    let provider = mock(vec![text_round("done")]);
    let spawn = spawn_tool_for(params, Arc::clone(&provider) as Arc<dyn Provider>);
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "look" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a bare spawn inherits");
    assert!(!tools_sent(&provider).iter().any(|name| name == "web_fetch"));
    assert!(output.text_content().contains("Network: none"));
}

/// A worker never reaches wider than its parent: `host` under a parent at `none` is refused;
/// asking for `none` cannot hold at `unrestricted`, whose shell is not sandboxed, unless the
/// call also lowers the level; and a bare spawn under a parent at `none` holds `none` at
/// `unrestricted` too, as the parent does, with the result saying what the cut holds there.
#[tokio::test]
async fn a_worker_cannot_widen_the_network_and_none_needs_a_sandboxed_level() {
    let dirs = workspaces();
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_at(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
        Permission::Unrestricted,
        dirs.work.clone(),
    );
    let refused = |params: ToolBuilderParams, input: serde_json::Value| async move {
        spawn_tool_for(params, mock(vec![text_round("never runs")]))
            .execute(
                input,
                meka_tools::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect_err("refused")
            .to_string()
    };
    let refusal = refused(
        params.clone(),
        serde_json::json!({ "prompt": "look", "network": "none" }),
    )
    .await;
    assert!(
        refusal.contains("cannot hold at `unrestricted`"),
        "{refusal}"
    );
    let refusal = refused(
        params.clone(),
        serde_json::json!({ "prompt": "look", "network": "wifi" }),
    )
    .await;
    assert!(
        refusal.contains("'wifi' is not a network setting"),
        "{refusal}"
    );
    spawn_tool_for(params.clone(), mock(vec![text_round("done")]))
        .execute(
            serde_json::json!({ "prompt": "look", "network": "none", "permission": "workspace" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("`none` holds at a sandboxed level");

    params.cells.network = meka_base::config::Network::None;
    let refusal = refused(
        params.clone(),
        serde_json::json!({ "prompt": "look", "network": "host", "permission": "workspace" }),
    )
    .await;
    assert!(refusal.contains("above your own `none`"), "{refusal}");

    params.parent_options.streaming = true;
    let provider = mock(vec![text_round("done")]);
    let output = spawn_tool_for(params, Arc::clone(&provider) as Arc<dyn Provider>)
        .execute(
            serde_json::json!({ "prompt": "look" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("an inherited `none` is what the parent holds, at `unrestricted` too");
    assert!(!tools_sent(&provider).iter().any(|name| name == "web_fetch"));
    assert!(
        output
            .text_content()
            .contains("Network: none (web_fetch)\n"),
        "{}",
        output.text_content()
    );
}

/// A follow-up narrows the recorded network to the parent's setting now, as it narrows the
/// level: a `none` the parent holds since reaches a worker spawned under `host`.
#[tokio::test]
async fn a_followup_narrows_the_network_to_the_parents_setting_now() {
    let store = store_for_test().await;
    let parent_sid = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("parent");
    let mut params = params_for_test(
        store.clone(),
        meka_tools::session::SharedSessionId::new(Some(parent_sid)),
    );
    params.parent_options.streaming = true;
    let spawn = spawn_tool_for(params.clone(), mock(vec![text_round("spawned")]));
    let output = spawn
        .execute(
            serde_json::json!({ "prompt": "wait" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("spawn succeeds");
    assert!(!output.text_content().contains("Network:"));
    let agent_id = agent_id_in(&output.text_content());

    params.cells.network = meka_base::config::Network::None;
    let provider = mock(vec![text_round("again")]);
    let followup = followup_tool_for(params, Arc::clone(&provider) as Arc<dyn Provider>);
    let output = followup
        .execute(
            serde_json::json!({ "id": agent_id.to_string(), "prompt": "carry on" }),
            meka_tools::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the follow-up runs");
    assert!(
        output
            .text_content()
            .contains("Network: none (shell and web_fetch)\n"),
        "{}",
        output.text_content()
    );
    assert!(!tools_sent(&provider).iter().any(|name| name == "web_fetch"));
}
