use meka_base::{
    checklist::ChecklistStatus,
    conversation::{Event, Message, Role},
};
use tokio_util::sync::CancellationToken;

use super::*;

struct Family {
    add: ChecklistAddTool,
    read: ChecklistReadTool,
    list: SharedChecklist,
}

/// The add and the read over one list, outside any session.
async fn family() -> Family {
    family_on(Store::for_test().await, ToolSite::for_test())
}

fn family_on(store: Store, site: ToolSite) -> Family {
    let list = SharedChecklist::default();
    Family {
        add: ChecklistAddTool {
            checklist: list.clone(),
            store: store.clone(),
            site: site.clone(),
        },
        read: ChecklistReadTool {
            checklist: list.clone(),
            store,
            site,
        },
        list,
    }
}

async fn edit_tool(list: &SharedChecklist) -> ChecklistEditTool {
    // A session to resolve a task against; it has no tasks, which is the point of the one
    // test that names one.
    let site = ToolSite::for_test();
    site.session_id.set(uuid::Uuid::new_v4());
    ChecklistEditTool {
        checklist: list.clone(),
        store: Store::for_test().await,
        site,
    }
}

async fn call(tool: &dyn Tool, input: serde_json::Value) -> ToolOutput {
    tool.execute(
        input,
        crate::ToolContext::for_test(CancellationToken::new()),
    )
    .await
    .expect("a checklist call answers with a result, never an Err")
}

#[tokio::test]
async fn a_read_takes_no_arguments() {
    let family = family().await;
    let result = call(&family.read, serde_json::json!({})).await;
    assert!(!result.is_error);
    assert!(result.text_content().contains("(no open items)"));
    let refused = call(&family.read, serde_json::json!({"id": 1})).await;
    assert!(refused.is_error, "{}", refused.text_content());
}

/// `scratchpad` is the parameter every tool takes, and `deny_unknown_fields` on the inputs
/// would refuse a call that carries it unless each input names it.
#[tokio::test]
async fn the_universal_scratchpad_parameter_is_accepted() {
    let family = family().await;
    let result = call(
        &family.add,
        serde_json::json!({ "items": ["One"], "scratchpad": "plan" }),
    )
    .await;
    assert!(!result.is_error, "{}", result.text_content());
    assert_eq!(family.list.get().items.len(), 1);
    let result = call(&family.read, serde_json::json!({ "scratchpad": "plan" })).await;
    assert!(!result.is_error, "{}", result.text_content());
}

#[tokio::test]
async fn an_add_appends_and_answers_with_the_ids() {
    let family = family().await;
    let result = call(
        &family.add,
        serde_json::json!({ "items": ["First", {"text": "Second", "status": "in_progress"}] }),
    )
    .await;
    assert!(!result.is_error, "{}", result.text_content());
    assert!(
        result.text_content().starts_with("Added with ids 1, 2."),
        "{}",
        result.text_content()
    );
    let result = call(&family.add, serde_json::json!({ "items": ["Third"] })).await;
    assert!(
        result.text_content().starts_with("Added with ids 3."),
        "an add appends, never replaces: {}",
        result.text_content()
    );
    let state = family.list.get();
    assert_eq!(state.items.len(), 3);
    assert_eq!(state.items[1].status, ChecklistStatus::InProgress);

    let refused = call(&family.add, serde_json::json!({ "items": [] })).await;
    assert!(refused.is_error);
    assert_eq!(
        family.list.get().items.len(),
        3,
        "a refused add leaves the list alone"
    );
}

#[tokio::test]
async fn an_edit_moves_one_item_and_refuses_a_bad_one_whole() {
    let family = family().await;
    let edit = edit_tool(&family.list).await;
    call(&family.add, serde_json::json!({ "items": ["A", "B"] })).await;

    let result = call(&edit, serde_json::json!({ "id": 1, "status": "completed" })).await;
    assert!(!result.is_error, "{}", result.text_content());
    assert!(
        result.text_content().starts_with("Item 1 completed."),
        "{}",
        result.text_content()
    );
    assert_eq!(family.list.get().items.len(), 1);

    let refused = call(&edit, serde_json::json!({ "id": 2, "status": "canceled" })).await;
    assert!(refused.is_error, "a cancel needs a reason");
    assert!(
        refused.text_content().contains("reason"),
        "{}",
        refused.text_content()
    );
    let refused = call(&edit, serde_json::json!({ "id": 9, "status": "completed" })).await;
    assert!(refused.is_error);
    assert!(
        refused.text_content().contains("no open item"),
        "{}",
        refused.text_content()
    );
    assert_eq!(family.list.get().items.len(), 1, "refused whole");

    let result = call(
        &edit,
        serde_json::json!({ "id": 2, "status": "deferred", "reason": "waiting on Sam", "text": "B, reworded" }),
    )
    .await;
    assert!(!result.is_error, "{}", result.text_content());
    let item = &family.list.get().items[0];
    assert_eq!(item.status, ChecklistStatus::Deferred);
    assert_eq!(item.text, "B, reworded");
}

