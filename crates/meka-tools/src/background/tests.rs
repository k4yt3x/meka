use meka_base::task::TaskStatus;
use meka_store::{Store, background::testing::task_fixture};

use super::*;

fn task(status: TaskStatus, outcome: Option<&str>) -> BackgroundTask {
    BackgroundTask {
        id: "7f3a1c22-0000-0000-0000-000000000000".to_string(),
        session_id: Uuid::nil(),
        tool: "shell_execute".to_string(),
        label: "cargo test --all".to_string(),
        status,
        outcome: outcome.map(str::to_string),
        scratchpad_entry: None,
        started_at: Utc::now() - chrono::Duration::seconds(90),
        finished_at: Some(Utc::now()),
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    }
}

/// A task told to stop is still registered until its work has ended, and is no longer one a
/// move to another session waits for: what was asked of it has been asked.
#[tokio::test]
async fn a_task_told_to_stop_is_no_longer_counted_as_unstopped() {
    let tasks = BackgroundTasks::default();
    let session_id = Uuid::new_v4();
    for id in ["one", "two"] {
        assert!(
            tasks
                .try_reserve(
                    id.to_string(),
                    session_id,
                    tokio_util::sync::CancellationToken::new(),
                    4,
                )
                .await
        );
    }
    assert_eq!(tasks.unstopped_count_all().await, 2);

    assert!(tasks.cancel("one").await);
    assert_eq!(tasks.unstopped_count_all().await, 1);
    assert_eq!(
        tasks.running_count(session_id).await,
        2,
        "both are still registered"
    );

    tasks.cancel_all(TaskStatus::Canceled).await;
    assert_eq!(tasks.unstopped_count_all().await, 0);
}

/// The ceiling has to hold against the sibling calls in one assistant message, which
/// `execute_tool_calls` dispatches concurrently: counting and then registering separately lets
/// every call read "zero running" and start.
#[tokio::test]
async fn the_ceiling_holds_against_concurrent_reservations() {
    let tasks = BackgroundTasks::default();
    let session_id = Uuid::new_v4();

    let attempts: Vec<_> = (0..8)
        .map(|index| {
            let tasks = tasks.clone();
            tokio::spawn(async move {
                tasks
                    .try_reserve(
                        format!("task-{index}"),
                        session_id,
                        tokio_util::sync::CancellationToken::new(),
                        3,
                    )
                    .await
            })
        })
        .collect();

    let mut granted = 0;
    for attempt in attempts {
        if attempt.await.expect("join") {
            granted += 1;
        }
    }
    assert_eq!(
        granted, 3,
        "exactly the ceiling, no matter the interleaving"
    );
    assert_eq!(tasks.running_count(session_id).await, 3);
}

/// A start that fails after reserving must hand the slot back, or the ceiling shrinks for the
/// rest of the session.
#[tokio::test]
async fn a_released_reservation_frees_its_slot() {
    let tasks = BackgroundTasks::default();
    let session_id = Uuid::new_v4();
    let token = tokio_util::sync::CancellationToken::new;

    assert!(
        tasks
            .try_reserve("a".to_string(), session_id, token(), 1)
            .await
    );
    assert!(
        !tasks
            .try_reserve("b".to_string(), session_id, token(), 1)
            .await
    );

    tasks.forget("a").await;
    assert!(
        tasks
            .try_reserve("b".to_string(), session_id, token(), 1)
            .await
    );
}

/// Canceling and leaving is not enough: the task has to be given the chance to act on it.
///
/// `/exit` returns straight into `Runtime::shutdown_background`, which drops every task where
/// it stands. A task parked at an await is then never polled again, so the cleanup that follows
/// its cancellation check (killing its process group, writing its terminal row) never happens.
/// The task here records the same way: it observes the token, then does one more await before
/// setting the flag.
#[tokio::test]
async fn canceling_every_task_and_waiting_lets_them_run_their_cleanup() {
    let tasks = BackgroundTasks::default();
    let session_id = Uuid::new_v4();
    let token = tokio_util::sync::CancellationToken::new();
    let cleaned_up = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    assert!(
        tasks
            .try_reserve("a".to_string(), session_id, token.clone(), 4)
            .await
    );
    let join = tokio::spawn({
        let cleaned_up = std::sync::Arc::clone(&cleaned_up);
        async move {
            token.cancelled().await;
            tokio::task::yield_now().await;
            cleaned_up.store(true, std::sync::atomic::Ordering::Release);
        }
    });
    tasks.attach("a", join).await;

    assert_eq!(tasks.cancel_all(TaskStatus::Interrupted).await, 1);
    tasks.wait_all().await;

    assert!(
        cleaned_up.load(std::sync::atomic::Ordering::Acquire),
        "the task must have reached its cleanup before the wait returned",
    );
    assert_eq!(
        tasks.running_count(session_id).await,
        0,
        "and the registry must be empty afterwards",
    );
}

