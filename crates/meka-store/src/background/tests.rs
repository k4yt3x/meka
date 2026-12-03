use super::{testing::task_fixture, *};

/// A detached spawn names the session it runs on its task's row, and the server-wide listing
/// answers for every session, or for one status of task.
#[tokio::test]
async fn a_detached_spawn_names_its_sub_agent_on_the_task() {
    let store = Store::for_test().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let other = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create");
    let spawn = task_fixture(&store, session, "agent_spawn: count the files").await;
    let command = task_fixture(&store, other, "sleep 5").await;
    store
        .background_store()
        .finish_background_task(
            &command.id,
            TaskStatus::Completed,
            Some("done".to_string()),
            None,
        )
        .await
        .expect("finish");
    let child = Uuid::new_v4();
    store
        .background_store()
        .record_task_subagent(&spawn.id, child)
        .await
        .expect("record");

    let all = store
        .background_store()
        .list_all_background_tasks(None)
        .await
        .expect("list");
    let ids: Vec<&str> = all.iter().map(|task| task.id.as_str()).collect();
    assert!(ids.contains(&spawn.id.as_str()) && ids.contains(&command.id.as_str()));
    let spawned = all.iter().find(|task| task.id == spawn.id).expect("listed");
    assert_eq!(spawned.subagent_id, Some(child));
    assert_eq!(
        all.iter()
            .find(|task| task.id == command.id)
            .expect("listed")
            .subagent_id,
        None
    );
    let running = store
        .background_store()
        .list_all_background_tasks(Some(TaskStatus::Running))
        .await
        .expect("list");
    assert_eq!(
        running
            .iter()
            .map(|task| task.id.as_str())
            .collect::<Vec<_>>(),
        vec![spawn.id.as_str()]
    );
}

#[tokio::test]
async fn background_task_round_trips_through_the_database() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let written = task_fixture(&store, session_id, "cargo test --all").await;

    let running = store
        .background_store()
        .list_running_background_tasks(session_id)
        .await
        .expect("list running");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].id, written.id);
    assert_eq!(running[0].label, "cargo test --all");

    store
        .background_store()
        .finish_background_task(
            &written.id,
            meka_base::task::TaskStatus::Completed,
            Some("42 passed".to_string()),
            Some("task_log".to_string()),
        )
        .await
        .expect("finish");

    let undelivered = store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("list undelivered");
    assert_eq!(undelivered.len(), 1);
    assert_eq!(
        undelivered[0].status,
        meka_base::task::TaskStatus::Completed
    );
    assert_eq!(undelivered[0].outcome.as_deref(), Some("42 passed"));
    assert_eq!(undelivered[0].scratchpad_entry.as_deref(), Some("task_log"));
    assert!(undelivered[0].finished_at.is_some());
    assert!(
        store
            .background_store()
            .list_running_background_tasks(session_id)
            .await
            .expect("list running")
            .is_empty()
    );
}

/// The whole point of `delivered_at`: an outcome reaches the conversation once, including
/// across a restart that re-runs the delivery poll.
#[tokio::test]
async fn a_delivered_outcome_is_not_delivered_again() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let task = task_fixture(&store, session_id, "sleep 60").await;
    store
        .background_store()
        .finish_background_task(&task.id, meka_base::task::TaskStatus::Completed, None, None)
        .await
        .expect("finish");

    store
        .background_store()
        .mark_background_tasks_delivered(std::slice::from_ref(&task.id))
        .await
        .expect("mark delivered");

    assert!(
        store
            .background_store()
            .list_undelivered_background_tasks(session_id)
            .await
            .expect("list undelivered")
            .is_empty()
    );
}

/// The same arbitration for the announce stamp, which decides who fires `task.finished`.
///
/// Two connections for the reason its sibling gives: one store cloned is one worker thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_one_of_two_racing_announcers_takes_each_outcome() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("meka.db");
    let store = Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    let rival = Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("a second connection to the same file");
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    const ROWS: usize = 24;
    let mut ids = Vec::new();
    for index in 0..ROWS {
        let task = task_fixture(&store, session_id, &format!("job {index}")).await;
        store
            .background_store()
            .finish_background_task(&task.id, meka_base::task::TaskStatus::Canceled, None, None)
            .await
            .expect("finish");
        ids.push(task.id);
    }

    // Both read the row as unannounced first, which is what the two callers really do.
    let first = {
        let (store, ids) = (store.clone(), ids.clone());
        tokio::spawn(async move {
            store
                .background_store()
                .mark_background_tasks_announced(&ids)
                .await
                .expect("announce")
        })
    };
    let second = {
        let (store, ids) = (rival, ids.clone());
        tokio::spawn(async move {
            store
                .background_store()
                .mark_background_tasks_announced(&ids)
                .await
                .expect("announce")
        })
    };
    let (first, second) = (first.await.expect("join"), second.await.expect("join"));

    assert_eq!(
        first.len() + second.len(),
        ROWS,
        "a subscriber must hear about each task once: {} + {}",
        first.len(),
        second.len()
    );
    let mut seen: Vec<&String> = first.iter().chain(second.iter()).collect();
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), ROWS, "and no id may be won twice");
}