/// A task the session does not have is refused at the tool, the one place the store is in
/// reach; the replay trusts that check through the result's error flag.
#[tokio::test]
async fn a_deferral_on_an_unknown_task_is_refused() {
    let family = family().await;
    let edit = edit_tool(&family.list).await;
    call(&family.add, serde_json::json!({ "items": ["A"] })).await;
    let refused = call(
        &edit,
        serde_json::json!({ "id": 1, "status": "deferred", "reason": "building", "task": "deadbeef" }),
    )
    .await;
    assert!(refused.is_error, "{}", refused.text_content());
    assert!(
        refused.text_content().contains("task_list"),
        "{}",
        refused.text_content()
    );
    assert_eq!(family.list.get().items[0].status, ChecklistStatus::Pending);
}

/// Another session's task, named in full, is no task of this session's to wait on: its report
/// goes to its own session and would never reopen the item.
#[tokio::test]
async fn a_deferral_on_another_session_s_task_is_refused() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let other = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("another session");
    let theirs = meka_store::background::testing::task_fixture(&store, other, "make").await;
    let site = ToolSite::for_test();
    site.session_id.set(session_id);
    let family = family_on(store.clone(), site.clone());
    let edit = ChecklistEditTool {
        checklist: family.list.clone(),
        store,
        site,
    };
    call(&family.add, serde_json::json!({ "items": ["A"] })).await;

    let refused = call(
        &edit,
        serde_json::json!({ "id": 1, "status": "deferred", "reason": "building", "task": theirs.id }),
    )
    .await;
    assert!(refused.is_error, "{}", refused.text_content());
    assert!(
        refused.text_content().contains("task_list"),
        "{}",
        refused.text_content()
    );
    assert_eq!(family.list.get().items[0].status, ChecklistStatus::Pending);
}

/// A task that has reported has nothing left to wait for, so an item cannot be deferred on
/// it, named or kept from an earlier deferral: it would be open the moment it was deferred,
/// and a model answering the nudge by deferring it on the same task again would never run
/// out of nudges, each edit being a tool round. A task that is running, or has exited but
/// not reported, is one the report will reopen the item for, so it is allowed.
#[tokio::test]
async fn a_deferral_on_a_task_that_has_already_reported_is_refused() {
    use meka_base::task::{BackgroundTask, TaskStatus};

    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let site = ToolSite::for_test();
    site.session_id.set(session_id);
    let family = family_on(store.clone(), site.clone());
    let edit = ChecklistEditTool {
        checklist: family.list.clone(),
        store: store.clone(),
        site,
    };
    call(&family.add, serde_json::json!({ "items": ["A", "B"] })).await;
    let task_id = "1a2b3c4d-0000-4000-8000-000000000000";
    store
        .background_store()
        .start_background_task(&BackgroundTask {
            id: task_id.to_string(),
            session_id,
            tool: "shell_execute".to_string(),
            label: "make".to_string(),
            status: TaskStatus::Running,
            outcome: None,
            scratchpad_entry: None,
            started_at: chrono::Utc::now(),
            finished_at: None,
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        })
        .await
        .expect("a task");

    let result = call(
        &edit,
        serde_json::json!({ "id": 1, "status": "deferred", "reason": "building", "task": "1A2B3C4D" }),
    )
    .await;
    assert!(!result.is_error, "running: {}", result.text_content());
    store
        .background_store()
        .finish_background_task(task_id, TaskStatus::Completed, None, None)
        .await
        .expect("the task ends");
    let result = call(
        &edit,
        serde_json::json!({ "id": 2, "status": "deferred", "reason": "building", "task": task_id }),
    )
    .await;
    assert!(
        !result.is_error,
        "exited but unreported, the report is still to come: {}",
        result.text_content()
    );
    call(&edit, serde_json::json!({ "id": 2, "status": "pending" })).await;

    store
        .background_store()
        .mark_background_tasks_delivered(&[task_id.to_string()])
        .await
        .expect("reported");
    let refused = call(
        &edit,
        serde_json::json!({ "id": 2, "status": "deferred", "reason": "building", "task": "1a2b3c4d" }),
    )
    .await;
    assert!(refused.is_error, "{}", refused.text_content());
    assert!(
        refused.text_content().contains("finished and has reported"),
        "{}",
        refused.text_content()
    );
    assert_eq!(
        family.list.get().items[1].status,
        ChecklistStatus::Pending,
        "refused whole"
    );
    let refused = call(&edit, serde_json::json!({ "id": 1, "status": "deferred" })).await;
    assert!(
        refused.is_error,
        "a bare re-deferral keeps the task, and that task has reported: {}",
        refused.text_content()
    );
    assert_eq!(family.list.get().items[0].task.as_deref(), Some("1A2B3C4D"));
    let result = call(
        &edit,
        serde_json::json!({ "id": 1, "status": "deferred", "reason": "waiting on Sam now" }),
    )
    .await;
    assert!(
        !result.is_error,
        "a new reason states the deferral afresh, off the task: {}",
        result.text_content()
    );
    assert_eq!(family.list.get().items[0].task, None);
}