/// A stop records its word for every task still running before it signals them, so the work,
/// which records its own interruption as a failure, finds the row already terminal. A second
/// connection holds the write lock for a while as the stop begins: a stop that records first
/// waits on it and cannot have signaled inside that while, where one that signaled first would
/// have.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_records_its_word_before_the_work_records_a_failure() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let store = meka_store::Store::open(
        &path,
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    let session_id = store
        .create_session(None, "p".to_string())
        .await
        .expect("session");
    let tasks = BackgroundTasks::default();
    let token = tokio_util::sync::CancellationToken::new();
    let row = BackgroundTask {
        session_id,
        status: TaskStatus::Running,
        finished_at: None,
        ..task(TaskStatus::Running, None)
    };
    let background = store.background_store();
    background.start_background_task(&row).await.expect("start");
    assert!(
        tasks
            .try_reserve(row.id.clone(), session_id, token.clone(), 4)
            .await
    );
    let (locked, held) = std::sync::mpsc::channel();
    let holder = std::thread::spawn({
        let (token, path) = (token.clone(), path.clone());
        move || {
            let connection = rusqlite::Connection::open(&path).expect("second connection");
            connection
                .execute_batch("BEGIN IMMEDIATE")
                .expect("the write lock");
            locked.send(()).expect("say it is held");
            let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
            while !token.is_cancelled() && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let signaled_while_held = token.is_cancelled();
            connection.execute_batch("ROLLBACK").expect("let go");
            signaled_while_held
        }
    });
    held.recv().expect("the lock is held");

    assert_eq!(
        tasks.stop_all(&background, TaskStatus::Interrupted).await,
        1
    );

    assert!(
        !holder.join().expect("the holder"),
        "the signal waited for the record"
    );
    let recorded = background
        .list_background_tasks(session_id)
        .await
        .expect("tasks");
    assert_eq!(recorded[0].status, TaskStatus::Interrupted);
}

/// A stop that lands while a task's row is still being written records nothing for it, so the
/// task's own outcome reports the stop: the failure its interruption reads as is recorded as
/// the stop's status, where a task no stop signaled still fails and one that succeeded keeps
/// its outcome.
#[tokio::test]
async fn a_task_stopped_before_its_row_landed_reports_the_stop() {
    let store = meka_store::Store::for_test().await;
    let session_id = store
        .create_session(None, "p".to_string())
        .await
        .expect("session");
    let tasks = BackgroundTasks::default();
    let row = BackgroundTask {
        session_id,
        status: TaskStatus::Running,
        finished_at: None,
        ..task(TaskStatus::Running, None)
    };
    let token = tokio_util::sync::CancellationToken::new();
    assert!(
        tasks
            .try_reserve(row.id.clone(), session_id, token.clone(), 4)
            .await
    );
    let background = store.background_store();
    assert_eq!(
        tasks.stop_all(&background, TaskStatus::Interrupted).await,
        1
    );
    assert!(token.is_cancelled());

    background.start_background_task(&row).await.expect("start");
    let status = tasks.outcome_status(&row.id, true).await;
    background
        .finish_background_task(&row.id, status, Some("interrupted".to_string()), None)
        .await
        .expect("finish");
    let recorded = background
        .list_background_tasks(session_id)
        .await
        .expect("tasks");
    assert_eq!(recorded[0].status, TaskStatus::Interrupted);
    assert_eq!(
        tasks.outcome_status(&row.id, false).await,
        TaskStatus::Completed
    );
    assert_eq!(
        tasks.outcome_status("unstopped", true).await,
        TaskStatus::Failed
    );
}

