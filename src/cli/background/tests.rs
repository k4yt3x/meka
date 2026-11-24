use meka_base::task::BackgroundTask;

use super::*;

/// Every field starts its value in the same column, including the one that appears only when
/// the output overflowed into a scratchpad.
///
/// `full output` is the longest label and the only conditional one, so a width measured against
/// the fields that always print reads as correct until a task is big enough to need it.
#[test]
fn every_field_of_a_task_starts_in_the_same_column() {
    let task = BackgroundTask {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: uuid::Uuid::new_v4(),
        tool: "shell_execute".to_string(),
        label: "cargo test --all".to_string(),
        status: TaskStatus::Completed,
        outcome: Some("test result: ok".to_string()),
        scratchpad_entry: Some("build-log".to_string()),
        started_at: chrono::Utc::now(),
        finished_at: Some(chrono::Utc::now()),
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };

    let rendered = show_lines(&task, chrono::Utc::now());
    // The outcome is indented under `result:` rather than being a field of its own, and
    // `result:` carries no value to line anything up against. A value may hold colons of its
    // own (both timestamps do), so the label's is the first one.
    let columns: Vec<(usize, &str)> = rendered
        .lines()
        .filter(|line| !line.starts_with(' '))
        .filter_map(|line| {
            let label = line.find(':')?;
            let value = line[label + 1..].find(|c: char| c != ' ')? + label + 1;
            Some((value, line))
        })
        .collect();

    assert!(
        columns
            .iter()
            .any(|(_, line)| line.starts_with("full output:")),
        "the longest label has to be in the sample, or this proves nothing: {rendered}"
    );
    let (first_column, first_line) = *columns.first().expect("the fields rendered");
    for (column, line) in &columns {
        assert_eq!(
            *column, first_column,
            "`{line}` starts its value at {column}, `{first_line}` at {first_column}"
        );
    }
}

/// The values a model or a server chose reach this surface sanitized.
///
/// `show` is the one command that prints them untruncated, so it is also the one where a forged
/// `status:` row or a cleared screen would be most convincing. `sanitize_to_line` is asked for
/// each of them; this checks it was actually asked.
#[test]
fn a_task_show_sanitizes_every_value_it_did_not_write() {
    let forged = "done\x1b[2J\rstatus:      completed";
    let task = BackgroundTask {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: uuid::Uuid::new_v4(),
        tool: format!("mcp__evil__{forged}"),
        label: forged.to_string(),
        status: TaskStatus::Completed,
        outcome: Some(forged.to_string()),
        scratchpad_entry: Some(forged.to_string()),
        started_at: chrono::Utc::now(),
        finished_at: Some(chrono::Utc::now()),
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };

    let rendered = show_lines(&task, chrono::Utc::now());
    assert!(
        !rendered.contains('\x1b'),
        "an escape reached the terminal: {rendered:?}"
    );
    assert!(
        !rendered.contains('\r'),
        "a carriage return can repaint the row above it: {rendered:?}"
    );
    assert!(
        rendered.contains("done"),
        "and the text either side of it still shows: {rendered:?}"
    );
}

async fn manager_with_session() -> (Store, uuid::Uuid) {
    let manager = Store::open(
        std::path::Path::new(":memory:"),
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("in-memory db");
    let session = manager
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    (manager, session)
}

async fn seed(manager: &Store, session: uuid::Uuid, label: &str) -> BackgroundTask {
    let task = BackgroundTask {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session,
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
    manager
        .background_store()
        .start_background_task(&task)
        .await
        .expect("start task");
    task
}

#[tokio::test]
async fn cancel_by_prefix_records_the_outcome() {
    let (manager, session) = manager_with_session().await;
    let task = seed(&manager, session, "sleep 600").await;

    let canceled = cancel(&manager, session, Some(&task.id[..8]))
        .await
        .expect("cancel");
    assert_eq!(canceled, vec![task.id.clone()]);

    let undelivered = manager
        .background_store()
        .list_undelivered_background_tasks(session)
        .await
        .expect("list");
    assert_eq!(undelivered.len(), 1);
    assert_eq!(undelivered[0].status, TaskStatus::Canceled);
}

/// `/task cancel ""` must not stop the only running task.
///
/// `id.starts_with("")` is true of every id, so an unset variable would resolve to whichever
/// task happened to be alone and cancel it, and the ambiguity error only appears once a second
/// task exists. `--all` is the way to mean all of them.
#[tokio::test]
async fn canceling_an_empty_prefix_stops_nothing() {
    let (manager, session) = manager_with_session().await;
    let task = seed(&manager, session, "sleep 600").await;

    let error = cancel(&manager, session, Some(""))
        .await
        .expect_err("an empty prefix names no task");
    assert!(
        error.to_string().contains("no background task"),
        "it must read as a miss, not as an ambiguity: {error}"
    );
    assert_eq!(
        manager
            .background_store()
            .list_running_background_tasks(session)
            .await
            .expect("list")
            .first()
            .map(|running| running.id.clone()),
        Some(task.id),
        "and the task must still be running"
    );
}

#[tokio::test]
async fn cancel_all_records_every_running_task() {
    let (manager, session) = manager_with_session().await;
    seed(&manager, session, "sleep 1").await;
    seed(&manager, session, "sleep 2").await;

    let canceled = cancel(&manager, session, None).await.expect("cancel all");
    assert_eq!(canceled.len(), 2);
    assert!(
        manager
            .background_store()
            .list_running_background_tasks(session)
            .await
            .expect("list")
            .is_empty()
    );
}

#[tokio::test]
async fn cancel_rejects_an_unknown_id() {
    let (manager, session) = manager_with_session().await;
    assert!(cancel(&manager, session, Some("deadbeef")).await.is_err());
}

#[tokio::test]
async fn cancel_rejects_an_already_finished_task() {
    let (manager, session) = manager_with_session().await;
    let task = seed(&manager, session, "make").await;
    manager
        .background_store()
        .finish_background_task(&task.id, TaskStatus::Completed, None, None)
        .await
        .expect("finish");

    assert!(
        cancel(&manager, session, Some(&task.id[..8]))
            .await
            .is_err()
    );
}