/// Each tool tells the model what it is for, names its parameters with the `scratchpad` every
/// tool takes, and repeats the rule the turn is held to.
#[tokio::test]
async fn every_member_describes_itself_and_its_parameters() {
    let family = family().await;
    let edit = edit_tool(&family.list).await;
    let definitions = [
        (family.add.definition(), &["items", "scratchpad"][..]),
        (
            edit.definition(),
            &["id", "status", "reason", "task", "text", "scratchpad"][..],
        ),
        (family.read.definition(), &["scratchpad"][..]),
    ];
    for (definition, parameters) in definitions {
        assert!(!definition.description.is_empty(), "{}", definition.name);
        let properties = definition.parameters["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{} names its parameters", definition.name));
        for parameter in parameters {
            assert!(
                properties.contains_key(*parameter),
                "{} takes `{parameter}`",
                definition.name
            );
        }
        assert_eq!(properties.len(), parameters.len(), "{}", definition.name);
    }
    assert!(
        family.add.definition().description.contains(RULE)
            && edit.definition().description.contains(RULE),
        "the rule rides every tool that changes the list"
    );
}

#[test]
fn only_the_writing_members_change_the_list() {
    assert!(changes_the_list(ADD_TOOL_NAME));
    assert!(changes_the_list(EDIT_TOOL_NAME));
    assert!(!changes_the_list(READ_TOOL_NAME));
    assert!(!changes_the_list("file_read"));
}

fn call_block(id: &str, name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: id.to_string(),
        name: name.to_string(),
        input,
        unparsed: None,
        provider_fields: None,
    }
}

fn result_block(id: &str, is_error: bool) -> ContentBlock {
    ContentBlock::ToolResult {
        tool_use_id: id.to_string(),
        content: vec![meka_base::conversation::ToolResultContent::Text {
            text: "ok".to_string(),
        }],
        is_error,
        display: None,
    }
}

fn round(calls: Vec<ContentBlock>, results: Vec<ContentBlock>) -> [Event; 2] {
    [
        Event::Append(Message {
            role: Role::Assistant,
            content: calls,
            provider_fields: None,
        }),
        Event::Append(Message {
            role: Role::User,
            content: results,
            provider_fields: None,
        }),
    ]
}