/// Each stamp is won once, and the loser is told it won nothing.
///
/// The stamps are compare-and-swaps and they return the rows they took, which is what every
/// caller filters its report by. A second attempt on an already-stamped row must come back
/// empty rather than claiming it again -- that empty answer is what stops a second webhook and
/// a second delivery. The concurrent case is
/// [`only_one_of_two_racing_claimers_takes_each_outcome`]; this is the sequential contract the
/// callers read.
#[tokio::test]
async fn a_second_attempt_on_a_stamped_row_wins_nothing() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let task = task_fixture(&store, session_id, "cargo build").await;
    store
        .background_store()
        .finish_background_task(&task.id, meka_base::task::TaskStatus::Completed, None, None)
        .await
        .expect("finish");
    let ids = vec![task.id.clone()];

    assert_eq!(
        store
            .background_store()
            .mark_background_tasks_delivered(&ids)
            .await
            .expect("deliver")
            .into_iter()
            .map(|won| won.id)
            .collect::<Vec<_>>(),
        ids,
        "the first claimer wins the row"
    );
    assert!(
        store
            .background_store()
            .mark_background_tasks_delivered(&ids)
            .await
            .expect("deliver")
            .is_empty(),
        "and the second wins nothing, so it reports nothing"
    );

    assert_eq!(
        store
            .background_store()
            .mark_background_tasks_announced(&ids)
            .await
            .expect("announce"),
        ids,
        "the first announcer wins the row"
    );
    assert!(
        store
            .background_store()
            .mark_background_tasks_announced(&ids)
            .await
            .expect("announce")
            .is_empty(),
        "and the second sends no second `task.finished`"
    );
}

/// Three finished tasks of `session_id`, in the order they were made.
async fn three_finished(store: &Store, session_id: Uuid) -> Vec<String> {
    let mut ids = Vec::new();
    for label in ["cargo build", "cargo test", "cargo doc"] {
        let task = task_fixture(store, session_id, label).await;
        store
            .background_store()
            .finish_background_task(&task.id, TaskStatus::Completed, None, None)
            .await
            .expect("finish");
        ids.push(task.id);
    }
    ids
}

/// An outcome is delivered by the write of the message that reports it, through each door that
/// writes the conversation, and answered as the write left it; a write that is refused delivers
/// nothing, so the report and its task's delivery are in the store together or not at all.
#[tokio::test]
async fn a_write_that_carries_a_report_delivers_its_outcomes_with_it() {
    use meka_base::conversation::{Event, Message};
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let background = store.background_store();
    let made = three_finished(&store, session_id).await;
    let delivered = async |id: &String| {
        background
            .background_task_by_id(id)
            .await
            .expect("read")
            .expect("the task")
            .delivered_at
            .is_some()
    };
    let reporting = Event::Append(Message::user_turn("", "the report", Vec::new()));

    // Refused for an item taken back since it was read: nothing of the write lands.
    let inbox = store.inbox_store();
    let taken_back = inbox
        .enqueue(
            crate::inbox::NewInboxItem::from_parts(
                session_id,
                meka_base::conversation::InboxClass::Steer,
                None,
                "taken back",
            )
            .expect("an item"),
        )
        .await
        .expect("enqueue")
        .id;
    inbox
        .withdraw(taken_back, None, None)
        .await
        .expect("withdraw");
    let refused = store
        .save_event_carrying(session_id, &reporting, &[taken_back], &made[..1], None)
        .await;
    assert!(
        matches!(&refused, Err(MekaError::InboxItemsWithdrawn { .. })),
        "{refused:?}"
    );
    assert!(
        !delivered(&made[0]).await,
        "a refused write delivers nothing"
    );

    let (_, stamped) = store
        .save_event_carrying(session_id, &reporting, &[], &made[..1], None)
        .await
        .expect("one row");
    assert_eq!(
        stamped
            .tasks
            .iter()
            .map(|task| (task.id.as_str(), task.delivered_at.is_some()))
            .collect::<Vec<_>>(),
        vec![(made[0].as_str(), true)],
        "answered as the write left it"
    );
    assert!(delivered(&made[0]).await);

    let (_, stamped) = store
        .save_events_atomic_carrying(session_id, vec![reporting.clone()], &[], &made[..2], None)
        .await
        .expect("a round");
    assert_eq!(
        stamped
            .tasks
            .iter()
            .map(|task| task.id.as_str())
            .collect::<Vec<_>>(),
        vec![made[1].as_str()],
        "one delivered already is not delivered again"
    );

    let boundary = Event::CompactBoundary {
        summary: Message::user("the summary, with the report"),
        replaced_count: 2,
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
        record: meka_base::conversation::CompactionRecord::for_test(),
    };
    assert!(!delivered(&made[2]).await);
    let (_, stamped) = store
        .save_compaction_carrying(session_id, &boundary, &[], &made[2..], None)
        .await
        .expect("a compaction");
    assert_eq!(stamped.len(), 1);
    assert!(delivered(&made[2]).await);
}