/// The ceiling is per session, so one session filling it must not starve another.
#[tokio::test]
async fn the_ceiling_is_per_session() {
    let tasks = BackgroundTasks::default();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let token = tokio_util::sync::CancellationToken::new;

    assert!(tasks.try_reserve("a".to_string(), first, token(), 1).await);
    assert!(!tasks.try_reserve("b".to_string(), first, token(), 1).await);
    assert!(tasks.try_reserve("c".to_string(), second, token(), 1).await);
}

#[test]
fn status_round_trips_through_its_string() {
    for status in [
        TaskStatus::Running,
        TaskStatus::Completed,
        TaskStatus::Failed,
        TaskStatus::Canceled,
        TaskStatus::Interrupted,
    ] {
        assert_eq!(status.name().parse::<TaskStatus>(), Ok(status));
    }
    assert!("wedged".parse::<TaskStatus>().is_err());
}

#[test]
fn render_names_the_task_and_what_happened() {
    let rendered = render_outcomes(&[task(TaskStatus::Completed, Some("42 passed"))]);
    assert!(rendered.contains("7f3a1c22"), "{rendered}");
    assert!(rendered.contains("cargo test --all"), "{rendered}");
    assert!(rendered.contains("finished"), "{rendered}");
    assert!(rendered.contains("42 passed"), "{rendered}");
}

/// A shell's output ends with a newline; the report ends with its own, so the output's would
/// only put a blank line under it, on every surface that shows the report.
#[test]
fn an_outputs_own_trailing_newline_is_not_carried_into_the_report() {
    let rendered = render_outcomes(&[task(TaskStatus::Completed, Some("42 passed\n\n"))]);
    assert!(rendered.ends_with(".\n\n> 42 passed\n"), "{rendered:?}");
}

/// A task's output is whatever its command or sub-agent printed, a fetched page included, and
/// the report is read in the user's role: no line of it may pass for the report's own header,
/// another task's, or a prompt after it.
#[test]
fn a_tasks_output_is_quoted_line_by_line_in_its_report() {
    let rendered = render_outcomes(&[task(
        TaskStatus::Completed,
        Some(meka_base::text::FORGING_PAYLOAD),
    )]);
    meka_base::text::assert_payload_is_quoted(&rendered);
}

/// Each terminal state has to read differently: "your build failed" and "your build never ran"
/// call for different next moves.
#[test]
fn each_terminal_status_reads_differently() {
    let headlines: Vec<String> = [
        TaskStatus::Completed,
        TaskStatus::Failed,
        TaskStatus::Canceled,
        TaskStatus::Interrupted,
    ]
    .into_iter()
    .map(|status| render_outcomes(&[task(status, None)]))
    .collect();
    for (index, first) in headlines.iter().enumerate() {
        for second in headlines.iter().skip(index + 1) {
            assert_ne!(first, second);
        }
    }
}

#[test]
fn several_outcomes_coalesce_into_one_turn() {
    let rendered = render_outcomes(&[
        task(TaskStatus::Completed, Some("one")),
        task(TaskStatus::Failed, Some("two")),
    ]);
    assert!(rendered.contains("tasks (2)"), "{rendered}");
    assert!(
        rendered.contains("one") && rendered.contains("two"),
        "{rendered}"
    );
}

/// Outcome text is a shell command's stdout or a sub-agent's prose. Either can carry a bidi
/// override or a terminal escape, and both are rendered to the user on the way past.
#[test]
fn outcome_text_is_sanitized() {
    let rendered = render_outcomes(&[task(
        TaskStatus::Completed,
        Some("done\u{202E}gnihtemos rehto"),
    )]);
    assert!(!rendered.contains('\u{202E}'), "{rendered}");
}

#[test]
fn split_outcome_spills_only_when_oversized() {
    let (inline, spilled) = split_outcome("short");
    assert_eq!(inline, "short");
    assert!(spilled.is_none());

    let long = "x".repeat(OUTCOME_INLINE_BYTES + 100);
    let (inline, spilled) = split_outcome(&long);
    assert_eq!(inline.len(), OUTCOME_INLINE_BYTES);
    assert_eq!(spilled.as_deref(), Some(long.as_str()));
}

