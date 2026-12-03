use meka_base::task::BackgroundTask;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;

async fn context() -> (TaskContext, Uuid) {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    (
        TaskContext {
            store,
            site: crate::session::ToolSite::for_test()
                .with_session_id(crate::session::SharedSessionId::new(Some(session_id))),
        },
        session_id,
    )
}

/// The store-backed port over `context`'s store and `tasks`.
fn store_tasks(context: &TaskContext, tasks: BackgroundTasks) -> Arc<dyn Tasks> {
    Arc::new(StoreTasks::new(context.store.clone(), tasks))
}

async fn seed(context: &TaskContext, session_id: Uuid, label: &str) -> BackgroundTask {
    let task = BackgroundTask {
        id: Uuid::new_v4().to_string(),
        session_id,
        tool: "shell_execute".to_string(),
        label: label.to_string(),
        status: TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    context
        .store
        .background_store()
        .start_background_task(&task)
        .await
        .expect("start task");
    task
}

#[tokio::test]
async fn task_list_reports_nothing_when_there_is_nothing() {
    let (context, _) = context().await;
    let tool = TaskListTool { context };
    let result = tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");
    assert!(!result.is_error);
    assert!(result.text_content().contains("No background tasks"));
}

#[tokio::test]
async fn task_list_names_each_task_and_its_state() {
    let (context, session_id) = context().await;
    seed(&context, session_id, "cargo test --all").await;
    let tool = TaskListTool { context };
    let result = tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");
    let text = result.text_content();
    assert!(text.contains("ID"), "column headers: {text}");
    assert!(text.contains("cargo test --all"), "{text}");
    assert!(text.contains("running"), "{text}");
}

/// `[failed] … running for 30s` reads as a contradiction and invites the agent to keep waiting
/// on work that already stopped.
#[tokio::test]
async fn task_list_does_not_say_a_finished_task_is_running() {
    let (context, session_id) = context().await;
    let task = seed(&context, session_id, "make").await;
    context
        .store
        .background_store()
        .finish_background_task(&task.id, TaskStatus::Failed, Some("boom".to_string()), None)
        .await
        .expect("finish");

    let tool = TaskListTool { context };
    let result = tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");
    let text = result.text_content();
    // Scoped to the task's own row: the trailing note legitimately mentions what is still
    // running, and asserting over the whole output would be testing the footer.
    let row = text
        .lines()
        .find(|line| line.contains(task.short_id()))
        .unwrap_or_else(|| panic!("no row for the task: {text}"));
    assert!(row.contains("failed"), "{row}");
    // The `Status` column is the single place a task's state is stated.
    assert!(!row.contains("running"), "{row}");
}

/// The cancellation has to be recorded even when the handle is gone, or the agent waits forever
/// on a task it was told it had stopped.
#[tokio::test]
async fn task_cancel_records_a_terminal_outcome() {
    let (context, session_id) = context().await;
    let task = seed(&context, session_id, "sleep 600").await;
    let store = context.store.clone();
    let tool = TaskCancelTool {
        tasks: store_tasks(&context, BackgroundTasks::default()),
        context,
    };

    let result = tool
        .execute(
            serde_json::json!({"id": &task.id[..8]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");
    assert!(!result.is_error, "{:?}", result.content);

    let undelivered = store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("list");
    assert_eq!(undelivered.len(), 1);
    assert_eq!(undelivered[0].status, TaskStatus::Canceled);
}

#[tokio::test]
async fn task_cancel_rejects_an_unknown_id() {
    let (context, _) = context().await;
    let tool = TaskCancelTool {
        tasks: store_tasks(&context, BackgroundTasks::default()),
        context,
    };
    let result = tool
        .execute(
            serde_json::json!({"id": "deadbeef"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");
    assert!(result.is_error);
    assert!(result.text_content().contains("no background task"));
}

/// The model reaches its own session's tasks alone: another session's task, named in full, is no
/// task of this one, and it goes on running.
#[tokio::test]
async fn task_cancel_does_not_reach_another_session_s_task() {
    let (context, _) = context().await;
    let other = context
        .store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let theirs = seed(&context, other, "sleep 600").await;
    let store = context.store.clone();
    let tool = TaskCancelTool {
        tasks: store_tasks(&context, BackgroundTasks::default()),
        context,
    };

    let result = tool
        .execute(
            serde_json::json!({"id": &theirs.id}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");
    assert!(result.is_error, "{}", result.text_content());
    assert!(
        result.text_content().contains("no background task"),
        "{}",
        result.text_content()
    );
    let row = store
        .background_store()
        .background_task_by_id(&theirs.id)
        .await
        .expect("read")
        .expect("the task is still there");
    assert_eq!(row.status, TaskStatus::Running);
}

/// Canceling in bulk must record `canceled`, not leave the task's own interruption to land as
/// `failed`. "Your build failed" and "you stopped your build" call for different next moves.
/// Outcome delivery is stamped before its turn runs, so a turn that fails consumes the report.
/// Listing has to be able to recover it, or the result is reachable only by reading the
/// database by hand.
#[tokio::test]
async fn task_list_shows_a_finished_task_s_result() {
    let (context, session_id) = context().await;
    let task = seed(&context, session_id, "cargo test").await;
    context
        .store
        .background_store()
        .finish_background_task(
            &task.id,
            TaskStatus::Completed,
            Some("42 passed; 0 failed".to_string()),
            None,
        )
        .await
        .expect("finish");

    let tool = TaskListTool { context };
    let result = tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");
    let text = result.text_content();
    assert!(text.contains("42 passed"), "{text}");
}

/// A label is the model's own command line and a result is a command's output, so the listing and
/// a cancel's answer show both as a task's report does: with no control or bidi character, and a
/// label no longer than its bound.
#[tokio::test]
async fn task_list_and_task_cancel_show_a_label_and_a_result_sanitized() {
    let (context, session_id) = context().await;
    let hostile = format!("printf '\u{1b}[2J\u{202e}' && {}", "word ".repeat(40));
    let finished = seed(&context, session_id, &hostile).await;
    context
        .store
        .background_store()
        .finish_background_task(
            &finished.id,
            TaskStatus::Completed,
            Some("done\u{1b}[31m\u{202e}".to_string()),
            None,
        )
        .await
        .expect("finish");
    let running = seed(&context, session_id, &hostile).await;
    let clean = |text: &str| !text.contains('\u{1b}') && !text.contains('\u{202e}');

    let listing = TaskListTool {
        context: TaskContext {
            store: context.store.clone(),
            site: context.site.clone(),
        },
    };
    let listed = listing
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok")
        .text_content();
    assert!(listed.contains("done"), "{listed}");
    assert!(clean(&listed), "{listed:?}");

    let canceling = TaskCancelTool {
        tasks: store_tasks(&context, BackgroundTasks::default()),
        context,
    };
    let answered = canceling
        .execute(
            serde_json::json!({"id": &running.id[..8]}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok")
        .text_content();
    assert!(
        answered.contains(&crate::background::shown_label(&running)),
        "{answered}"
    );
    assert!(
        clean(&answered) && answered.chars().count() < hostile.chars().count(),
        "{answered:?}"
    );
}

/// A running task has no result yet, so listing must not invent one.
#[tokio::test]
async fn task_list_shows_no_result_for_a_running_task() {
    let (context, session_id) = context().await;
    seed(&context, session_id, "sleep 600").await;
    let tool = TaskListTool { context };
    let result = tool
        .execute(
            serde_json::json!({}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");
    let text = result.text_content();
    let row = text
        .lines()
        .find(|line| line.contains("sleep 600"))
        .unwrap_or_else(|| panic!("the running task's row is missing from:\n{text}"));
    assert!(
        row.trim_end().ends_with('-'),
        "a running task's Result cell must be the `-` placeholder: {row}"
    );
}

#[tokio::test]
async fn task_cancel_all_records_canceled_not_failed() {
    let (context, session_id) = context().await;
    let task = seed(&context, session_id, "sleep 600").await;
    // A live handle, so the bulk path has something to enumerate.
    let tasks = BackgroundTasks::default();
    tasks
        .try_reserve(task.id.clone(), session_id, CancellationToken::new(), 10)
        .await;
    let store = context.store.clone();
    let tool = TaskCancelTool {
        tasks: store_tasks(&context, tasks),
        context,
    };

    let result = tool
        .execute(
            serde_json::json!({"all": true}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");
    assert!(!result.is_error);

    let undelivered = store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("list");
    assert_eq!(undelivered.len(), 1);
    assert_eq!(undelivered[0].status, TaskStatus::Canceled);
}

/// Only the tasks recorded as canceled are signaled and counted: one whose own outcome landed
/// first keeps it and is left alone, though its handle is still held.
#[tokio::test]
async fn task_cancel_all_signals_only_what_it_recorded() {
    let (context, session_id) = context().await;
    let running = seed(&context, session_id, "sleep 600").await;
    let finishing = seed(&context, session_id, "cargo test").await;
    let running_token = CancellationToken::new();
    let finishing_token = CancellationToken::new();
    let tasks = BackgroundTasks::default();
    for (task, token) in [(&running, &running_token), (&finishing, &finishing_token)] {
        tasks
            .try_reserve(task.id.clone(), session_id, token.clone(), 10)
            .await;
    }
    context
        .store
        .background_store()
        .finish_background_task(
            &finishing.id,
            TaskStatus::Completed,
            Some("42 passed".to_string()),
            None,
        )
        .await
        .expect("finish");
    let tool = TaskCancelTool {
        tasks: store_tasks(&context, tasks),
        context,
    };

    let result = tool
        .execute(
            serde_json::json!({"all": true}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");

    assert!(
        result.text_content().contains("Asked 1 "),
        "{}",
        result.text_content()
    );
    assert!(running_token.is_cancelled());
    assert!(
        !finishing_token.is_cancelled(),
        "a finished task is not signaled"
    );
}

#[tokio::test]
async fn task_cancel_all_is_a_no_op_when_nothing_runs() {
    let (context, _) = context().await;
    let tool = TaskCancelTool {
        tasks: store_tasks(&context, BackgroundTasks::default()),
        context,
    };
    let result = tool
        .execute(
            serde_json::json!({"all": true}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("ok");
    assert!(!result.is_error);
    assert!(result.text_content().contains("No running background"));
}