/// The replay applies what the tools applied, skipping a call that errored and one whose
/// input this build does not read, which is how a call under a retired shape counts for
/// nothing.
#[test]
fn the_replay_applies_successful_calls_in_order_and_nothing_else() {
    let mut events = vec![Event::Append(Message::user("plan"))];
    events.extend(round(
        vec![call_block(
            "a",
            ADD_TOOL_NAME,
            serde_json::json!({"items": ["one", "two"]}),
        )],
        vec![result_block("a", false)],
    ));
    events.extend(round(
        vec![
            call_block(
                "b",
                EDIT_TOOL_NAME,
                serde_json::json!({"id": 1, "status": "completed"}),
            ),
            call_block(
                "c",
                EDIT_TOOL_NAME,
                serde_json::json!({"id": 2, "status": "canceled"}),
            ),
            call_block(
                "d",
                ADD_TOOL_NAME,
                serde_json::json!({"title": "T", "items": ["retired shape"]}),
            ),
        ],
        vec![
            result_block("b", false),
            result_block("c", true),
            result_block("d", false),
        ],
    ));
    let mut state = replay_checklist(&Conversation::from_events(events));
    let ids: Vec<u64> = state.items.iter().map(|item| item.id).collect();
    assert_eq!(ids, vec![2], "{state:?}");
    assert_eq!(
        state.add(vec![NewItem {
            text: "next".to_string(),
            status: ChecklistStatus::Pending,
        }]),
        vec![3],
        "the counter continued past the errored add's id"
    );
}

/// `background` is offered on every detachable tool and stripped before any tool runs, so a
/// model that passes it on a list edit has the edit applied live while the recorded call
/// still carries the key; the replay has to read the call as the tool did, or the next
/// hydration drops what the model added.
#[test]
fn the_replay_reads_a_recorded_call_as_the_tool_did() {
    let mut events = vec![Event::Append(Message::user("plan"))];
    events.extend(round(
        vec![call_block(
            "a",
            ADD_TOOL_NAME,
            serde_json::json!({"items": ["kept"], "background": false}),
        )],
        vec![result_block("a", false)],
    ));
    events.extend(round(
        vec![call_block(
            "b",
            EDIT_TOOL_NAME,
            serde_json::json!({"id": 1, "status": "in_progress", "background": false}),
        )],
        vec![result_block("b", false)],
    ));
    let state = replay_checklist(&Conversation::from_events(events));
    assert_eq!(state.items.len(), 1, "{state:?}");
    assert_eq!(state.items[0].status, ChecklistStatus::InProgress);
}

/// A rewind drops the turn's rows from the view, and the items it added with them.
#[test]
fn the_replay_follows_the_view_so_a_rewind_drops_what_its_turn_added() {
    let mut events = vec![Event::Append(Message::user("plan"))];
    events.extend(round(
        vec![call_block(
            "a",
            ADD_TOOL_NAME,
            serde_json::json!({"items": ["kept"]}),
        )],
        vec![result_block("a", false)],
    ));
    events.push(Event::Append(Message::assistant_text("done")));
    events.push(Event::Append(Message::user("more")));
    events.extend(round(
        vec![call_block(
            "b",
            ADD_TOOL_NAME,
            serde_json::json!({"items": ["dropped"]}),
        )],
        vec![result_block("b", false)],
    ));
    events.push(Event::Append(Message::assistant_text("done again")));
    let mut conversation = Conversation::from_events(events);
    assert_eq!(replay_checklist(&conversation).items.len(), 2);
    conversation.rewind(1).expect("one turn to drop");
    let state = replay_checklist(&conversation);
    assert_eq!(
        state
            .items
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        vec!["kept"]
    );
}

/// The boundary's snapshot stands in for the rows a compaction replaced, and the calls after
/// it continue from there with the ids it recorded.
#[test]
fn the_replay_starts_from_the_last_boundarys_snapshot() {
    let mut before = ChecklistState::default();
    before.add(vec![NewItem {
        text: "from before".to_string(),
        status: ChecklistStatus::Pending,
    }]);
    let mut events = vec![
        Event::Append(Message::user("plan")),
        Event::Append(Message::assistant_text("working")),
        Event::CompactBoundary {
            summary: Message::user("summary"),
            replaced_count: 2,
            record: meka_base::conversation::CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: before,
        },
    ];
    events.extend(round(
        vec![call_block(
            "a",
            ADD_TOOL_NAME,
            serde_json::json!({"items": ["after"]}),
        )],
        vec![result_block("a", false)],
    ));
    let state = replay_checklist(&Conversation::from_events(events));
    assert_eq!(
        state
            .items
            .iter()
            .map(|item| (item.id, item.text.as_str()))
            .collect::<Vec<_>>(),
        vec![(1, "from before"), (2, "after")]
    );
}