/// The limit bounds what lands in the conversation, which is measured in bytes. Cutting in
/// characters would let a multi-byte log carry several times the budget inline, and just past
/// the threshold the "head" would be the whole output.
#[test]
fn split_outcome_bounds_multibyte_output_by_bytes() {
    // Over the limit in bytes (three each), comfortably under it in characters.
    let log = "√".repeat(OUTCOME_INLINE_BYTES / 2);
    assert!(log.len() > OUTCOME_INLINE_BYTES);
    assert!(log.chars().count() < OUTCOME_INLINE_BYTES);

    let (inline, spilled) = split_outcome(&log);
    assert!(inline.len() <= OUTCOME_INLINE_BYTES, "{}", inline.len());
    assert!(
        inline.len() < log.len(),
        "a spilled outcome must not also carry the whole log inline",
    );
    assert_eq!(spilled.as_deref(), Some(log.as_str()));
}

#[test]
fn spill_entry_name_is_unique_per_task() {
    assert_ne!(
        spill_entry_name("7f3a1c22-aaaa", "shell_execute"),
        spill_entry_name("91bd0e44-bbbb", "shell_execute"),
    );
    assert!(spill_entry_name("7f3a1c22-aaaa", "shell_execute").contains("7f3a1c22"));
}

#[test]
fn spilled_outcome_names_its_entry() {
    let mut spilled = task(TaskStatus::Completed, Some("head of the log"));
    spilled.scratchpad_entry = Some("task_7f3a1c22_execute_command".to_string());
    let rendered = render_outcomes(&[spilled]);
    assert!(
        rendered.contains("task_7f3a1c22_execute_command"),
        "{rendered}"
    );
}

/// Only a cancellation is somebody's deliberate act, so only a cancellation waits.
///
/// Every terminal outcome still reaches the model; this decides whether reaching it is worth a
/// turn nobody asked for. Written over the whole enum rather than the two cases that motivated
/// it, so a status added later has to answer the question rather than inherit an answer.
#[test]
fn only_a_cancellation_waits_for_a_turn_that_was_happening_anyway() {
    for status in [
        TaskStatus::Running,
        TaskStatus::Completed,
        TaskStatus::Failed,
        TaskStatus::Interrupted,
    ] {
        assert!(
            status.wakes_a_host(),
            "{} is nobody's decision, so the agent has to be told when it happens",
            status.name()
        );
    }
    assert!(
        !TaskStatus::Canceled.wakes_a_host(),
        "whoever canceled it already knows, and a stop command must not start a turn"
    );
}

/// A caller reports what the stamp gave it, not what it read a moment earlier.
///
/// Two claimers reading the same row as unclaimed is ordinary, the compare-and-swap picks one,
/// and a loser that reports its snapshot anyway delivers the outcome a second time.
#[test]
fn a_report_carries_only_the_outcomes_the_stamp_won() {
    // Distinct ids: the shared fixture hands out a fixed one, and a filter keyed on id cannot
    // be tested with two rows that carry the same one.
    let mut won = task(TaskStatus::Completed, Some("built"));
    won.id = "11111111-0000-0000-0000-000000000000".to_string();
    let mut lost = task(TaskStatus::Canceled, None);
    lost.id = "22222222-0000-0000-0000-000000000000".to_string();
    let read = vec![won.clone(), lost.clone()];

    let reported = only_what_was_won(read.clone(), std::slice::from_ref(&won));
    assert_eq!(
        reported.iter().map(|task| &task.id).collect::<Vec<_>>(),
        vec![&won.id],
        "the row this caller lost must not be reported by it"
    );
    assert!(
        only_what_was_won(read.clone(), &[]).is_empty(),
        "a caller that won nothing reports nothing"
    );
    assert_eq!(
        only_what_was_won(read, &[won, lost]).len(),
        2,
        "and winning everything reports everything"
    );
}