/// A stamp answers each row it won as it left it, in the order asked, and nothing for a row it
/// lost: what a claimer tells of the rows is what the store holds after its write.
#[tokio::test]
async fn a_stamp_answers_each_row_it_won_as_it_left_it() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let background = store.background_store();
    let made = three_finished(&store, session_id).await;
    background
        .mark_background_tasks_delivered(&made[2..])
        .await
        .expect("the third is claimed first");

    // Asked in the other order than they were made.
    let asked: Vec<String> = made.iter().rev().cloned().collect();
    let won = background
        .mark_background_tasks_delivered(&asked)
        .await
        .expect("deliver");
    let mut stamped = Vec::new();
    for id in [&made[1], &made[0]] {
        let row = background
            .background_task_by_id(id)
            .await
            .expect("read")
            .expect("the row");
        assert!(row.delivered_at.is_some());
        stamped.push((row.id, row.delivered_at));
    }
    assert_eq!(
        won.into_iter()
            .map(|task| (task.id, task.delivered_at))
            .collect::<Vec<_>>(),
        stamped,
        "the rows it won, stamped, in the order asked, and not the one it lost"
    );
}

/// The announce pool is the undelivered pool, so old news is never pushed as new.
///
/// `announced_at` is written only by `meka serve`, and a data directory is shared: every task a
/// screen or ACP session ever ran sits unannounced forever. Opening one of those sessions in
/// `meka serve` must not fire `task.finished` for work that finished weeks ago and was reported
/// to the model at the time. A task still undelivered has been reported to nobody, which is the
/// case worth pushing -- including one interrupted before any host could report it.
#[tokio::test]
async fn an_outcome_already_reported_is_not_announced_as_news() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let reported = task_fixture(&store, session_id, "cargo build").await;
    let unreported = task_fixture(&store, session_id, "sleep 600").await;
    for task in [&reported, &unreported] {
        store
            .background_store()
            .finish_background_task(&task.id, meka_base::task::TaskStatus::Completed, None, None)
            .await
            .expect("finish");
    }

    // Delivered without being announced, which is exactly what a screen turn leaves behind.
    store
        .background_store()
        .mark_background_tasks_delivered(std::slice::from_ref(&reported.id))
        .await
        .expect("mark delivered");

    let unannounced = store
        .background_store()
        .list_unannounced_background_tasks(session_id)
        .await
        .expect("list unannounced");
    assert_eq!(
        unannounced.iter().map(|task| &task.id).collect::<Vec<_>>(),
        vec![&unreported.id],
        "only the outcome nobody has had is news"
    );

    store
        .background_store()
        .mark_background_tasks_announced(std::slice::from_ref(&unreported.id))
        .await
        .expect("mark announced");
    assert!(
        store
            .background_store()
            .list_unannounced_background_tasks(session_id)
            .await
            .expect("list unannounced")
            .is_empty(),
        "and it is announced once, not on every poll"
    );
}

/// A task in flight when the process died would otherwise leave the agent waiting on a report
/// that can never arrive, having usually already promised one.
#[tokio::test]
async fn the_sweep_retires_tasks_left_running_by_a_dead_process() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    task_fixture(&store, session_id, "sleep 600").await;

    let swept = store
        .background_store()
        .sweep_interrupted_background_tasks(session_id)
        .await
        .expect("sweep");
    assert_eq!(swept, 1);

    let undelivered = store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("list undelivered");
    assert_eq!(undelivered.len(), 1);
    assert_eq!(
        undelivered[0].status,
        meka_base::task::TaskStatus::Interrupted,
        "the agent must be told the work stopped, not left waiting"
    );

    // Idempotent: a second attach must not re-report what the first already retired.
    assert_eq!(
        store
            .background_store()
            .sweep_interrupted_background_tasks(session_id)
            .await
            .expect("second sweep"),
        0
    );
}

