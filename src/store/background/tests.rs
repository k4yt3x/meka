use super::*;

async fn task_fixture(
    store: &Store,
    session_id: Uuid,
    label: &str,
) -> meka_base::task::BackgroundTask {
    let task = meka_base::task::BackgroundTask {
        id: Uuid::new_v4().to_string(),
        session_id,
        tool: "shell_execute".to_string(),
        label: label.to_string(),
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
        .expect("start background task");
    task
}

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

/// Two claimers, one row, exactly one winner.
///
/// Listing and stamping are two statements, and there are now two claimers per host: a poller
/// and whichever turn the user sends. Both can read the same row as undelivered before either
/// writes, so the `WHERE delivered_at IS NULL` on the stamp is the only arbiter -- without it
/// both render the same outcome and the model is told twice.
///
/// Two managers over one file on disk, not two clones of one store: a clone shares an
/// `Arc<Connection>` and therefore one worker thread, so the two claims cannot interleave and
/// the test proves only that the statement is atomic against itself. Separate connections are
/// what a second Meka process actually is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_one_of_two_racing_claimers_takes_each_outcome() {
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
    for index in 0..ROWS {
        let task = task_fixture(&store, session_id, &format!("job {index}")).await;
        store
            .background_store()
            .finish_background_task(&task.id, meka_base::task::TaskStatus::Completed, None, None)
            .await
            .expect("finish");
    }

    let first = {
        let store = store.clone();
        tokio::spawn(async move { crate::background::claim_outcomes_now(&store, session_id).await })
    };
    let second = {
        let store = rival;
        tokio::spawn(async move { crate::background::claim_outcomes_now(&store, session_id).await })
    };
    let (first, second) = (first.await.expect("join"), second.await.expect("join"));

    let mut seen: Vec<String> = first
        .iter()
        .chain(second.iter())
        .map(|task| task.id.clone())
        .collect();
    let total = seen.len();
    seen.sort();
    seen.dedup();
    assert_eq!(
        total, ROWS,
        "every outcome must be claimed exactly once across both claimers, not {total}"
    );
    assert_eq!(
        seen.len(),
        ROWS,
        "and no id may appear in both claims: that is one outcome delivered twice"
    );
    assert!(
        store
            .background_store()
            .list_undelivered_background_tasks(session_id)
            .await
            .expect("list undelivered")
            .is_empty(),
        "and nothing may be left behind"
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
            .expect("deliver"),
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

/// A task that goes terminal between the poller's two queries is still announced.
///
/// The sweep asks `list_unannounced_background_tasks` and then, separately,
/// `list_undelivered_background_tasks`. A task finishing in the gap is absent from the first
/// and present in the second, so it was delivered and then unannounceable forever -- both
/// pools exclude a delivered row. Announcing the claimed batch as well closes it, and is
/// idempotent because the stamp is a compare-and-swap.
#[tokio::test]
async fn a_task_finishing_between_the_two_queries_is_still_announced() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");

    // The announce pass runs first and sees nothing: the task is still running.
    let early = store
        .background_store()
        .list_unannounced_background_tasks(session_id)
        .await
        .expect("list unannounced");
    let task = task_fixture(&store, session_id, "cargo build").await;
    assert!(
        early.iter().all(|seen| seen.id != task.id),
        "the task must not be in the earlier snapshot"
    );

    // It finishes in the gap, so the delivery pass is the first to see it.
    store
        .background_store()
        .finish_background_task(&task.id, meka_base::task::TaskStatus::Completed, None, None)
        .await
        .expect("finish");
    let claimed = crate::background::claim_outcomes_now(&store, session_id).await;
    assert_eq!(claimed.len(), 1, "the delivery pass claims it");
    assert!(
        claimed[0].announced_at.is_none(),
        "and it is still unannounced at the point the caller must act on"
    );

    // Which is why the claimed batch is announced too: nothing else ever can.
    let ids: Vec<String> = claimed.iter().map(|task| task.id.clone()).collect();
    let won = store
        .background_store()
        .mark_background_tasks_announced(&ids)
        .await
        .expect("announce");
    assert_eq!(won, ids, "the claim is the last chance to announce it");
    assert!(
        store
            .background_store()
            .list_unannounced_background_tasks(session_id)
            .await
            .expect("list unannounced")
            .is_empty(),
        "and afterwards no pool can return it: a delivered row is excluded from both"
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
        .resolve_background_task(session_id, &task.id[..8])
        .await
        .expect("resolve")
        .expect("matched");
    assert_eq!(found.id, task.id);

    assert!(
        store
            .background_store()
            .resolve_background_task(session_id, "zzzzzzzz")
            .await
            .expect("resolve")
            .is_none()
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