/// A prompt carrying an outcome is never withdrawn, whatever the schedule asked for.
///
/// The branch only matters when a turn fails, so nothing that drives a successful turn can see
/// it. Withdrawing a carrier prompt destroys the only copy of the outcome: the row was stamped
/// delivered before the turn began and `list_undelivered_background_tasks` never returns it
/// again.
#[test]
fn a_prompt_carrying_an_outcome_is_never_withdrawn() {
    let carried = [task(TaskStatus::Canceled, None)];
    for asked in [
        meka_base::conversation::PromptRetention::Keep,
        meka_base::conversation::PromptRetention::Withdraw,
    ] {
        assert_eq!(
            retention_carrying(&carried, asked),
            meka_base::conversation::PromptRetention::Keep,
            "an outcome rides on this prompt, so a failure must not take it with it"
        );
    }
    assert_eq!(
        retention_carrying(&[], meka_base::conversation::PromptRetention::Withdraw),
        meka_base::conversation::PromptRetention::Withdraw,
        "and a schedule carrying only its own prompt keeps the schedule's answer: the next occurrence \
             regenerates it"
    );
    assert_eq!(
        retention_carrying(&[], meka_base::conversation::PromptRetention::Keep),
        meka_base::conversation::PromptRetention::Keep
    );
}

/// The notice rides on a prompt rather than standing as a message of its own.
///
/// A lone user message opens a turn (`meka_base::conversation::opens_turn`), so one nobody answers
/// is a boundary with no turn behind it: `/rewind 1` cuts there instead of at the user's last
/// exchange, compaction reads the conversation as ending on an unanswered prompt, and the next
/// real prompt goes out as a second consecutive user turn.
#[test]
fn an_outcome_joins_a_prompt_rather_than_becoming_one() {
    let task = BackgroundTask {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: uuid::Uuid::new_v4(),
        tool: "shell_execute".to_string(),
        label: "sleep 900".to_string(),
        status: TaskStatus::Canceled,
        outcome: None,
        scratchpad_entry: None,
        announced_at: None,
        started_at: chrono::Utc::now(),
        finished_at: Some(chrono::Utc::now()),
        delivered_at: None,
        subagent_id: None,
    };
    let joined = render_outcomes_riding(std::slice::from_ref(&task));

    assert!(
        joined.contains("was canceled"),
        "the outcome has to be in it: {joined}"
    );
    assert!(
        !joined.contains("Pick the work back up from here"),
        "the standalone trailer instructs the model to resume the canceled work, which is \
             wrong above somebody else's question: {joined}"
    );
    assert!(
        render_outcomes(std::slice::from_ref(&task)).contains("Pick the work back up from here"),
        "while the standalone form, which is the whole prompt, still says it"
    );
}

fn task_that_ran(id: &str, status: TaskStatus, seconds: i64) -> BackgroundTask {
    let finished_at = Utc::now();
    BackgroundTask {
        id: id.to_string(),
        started_at: finished_at - chrono::Duration::seconds(seconds),
        finished_at: Some(finished_at),
        outcome: Some("ok\n".to_string()),
        ..task(status, None)
    }
}

/// One task names how it ended and how long it ran; a batch names each task and its end. The
/// output is never in it.
#[test]
fn a_report_direction_names_the_tasks_and_how_they_ended() {
    let one = report_direction(&[task_that_ran(
        "3881c9c6-0000-4000-8000-000000000000",
        TaskStatus::Completed,
        30,
    )]);
    assert_eq!(one, "Background task 3881c9c6 finished after 30s");
    let two = report_direction(&[
        task_that_ran(
            "3881c9c6-0000-4000-8000-000000000000",
            TaskStatus::Failed,
            5,
        ),
        task_that_ran(
            "7f3a1c22-0000-4000-8000-000000000000",
            TaskStatus::Canceled,
            5,
        ),
    ]);
    assert_eq!(
        two,
        "2 background tasks: 3881c9c6 failed, 7f3a1c22 was canceled"
    );
    assert!(!one.contains("ok") && !two.contains("ok"));
}

/// The mid-turn form tells the model to carry on, where the standalone form has it pick the
/// work back up and the riding form answer what follows.
#[test]
fn the_mid_turn_form_tells_the_model_to_carry_on() {
    let tasks = [task(TaskStatus::Completed, Some("ok"))];
    let mid_turn = render_outcomes_mid_turn(&tasks);
    assert!(
        mid_turn.starts_with("[Background task reporting at ")
            && mid_turn.contains("Carry on with them in mind")
            && !mid_turn.contains("answer what follows")
            && !mid_turn.contains("Pick the work back up"),
        "{mid_turn}"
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