/// The shape a `--oneshot` resume hits: the previous process died mid-task, so the sweep
/// produces an outcome that no task in *this* process is waiting on. A host that only looked
/// for outcomes when it had started something itself would answer the prompt and exit with that
/// report still sitting undelivered.
#[tokio::test]
async fn a_swept_outcome_is_pending_for_a_process_that_started_nothing() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    task_fixture(&store, session_id, "sleep 400").await;

    // A fresh process takes the session: it holds no handles, and the sweep is all it knows.
    store
        .background_store()
        .sweep_interrupted_background_tasks(session_id)
        .await
        .expect("sweep");

    let ready = store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("list undelivered");
    assert_eq!(ready.len(), 1, "the report must be waiting to be collected");
    assert_eq!(ready[0].status, meka_base::task::TaskStatus::Interrupted);
}

/// A canceled task whose work happens to finish a moment later must not overwrite the
/// cancellation and report success.
#[tokio::test]
async fn the_first_terminal_write_wins() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let task = task_fixture(&store, session_id, "sleep 600").await;

    store
        .background_store()
        .finish_background_task(&task.id, meka_base::task::TaskStatus::Canceled, None, None)
        .await
        .expect("cancel");
    store
        .background_store()
        .finish_background_task(
            &task.id,
            meka_base::task::TaskStatus::Completed,
            Some("finished anyway".to_string()),
            None,
        )
        .await
        .expect("late completion is accepted but ignored");

    let undelivered = store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("list undelivered");
    assert_eq!(undelivered[0].status, meka_base::task::TaskStatus::Canceled);
    assert!(undelivered[0].outcome.is_none());
}

#[tokio::test]
async fn resolve_background_task_by_prefix() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let task = task_fixture(&store, session_id, "sleep 60").await;

    let found = store
        .background_store()
        .resolve_background_task(&task.id[..8], Some(session_id))
        .await
        .expect("resolve")
        .expect("matched");
    assert_eq!(found.id, task.id);

    assert!(
        store
            .background_store()
            .resolve_background_task("zzzzzzzz", Some(session_id))
            .await
            .expect("resolve")
            .is_none()
    );
}

/// A prefix resolves among one session's tasks when the caller names the session, and among every
/// session's when it names none: a task of another session is no match inside one, and a prefix
/// two tasks begin is refused, not picked from, wherever the second one is.
#[tokio::test]
async fn a_task_prefix_resolves_within_one_session_or_across_every_session() {
    let store = Store::for_test().await;
    let mine = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let theirs = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    for (id, session_id) in [
        ("aaaa1111-0000-4000-8000-000000000000", mine),
        ("aaaa2222-0000-4000-8000-000000000000", mine),
        ("bbbb1111-0000-4000-8000-000000000000", theirs),
        ("aaaa1112-0000-4000-8000-000000000000", theirs),
    ] {
        store
            .background_store()
            .start_background_task(&BackgroundTask {
                id: id.to_string(),
                session_id,
                tool: "shell_execute".to_string(),
                label: "planted".to_string(),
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
            .expect("plant a task");
    }
    let background = store.background_store();
    let resolve = |prefix: &'static str, within: Option<Uuid>| {
        let background = background.clone();
        async move { background.resolve_background_task(prefix, within).await }
    };

    let found = resolve("aaaa2", Some(mine)).await.expect("resolve");
    assert_eq!(
        found.map(|task| task.id).as_deref(),
        Some("aaaa2222-0000-4000-8000-000000000000"),
        "a unique prefix names its task"
    );
    assert!(
        resolve("bbbb", Some(mine))
            .await
            .expect("resolve")
            .is_none(),
        "another session's task is no match inside this one"
    );
    let found = resolve("BBBB", None).await.expect("resolve");
    assert_eq!(
        found.map(|task| task.session_id),
        Some(theirs),
        "and is found across every session's, in either case"
    );
    assert!(
        resolve("cccc", None).await.expect("resolve").is_none(),
        "a prefix no task begins names none"
    );

    let found = resolve("aaaa111", Some(mine)).await.expect("resolve");
    assert_eq!(
        found.map(|task| task.id).as_deref(),
        Some("aaaa1111-0000-4000-8000-000000000000"),
        "a prefix another session's task shares is unique inside this one"
    );
    let ambiguous = resolve("aaaa111", None)
        .await
        .expect_err("two sessions' tasks begin it");
    assert_eq!(
        ambiguous.to_string(),
        "task id 'aaaa111' is ambiguous; it matches 2 tasks"
    );
    assert!(
        resolve("aaaa", Some(mine)).await.is_err(),
        "and two of one session's tasks are as ambiguous inside it"
    );
}

#[tokio::test]
async fn deleting_a_session_cascades_to_its_background_tasks() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    task_fixture(&store, session_id, "sleep 600").await;

    store
        .delete_session(session_id)
        .await
        .expect("delete session");

    assert!(
        store
            .background_store()
            .list_background_tasks(session_id)
            .await
            .expect("list")
            .is_empty()
    );
}
