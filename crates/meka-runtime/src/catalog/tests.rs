//! The catalog on the real engine, through runtimes over a store file in a temporary directory as
//! the process's own tests open them: two over one file stand in for two processes. Every test
//! paces itself on an event, an answer or a claim it holds; a wait a deadlock would make endless
//! is bounded by [`within`].

use std::path::PathBuf;

use futures::FutureExt;
use meka_base::{
    conversation::{CompactionRecord, Event as LogEvent},
    inbox::InboxState,
    permission::Permission,
    turn::{TurnSource, TurnStatus},
};
use meka_provider::mock::{MockEvent, MockStopReason, text_round};
use meka_store::HistoryEdge as StoreEdge;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{
    event::{
        Answer as PromptAnswer, ApprovalAnswer, Event, PromptEvent, ReadFrom, SessionState,
        TurnEvent, Work,
    },
    handle::{TurnAdmitted, Undelivered},
    observer::{Observer, Subscription},
    process::{
        NewSession, Serves,
        tests::{
            CONFIG, Install, Scripts, holding, idle_after_a_minute, item, lock_is_free,
            lose_its_profile, next_end, registered, row, run_a_turn, says, stalled, stored, wait,
            within,
        },
    },
    session::tests::fire_next,
    stream::ProcessSubscription,
};

/// Let the store answer `rounds` reads of the test's, one after the other: on the store's one
/// connection, which serves in the order asked, each comes after what any task asked of it before,
/// so a task that could go on has gone on that far by then.
async fn the_store_answers(store: &meka_store::Store, rounds: usize) {
    for _ in 0..rounds {
        store
            .session_exists(Uuid::nil())
            .await
            .expect("the store answers");
        tokio::task::yield_now().await;
    }
}

/// Until a shutdown has closed `runtime`'s registry, as a create refused as leaving says.
async fn registry_closed(install: &Install, runtime: &Runtime) {
    while !runtime.is_leaving() {
        tokio::task::yield_now().await;
    }
    let refused = within(runtime.create(install.session())).await;
    assert!(
        matches!(refused, Err(MekaError::Leaving)),
        "the registry is closed"
    );
}

/// A claim on session `id` made by a task of its own, with its own abort handle, holding the
/// session's lock as an edit does, once it has been made.
async fn an_edit_holding(runtime: &Runtime, id: Uuid) -> tokio::task::JoinHandle<()> {
    let (hand, handed) = oneshot::channel::<AbortHandle>();
    let (claimed, made) = oneshot::channel::<()>();
    let task = tokio::spawn({
        let runtime = runtime.clone();
        async move {
            let me = handed.await.expect("its abort handle");
            let mut claim = match runtime.route(id, &me, |handle: &SessionHandle| handle.status()) {
                Ok(Route::Claimed(claim)) => claim,
                _ => panic!("session {id} is not claimed"),
            };
            claim.hold(runtime.assembly().store.lock_session(id).expect("the lock"));
            claimed.send(()).expect("the test waits");
            std::future::pending::<()>().await;
        }
    });
    hand.send(task.abort_handle()).expect("the task waits");
    within(made).await.expect("claimed");
    task
}

/// The turn the next start `subscription` is told of opens.
async fn next_start(subscription: &mut Subscription) -> Uuid {
    loop {
        let published = within(subscription.next())
            .await
            .expect("the subscription goes on");
        if let Event::Turn(TurnEvent::Started(opening)) = &*published.event {
            return opening.turn_id;
        }
    }
}

/// A claim on session `id`, held by the test as an edit in flight holds it.
fn claimed(runtime: &Runtime, id: Uuid) -> (Claim, tokio::task::JoinHandle<()>) {
    let task = tokio::spawn(std::future::pending::<()>());
    match runtime.route(id, &task.abort_handle(), |handle: &SessionHandle| {
        handle.status()
    }) {
        Ok(Route::Claimed(claim)) => (claim, task),
        Ok(_) => panic!("session {id} is held here"),
        Err(refused) => panic!("refused a claim: {refused}"),
    }
}

/// A call of `name` with `input`, then a round that holds until `gate`.
fn calling(name: &str, input: serde_json::Value, gate: &CancellationToken) -> Vec<Vec<MockEvent>> {
    vec![
        vec![
            MockEvent::Usage {
                input_tokens: 1_200,
            },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: name.to_string(),
            },
            MockEvent::ToolUseEnd { input },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        holding(gate),
    ]
}

// The reads.

/// Every read of a dormant session leaves it dormant: nothing is registered, its lock is free, and
/// another process opens it at once.
#[tokio::test(start_paused = true)]
async fn the_reads_of_a_dormant_session_leave_it_dormant_and_its_lock_free() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("hi")]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "hello there").await;
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    let catalog = runtime.catalog();

    let page = within(catalog.list(SessionFilter::default(), Page::default()))
        .await
        .expect("listed");
    let listed = page
        .sessions
        .iter()
        .find(|listed| listed.record.id() == Some(id))
        .expect("listed");
    assert!(listed.live.is_none(), "{listed:?}");
    let shown = within(catalog.show(id)).await.expect("shown");
    assert!(shown.live.is_none(), "{shown:?}");
    within(catalog.search("hello", SessionFilter::default(), 10))
        .await
        .expect("searched");
    within(catalog.history(id, HistoryEdge::Before(None), 10))
        .await
        .expect("its history");
    within(catalog.context(id)).await.expect("its context");
    let turns = within(catalog.turns(id, None, 10))
        .await
        .expect("its turns");
    within(catalog.turn(id, turns.turns[0].id))
        .await
        .expect("its turn");
    within(catalog.inbox(id)).await.expect("its inbox");
    within(catalog.blob(id, "nothing"))
        .await
        .expect_err("no such image");

    assert_eq!(runtime.registered_for_test(), 0, "nothing registered");
    assert!(lock_is_free(&store, id).await, "no lock held");
    let second = install.runtime(&scripts).await;
    within(second.session(id).status())
        .await
        .expect("another process opens it");
}

/// A read of a resident session is answered while the session serves no command, as while a turn
/// waits for its admission: what its task shows is read without its mailbox.
#[tokio::test(start_paused = true)]
async fn a_read_is_answered_while_the_session_serves_no_command() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let handle = runtime.session(id);
    within(handle.status()).await.expect("opens");
    let catalog = runtime.catalog();
    let go_on = handle.stall_for_test();

    let shown = within(catalog.show(id)).await.expect("shown");
    assert_eq!(shown.live.map(|live| live.state), Some(SessionState::Idle));
    within(catalog.list(SessionFilter::default(), Page::default()))
        .await
        .expect("listed");
    within(catalog.context(id)).await.expect("its context");
    within(catalog.inbox(id)).await.expect("its inbox");
    if go_on.send(()).is_err() {
        tracing::debug!("the session stopped waiting");
    }
}

/// A session whose opening has not ended is shown as opening, its settings read from its row.
#[tokio::test(start_paused = true)]
async fn a_session_that_is_opening_is_shown_as_opening() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    // A reply that takes its time to stop, so the session is still leaving as its successor opens.
    scripts.give(id, vec![stalled()]);
    let leaving = runtime.session(id);
    within(leaving.start(says("hello")))
        .await
        .expect("admitted");
    let released = leaving.release(Undelivered::Stay);
    within(leaving.status()).await.expect("leaving, it answers");
    let successor = runtime.session(id);
    let catalog = runtime.catalog();

    let shown = within(catalog.show(id)).await.expect("shown");
    assert_eq!(
        shown.live.as_ref().map(|live| live.state.clone()),
        Some(SessionState::Opening),
        "{shown:?}"
    );
    assert_eq!(shown.record.settings.profile, "test-profile");
    let page = within(catalog.list(SessionFilter::default(), Page::default()))
        .await
        .expect("listed");
    assert!(
        page.sessions.iter().any(|listed| {
            listed.record.id() == Some(id)
                && listed
                    .live
                    .as_ref()
                    .is_some_and(|live| live.state == SessionState::Opening)
        }),
        "{page:?}"
    );

    within(released).await.expect("released");
    within(successor.status())
        .await
        .expect("the successor opens");
}

/// What the session's task shows of the turn in flight is shown from its start to its end, with
/// the state that says it is busy with it.
#[tokio::test(start_paused = true)]
async fn the_turn_in_flight_is_shown_from_its_start_to_its_end() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    scripts.give(id, vec![holding(&gate)]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let catalog = runtime.catalog();
    within(handle.start(says("hold"))).await.expect("admitted");
    let turn = next_start(&mut events).await;

    let live = within(catalog.show(id))
        .await
        .expect("shown")
        .live
        .expect("resident");
    assert_eq!(live.turn.map(|opening| opening.turn_id), Some(turn));
    assert!(
        matches!(live.state, SessionState::Busy(Work::Turn { turn_id, .. }) if turn_id == turn),
        "{:?}",
        live.state
    );

    gate.cancel();
    next_end(&mut events).await;
    let live = within(catalog.show(id))
        .await
        .expect("shown")
        .live
        .expect("resident");
    assert_eq!(live.turn, None);
    assert_eq!(live.state, SessionState::Idle);
}

/// The turn in flight is shown at the level it opened at, by what the session's task shows and by
/// the turn's own record: a level the session moves to after the opening is the session's, not the
/// turn's. The record has no ending while the turn runs.
#[tokio::test(start_paused = true)]
async fn the_turn_in_flight_keeps_the_level_it_opened_at_when_the_sessions_level_changes() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    scripts.give(id, vec![holding(&gate)]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let catalog = runtime.catalog();
    within(handle.start(says("hold"))).await.expect("admitted");
    let turn = next_start(&mut events).await;
    within(catalog.set(id, SettingChange::Level(Permission::Workspace)))
        .await
        .expect("a level changes mid-turn");

    let shown = within(catalog.show(id)).await.expect("shown");
    assert_eq!(shown.record.settings.level, Permission::Workspace);
    let opening = shown
        .live
        .and_then(|live| live.turn)
        .expect("the turn in flight");
    assert_eq!(opening.turn_id, turn);
    assert_eq!(opening.source, TurnSource::Client);
    assert_eq!(
        opening.permission,
        Permission::Read,
        "a level that moved after the opening is not the turn's"
    );
    let record = within(catalog.turn(id, turn))
        .await
        .expect("the turn in flight");
    assert_eq!(record.id, turn);
    assert_eq!(record.source, TurnSource::Client);
    assert_eq!(
        record.permission,
        Permission::Read,
        "a level that moved after the opening is not the turn's"
    );
    assert!(
        record.status.is_none() && record.ended_at.is_none(),
        "{record:?}"
    );
    gate.cancel();
    next_end(&mut events).await;
}

/// The prompts open are shown as they open and as they close.
#[tokio::test(start_paused = true)]
async fn the_prompts_open_are_shown_as_they_open_and_close() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let created = within(runtime.create(NewSession {
        approvals: true,
        ..install.session()
    }))
    .await
    .expect("created");
    let id = created.id().expect("its row is written");
    within(created.release(Undelivered::Stay))
        .await
        .expect("released");
    let gate = CancellationToken::new();
    // A call above the session's level, put to a person as the approvals switch says.
    scripts.give(
        id,
        calling(
            "file_write",
            serde_json::json!({"path": "note.txt", "content": "words"}),
            &gate,
        ),
    );
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer {
        attends: Some(None),
        ..Observer::default()
    }))
    .await
    .expect("attached");
    let catalog = runtime.catalog();
    within(handle.start(says("write it")))
        .await
        .expect("admitted");
    let prompt = loop {
        let published = within(events.next()).await.expect("goes on");
        if let Event::Prompt(PromptEvent::Opened(prompt)) = &*published.event {
            break prompt.id;
        }
    };
    let shown = within(catalog.show(id)).await.expect("shown");
    assert_eq!(shown.live.map(|live| live.prompts_open), Some(1));

    within(handle.answer(
        events.id(),
        prompt,
        PromptAnswer::Approval(ApprovalAnswer::Deny),
    ))
    .await
    .expect("answered");
    loop {
        let published = within(events.next()).await.expect("goes on");
        if matches!(&*published.event, Event::Prompt(PromptEvent::Closed { .. })) {
            break;
        }
    }
    let shown = within(catalog.show(id)).await.expect("shown");
    assert_eq!(shown.live.map(|live| live.prompts_open), Some(0));
    within(handle.stop(None)).await.expect("stopped");
}

/// The checklist and how full the context is are shown as the session tells them, and the
/// context read measures a resident session from what its task shows.
#[tokio::test(start_paused = true)]
async fn the_checklist_and_the_gauge_are_shown_as_the_session_tells_them() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    scripts.give(
        id,
        calling(
            "checklist_add",
            serde_json::json!({"items": ["write the plan"]}),
            &gate,
        ),
    );
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let catalog = runtime.catalog();
    within(handle.start(says("plan it")))
        .await
        .expect("admitted");
    let (mut checklist, mut measured) = (None, None);
    while checklist.is_none() || measured.is_none() {
        let published = within(events.next()).await.expect("goes on");
        match &*published.event {
            Event::Checklist(items) => checklist = Some(items.clone()),
            Event::Context { used, .. } => measured = Some(*used),
            _ => {}
        }
    }

    let live = within(catalog.show(id))
        .await
        .expect("shown")
        .live
        .expect("resident");
    assert_eq!(Some(live.checklist), checklist);
    assert_eq!(live.gauge.used, measured);
    let context = within(catalog.context(id)).await.expect("its context");
    assert_eq!(context.gauge.used, measured);
    assert!(context.gauge.window.is_some(), "{:?}", context.gauge);
    assert!(
        context.gauge.overhead.is_some(),
        "the round stamped what is not conversation: {:?}",
        context.gauge
    );
    within(handle.stop(None)).await.expect("stopped");
}

/// The context read holds what the model sees: a message a compaction kept as the history entry
/// it copies, under the turn that said it and when; the summary under no turn, numbered one past
/// the compactions below it; and the conversation's position. A dormant session's window is its
/// profile's, and nothing measured is said as unmeasured.
#[tokio::test(start_paused = true)]
async fn the_context_read_shows_a_kept_message_as_said_and_its_summary_under_no_turn() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let said_in = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            said_in,
            TurnSource::Client,
            Permission::Read,
            "2030-01-01T00:00:00+00:00",
        )
        .await
        .expect("a turn");
    let kept = vec![Message::user("one?"), Message::assistant_text("One.")];
    for message in &kept {
        store
            .save_event_marking_inbox(id, &LogEvent::Append(message.clone()), &[], Some(said_in))
            .await
            .expect("saved");
    }
    let said = store
        .history_page(id, StoreEdge::Before(None), 10)
        .await
        .expect("its history");
    wait(5).await;
    let compacting = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            compacting,
            TurnSource::Client,
            Permission::Read,
            "2030-01-01T00:01:00+00:00",
        )
        .await
        .expect("a turn");
    let boundary = LogEvent::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 2,
        record: CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(id, &boundary, &kept, Some(compacting))
        .await
        .expect("compacted");

    let context = within(runtime.catalog().context(id))
        .await
        .expect("its context");
    assert_eq!(context.messages.len(), 3, "{context:?}");
    let summary = &context.messages[0];
    assert_eq!(summary.turn_id, None, "a summary names no turn");
    assert_eq!(
        summary.summary.as_ref().map(|summary| summary.generation),
        Some(1)
    );
    for (shown, said) in context.messages[1..].iter().zip(&said.entries) {
        assert_eq!(shown.position, RowPosition(said.position));
        assert_eq!(shown.turn_id, Some(said_in));
        assert_eq!(shown.at.to_rfc3339(), said.created_at);
    }
    assert!(
        summary.position > RowPosition(said.entries[1].position),
        "the summary is at its compaction's position, after what it kept: {summary:?}"
    );
    assert_eq!(
        context.position,
        RowPosition(
            store
                .last_log_row(id)
                .await
                .expect("its end")
                .expect("rows")
        )
    );
    assert_eq!(context.generation, 1);
    assert_eq!(context.gauge.used, None);
    assert_eq!(context.gauge.overhead, None);
    assert!(context.gauge.window.is_some(), "{:?}", context.gauge);
}

/// A session compacted twice numbers the summary its context shows 2: one past the compactions its
/// log holds below the summary's boundary.
#[tokio::test(start_paused = true)]
async fn the_context_read_numbers_a_summary_by_the_compactions_below_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    for words in ["one?", "two?"] {
        store
            .save_event_marking_inbox(id, &LogEvent::Append(Message::user(words)), &[], None)
            .await
            .expect("saved");
        let boundary = LogEvent::CompactBoundary {
            summary: Message::user("the summary"),
            replaced_count: 1,
            record: CompactionRecord::for_test(),
            loaded_tools_snapshot: Default::default(),
            checklist_snapshot: Default::default(),
        };
        store
            .save_compaction(id, &boundary, &[], None)
            .await
            .expect("compacted");
    }

    let context = within(runtime.catalog().context(id))
        .await
        .expect("its context");
    let numbered: Vec<u64> = context
        .messages
        .iter()
        .filter_map(|entry| entry.summary.as_ref().map(|summary| summary.generation))
        .collect();
    assert_eq!(
        numbered,
        [2],
        "a summary is numbered one past the compactions below it"
    );
    assert_eq!(context.generation, 2);
}

/// A message a retry rewrote in place, an earlier turn's answer among them, is read in the context
/// as the history entry it rewrote, under the turn that said it and when, so a rewind to the
/// retrying turn leaves the earlier turn whole.
#[tokio::test(start_paused = true)]
async fn the_context_read_shows_a_message_a_retry_rewrote_under_the_turn_that_said_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let (said, retrying) = (Uuid::new_v4(), Uuid::new_v4());
    for turn in [said, retrying] {
        store
            .turn_store()
            .open_turn(
                id,
                turn,
                TurnSource::Client,
                Permission::Read,
                "2030-01-01T00:00:00+00:00",
            )
            .await
            .expect("a turn");
    }
    for (message, turn) in [
        (Message::user("one?"), said),
        (Message::assistant_text("One."), said),
        (Message::user("two?"), retrying),
    ] {
        store
            .save_event_marking_inbox(id, &LogEvent::Append(message), &[], Some(turn))
            .await
            .expect("saved");
    }
    let history = store
        .history_page(id, StoreEdge::Before(None), 10)
        .await
        .expect("its history");
    wait(5).await;
    store
        .save_event_marking_inbox(
            id,
            &LogEvent::Repair {
                replaced_count: 2,
                messages: vec![
                    Message::assistant_text("One, degraded."),
                    Message::user("two, degraded?"),
                ],
            },
            &[],
            Some(retrying),
        )
        .await
        .expect("repaired");

    let context = within(runtime.catalog().context(id))
        .await
        .expect("its context");
    let shown: Vec<(i64, Option<Uuid>, String)> = context
        .messages
        .iter()
        .map(|entry| (entry.position.0, entry.turn_id, entry.at.to_rfc3339()))
        .collect();
    let said_as: Vec<(i64, Option<Uuid>, String)> = history
        .entries
        .iter()
        .map(|entry| (entry.position, entry.turn_id, entry.created_at.clone()))
        .collect();
    assert_eq!(
        shown, said_as,
        "a message a retry rewrote is read as the entry it rewrote, under the turn that said it"
    );
    assert_eq!(
        edits::rewind_cut(&store, id, RewindTo::Turn(retrying))
            .await
            .expect("in the context"),
        meka_agent::RewindCut::Messages(1),
        "the cut leaves the earlier turn whole"
    );
}

/// A turn a compaction kept, once the turn sweep has taken the rows it was said in and left the
/// copy standing alone, is read in the context under the turn that said it and when, not under the
/// turn whose compaction wrote the copy: a rewind to the compacting turn cuts before that turn's
/// own words alone, and one to the kept turn takes it and the turn after it, two turns, as they
/// were said.
#[tokio::test(start_paused = true)]
async fn a_kept_turn_keeps_its_turn_and_time_in_the_context_once_retention_takes_its_rows() {
    let install = Install::new();
    let scripts = Scripts::new();
    // Serving nothing, so no poll has a tick to catch up on when the clock is moved on.
    let runtime = install.open(&scripts, Serves::Nothing).await.runtime;
    let store = runtime.store_for_test();
    let catalog = runtime.catalog();
    let id = stored(&install, &runtime).await;
    let said = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            said,
            TurnSource::Client,
            Permission::Read,
            &store.clock().now().to_rfc3339(),
        )
        .await
        .expect("a turn");
    let kept = [Message::user("kept"), Message::assistant_text("about kept")];
    for message in &kept {
        store
            .save_event_marking_inbox(id, &LogEvent::Append(message.clone()), &[], Some(said))
            .await
            .expect("saved");
    }
    let said_at: Vec<DateTime<Utc>> = within(catalog.context(id))
        .await
        .expect("its context")
        .messages
        .iter()
        .map(|entry| entry.at)
        .collect();
    store
        .turn_store()
        .close_turn(
            said,
            &meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
        )
        .await
        .expect("closed");
    tokio::time::advance(std::time::Duration::from_secs(90 * 24 * 60 * 60)).await;
    // A compaction inside the next turn keeps the first, then the turn goes on.
    let compacting = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            id,
            compacting,
            TurnSource::Client,
            Permission::Read,
            &store.clock().now().to_rfc3339(),
        )
        .await
        .expect("a turn");
    let boundary = LogEvent::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 2,
        record: CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    store
        .save_compaction(id, &boundary, &kept, Some(compacting))
        .await
        .expect("compacted");
    for message in [Message::user("next"), Message::assistant_text("Next.")] {
        store
            .save_event_marking_inbox(id, &LogEvent::Append(message), &[], Some(compacting))
            .await
            .expect("saved");
    }
    store
        .delete_expired_turns(store.clock().now() - chrono::Duration::days(30), None)
        .await
        .expect("swept");

    let context = within(catalog.context(id)).await.expect("its context");
    let turns: Vec<Option<Uuid>> = context.messages.iter().map(|entry| entry.turn_id).collect();
    assert_eq!(
        turns,
        [
            None,
            Some(said),
            Some(said),
            Some(compacting),
            Some(compacting)
        ],
        "a copy standing alone is read under the turn that said it"
    );
    let times: Vec<DateTime<Utc>> = context.messages[1..3]
        .iter()
        .map(|entry| entry.at)
        .collect();
    assert_eq!(times, said_at, "a copy standing alone is read as said when");
    assert_eq!(
        edits::rewind_cut(&store, id, RewindTo::Turn(compacting))
            .await
            .expect("in the context"),
        meka_agent::RewindCut::Messages(2),
        "the cut falls before the turn's own words"
    );
    assert_eq!(
        edits::rewind_cut(&store, id, RewindTo::Turn(said))
            .await
            .expect("in the context"),
        meka_agent::RewindCut::Messages(4),
        "the kept turn is a turn to rewind to"
    );
    let kept_turn = within(catalog.turn(id, said)).await;
    assert!(
        kept_turn.is_ok(),
        "the kept turn stays on record while its copy says it: {kept_turn:?}"
    );
    let messages: Vec<(Option<Uuid>, String)> =
        within(catalog.history(id, HistoryEdge::After(RowPosition(0)), 20))
            .await
            .expect("its history")
            .entries
            .iter()
            .filter_map(|recorded| match &recorded.row {
                crate::event::Row::Message { body, .. } => {
                    Some((recorded.turn_id, body.text_content()))
                }
                _ => None,
            })
            .collect();
    assert_eq!(
        messages.iter().map(|(turn, _)| *turn).collect::<Vec<_>>(),
        [Some(said), Some(said), Some(compacting), Some(compacting)],
        "the history says each message under the turn that said it"
    );
    assert_eq!(
        messages
            .iter()
            .filter(|(turn, _)| *turn == Some(compacting))
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>(),
        ["next", "Next."],
        "the compacting turn's own messages are its own"
    );
    let rewound = within(catalog.rewind(id, RewindTo::Turn(said), None))
        .await
        .expect("rewound");
    assert!(
        matches!(rewound.rewind.row, crate::event::Row::Rewind {
            turns: 2,
            ..
        }),
        "{:?}",
        rewound.rewind.row
    );
}

/// A listing pages on, filters by the canonical spelling of a directory, and adds what the task of
/// a session resident here shows.
#[tokio::test(start_paused = true)]
async fn a_listing_pages_filters_by_the_canonical_directory_and_adds_what_is_live() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let dormant = stored(&install, &runtime).await;
    let resident = stored(&install, &runtime).await;
    within(runtime.session(resident).status())
        .await
        .expect("opens");
    let catalog = runtime.catalog();

    let first = within(catalog.list(SessionFilter::default(), Page {
        limit: NonZeroU32::new(1),
        ..Page::default()
    }))
    .await
    .expect("listed");
    assert_eq!(first.sessions.len(), 1);
    let second = within(catalog.list(SessionFilter::default(), Page {
        limit: NonZeroU32::new(1),
        after: first.next.clone(),
        ..Page::default()
    }))
    .await
    .expect("listed");
    assert_eq!(second.sessions.len(), 1);
    assert_ne!(
        first.sessions[0].record.id(),
        second.sessions[0].record.id()
    );
    assert!(second.next.is_none());

    let spelled: PathBuf = install.work().join("..").join("work");
    let filtered = within(catalog.list(
        SessionFilter {
            cwd: Some(spelled),
            ..SessionFilter::default()
        },
        Page::default(),
    ))
    .await
    .expect("listed");
    assert_eq!(filtered.sessions.len(), 2, "{filtered:?}");
    for listed in &filtered.sessions {
        let live = listed.live.as_ref().map(|live| live.state.clone());
        if listed.record.id() == Some(resident) {
            assert_eq!(live, Some(SessionState::Idle));
        } else {
            assert_eq!(listed.record.id(), Some(dormant));
            assert_eq!(live, None);
        }
    }
}

/// A listing cuts a title derived from a session's first words at the width its page asks for,
/// and at the width every wire carries when it asks for none; a title a person set is whole.
#[tokio::test(start_paused = true)]
async fn a_listing_cuts_derived_titles_at_the_width_asked_else_at_the_wire_s() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let derived = stored(&install, &runtime).await;
    let wire = meka_base::conversation::TITLE_CHARS;
    store
        .save_event_marking_inbox(
            derived,
            &LogEvent::Append(meka_base::conversation::Message::user(
                "a".repeat(wire + 150),
            )),
            &[],
            None,
        )
        .await
        .expect("a first prompt");
    let set = stored(&install, &runtime).await;
    let titled = "b".repeat(wire);
    within(runtime.catalog().set(
        set,
        crate::handle::SettingChange::Title(Some(titled.clone())),
    ))
    .await
    .expect("titled");
    let titles = |page: Page| {
        let catalog = runtime.catalog();
        async move {
            let listed = within(catalog.list(SessionFilter::default(), page))
                .await
                .expect("listed");
            let title_of = |id: Uuid| {
                listed
                    .sessions
                    .iter()
                    .find(|listed| listed.record.id() == Some(id))
                    .and_then(|listed| listed.record.row.as_ref())
                    .map(|row| row.title.clone())
                    .expect("listed")
            };
            (title_of(derived), title_of(set))
        }
    };

    let (derived_title, set_title) = titles(Page::default()).await;
    assert_eq!(derived_title.chars().count(), wire);
    assert_eq!(set_title, titled);
    let (derived_title, set_title) = titles(Page {
        title_chars: Some(wire + 100),
        ..Page::default()
    })
    .await;
    assert_eq!(derived_title.chars().count(), wire + 100);
    assert_eq!(set_title, titled);
    let (derived_title, set_title) = titles(Page {
        title_chars: Some(12),
        ..Page::default()
    })
    .await;
    assert_eq!(derived_title.chars().count(), 12, "{derived_title:?}");
    assert_eq!(set_title, titled);
}

/// The latest session is the one updated last, not the one a pin puts at the head of a listing,
/// and none on a project no session is on.
#[tokio::test(start_paused = true)]
async fn the_latest_session_is_the_one_updated_last_past_a_pinned_one() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let older = stored(&install, &runtime).await;
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    let newer = stored(&install, &runtime).await;
    let catalog = runtime.catalog();
    within(catalog.set(older, SettingChange::Pinned(true)))
        .await
        .expect("pinned");
    let listed = within(catalog.list(SessionFilter::default(), Page::default()))
        .await
        .expect("listed");
    assert_eq!(listed.sessions[0].record.id(), Some(older), "the pin leads");
    assert_eq!(
        within(catalog.latest(None)).await.expect("asked"),
        Some(newer)
    );
    assert_eq!(
        within(catalog.latest(Some("elsewhere")))
            .await
            .expect("asked"),
        None
    );
}

/// The turns of a session are read from its rows, the history telling the rows each wrote under
/// it; a turn the session lacks, an image none of its messages holds and a session the store
/// lacks are refused.
#[tokio::test(start_paused = true)]
async fn the_turn_reads_answer_its_turns_and_refuse_what_the_session_lacks() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("hi")]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "hello").await;
    let catalog = runtime.catalog();

    let turns = within(catalog.turns(id, None, 10))
        .await
        .expect("its turns");
    assert_eq!(turns.turns.len(), 1);
    assert_eq!(turns.next_before, None);
    let turn = within(catalog.turn(id, turns.turns[0].id))
        .await
        .expect("its turn");
    assert_eq!(turn.id, turns.turns[0].id, "{turn:?}");
    let history = within(catalog.history(id, HistoryEdge::After(RowPosition(0)), 20))
        .await
        .expect("its history");
    let under_it = history
        .entries
        .iter()
        .filter(|recorded| recorded.turn_id == Some(turn.id))
        .count();
    assert_eq!(under_it, 2, "the prompt and the reply: {history:?}");

    let unknown = Uuid::new_v4();
    let refused = within(catalog.turn(id, unknown)).await;
    assert!(
        matches!(refused, Err(MekaError::TurnNotFound { turn }) if turn == unknown),
        "{refused:?}"
    );
    let refused = within(catalog.blob(id, "nothing")).await;
    assert!(
        matches!(&refused, Err(MekaError::BlobNotFound { hash }) if hash == "nothing"),
        "{refused:?}"
    );
    let nobody = Uuid::new_v4();
    let not_found = |refused: Result<()>| {
        assert!(
            matches!(refused, Err(MekaError::SessionNotFound(gone)) if gone == nobody),
            "{refused:?}"
        );
    };
    not_found(within(catalog.context(nobody)).await.map(drop));
    not_found(
        within(catalog.history(nobody, HistoryEdge::Before(None), 10))
            .await
            .map(drop),
    );
    not_found(within(catalog.turns(nobody, None, 10)).await.map(drop));
    not_found(within(catalog.inbox(nobody)).await.map(drop));
    not_found(within(catalog.show(nobody)).await.map(drop));
    not_found(
        within(catalog.turn(nobody, turns.turns[0].id))
            .await
            .map(drop),
    );
}

/// A turn announced with no row, the store having refused it, is read as the one in flight.
#[tokio::test(start_paused = true)]
async fn a_turn_in_flight_with_no_row_is_read_as_the_session_shows_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    scripts.give(id, vec![holding(&gate)]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says("hold"))).await.expect("admitted");
    let turn = next_start(&mut events).await;
    store
        .run_sql_for_test(&format!("DELETE FROM turns WHERE id = '{turn}'"))
        .await;

    let read = within(runtime.catalog().turn(id, turn))
        .await
        .expect("the turn in flight");
    assert_eq!(read.id, turn);
    assert_eq!(read.ended_at, None);
    let other = Uuid::new_v4();
    let refused = within(runtime.catalog().turn(id, other)).await;
    assert!(
        matches!(refused, Err(MekaError::TurnNotFound { turn }) if turn == other),
        "{refused:?}"
    );
    gate.cancel();
    next_end(&mut events).await;
}

/// What a record says of its profile, whether it reads images, is one answer: a dormant session's
/// record and a resident session's own say it alike, and one whose profile is gone says nothing,
/// since no vision setting would let its turn run.
#[tokio::test(start_paused = true)]
async fn a_record_says_whether_its_profile_reads_images_alike_everywhere() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let dormant = stored(&install, &runtime).await;
    let resident = stored(&install, &runtime).await;
    let lost = stored(&install, &runtime).await;
    lose_its_profile(&store, lost).await;
    install.serve(
        &runtime,
        &CONFIG.replace(
            "model = \"test-model\"\n",
            "model = \"test-model\"\nvision = false\n",
        ),
    );
    let catalog = runtime.catalog();

    let shown = within(catalog.show(dormant)).await.expect("shown");
    assert_eq!(shown.record.profile.reads_images, Some(false), "{shown:?}");
    let status = within(runtime.session(resident).status())
        .await
        .expect("opens");
    assert_eq!(
        status.record.profile.reads_images,
        Some(false),
        "{status:?}"
    );
    let shown = within(catalog.show(lost)).await.expect("shown");
    assert_eq!(shown.record.profile.reads_images, None, "{shown:?}");
}

/// The catalog's reads are no activity for a session's idle clock, so a listing that polls does
/// not keep it loaded; its changes are, as the session's own commands.
#[tokio::test(start_paused = true)]
async fn the_catalog_s_reads_are_no_activity_and_its_changes_are() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime_with(&scripts, idle_after_a_minute()).await;
    let catalog = runtime.catalog();
    let read = within(runtime.create(install.session()))
        .await
        .expect("created")
        .id()
        .expect("its row is written");
    let changed = within(runtime.create(install.session()))
        .await
        .expect("created")
        .id()
        .expect("its row is written");
    wait(50).await;
    within(catalog.show(read)).await.expect("shown");
    within(catalog.list(SessionFilter::default(), Page::default()))
        .await
        .expect("listed");
    within(catalog.context(read)).await.expect("its context");
    within(catalog.set(changed, SettingChange::Title(Some("Named".to_string()))))
        .await
        .expect("set");
    wait(11).await;
    assert!(!registered(&runtime, read), "read, and let go on time");
    assert!(registered(&runtime, changed), "changed, and held");
}

// The edits.

/// A dormant session's setting is an edit of its row under its lock: the session is not opened
/// for it, and another process opens it right after on what was written.
#[tokio::test(start_paused = true)]
async fn a_dormant_session_s_setting_is_written_to_its_row_without_opening_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let catalog = runtime.catalog();

    let record = within(catalog.set(id, SettingChange::Level(Permission::Workspace)))
        .await
        .expect("set");
    assert_eq!(record.settings.level, Permission::Workspace);
    assert_eq!(
        record.row.as_ref().and_then(|row| row.permission),
        Some(Permission::Workspace)
    );
    within(catalog.set(id, SettingChange::Approvals(true)))
        .await
        .expect("set");
    let record = within(catalog.set(id, SettingChange::Directory(install.work())))
        .await
        .expect("set");
    assert!(record.settings.approvals);
    assert_eq!(runtime.registered_for_test(), 0, "nothing registered");
    assert!(lock_is_free(&store, id).await, "no lock held");

    let second = install.runtime(&scripts).await;
    let status = within(second.session(id).status())
        .await
        .expect("another process opens it");
    assert_eq!(status.record.settings.level, Permission::Workspace);
    assert!(status.record.settings.approvals);
}

/// A session another process holds takes a label, its title and its pin, and refuses every other
/// setting as locked, its row as it was.
#[tokio::test(start_paused = true)]
async fn a_session_another_process_holds_takes_a_label_and_refuses_every_other_setting() {
    let install = Install::new();
    let scripts = Scripts::new();
    let holder = install.runtime(&scripts).await;
    let id = stored(&install, &holder).await;
    within(holder.session(id).status()).await.expect("held");
    let other = install.runtime(&scripts).await;
    let store = other.store_for_test();
    let catalog = other.catalog();

    let refused = within(catalog.set(id, SettingChange::Level(Permission::Workspace))).await;
    assert!(
        matches!(&refused, Err(MekaError::SessionLocked(locked)) if *locked == id),
        "{refused:?}"
    );
    assert_eq!(row(&store, id).await.permission, Some(Permission::Read));
    within(catalog.set(id, SettingChange::Title(Some("Named".to_string()))))
        .await
        .expect("titled");
    within(catalog.set(id, SettingChange::Pinned(true)))
        .await
        .expect("pinned");
    let after = row(&store, id).await;
    assert_eq!(after.title, "Named");
    assert!(after.pinned_at.is_some());
}

/// A resident session's setting goes through its task, ordered with its turns: shown at once, and
/// one that waits for idle refused as a turn in flight while one runs.
#[tokio::test(start_paused = true)]
async fn a_resident_session_s_setting_goes_through_its_task() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    scripts.give(id, vec![holding(&gate)]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let catalog = runtime.catalog();

    within(catalog.set(id, SettingChange::Title(Some("Named".to_string()))))
        .await
        .expect("titled");
    assert_eq!(
        handle.live().settings.and_then(|settings| settings.title),
        Some("Named".to_string())
    );
    within(handle.start(says("hold"))).await.expect("admitted");
    next_start(&mut events).await;
    let refused =
        within(catalog.set(id, SettingChange::Profile("other-profile".to_string()))).await;
    assert!(
        matches!(refused, Err(MekaError::TurnInFlight { .. })),
        "{refused:?}"
    );
    within(catalog.set(id, SettingChange::Level(Permission::Workspace)))
        .await
        .expect("a level changes mid-turn");
    assert_eq!(
        handle.live().settings.map(|settings| settings.level),
        Some(Permission::Workspace)
    );
    gate.cancel();
    next_end(&mut events).await;
}

/// A sub-agent's session takes a label and refuses its other settings, as not drivable before its
/// lock is asked for: its parent holds the lock while it drives it.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_s_session_takes_a_label_and_refuses_its_other_settings() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let parent = stored(&install, &runtime).await;
    let (child, lock) = store
        .create_child_session_for_test(
            parent,
            Some(install.work()),
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's session");
    let held = lock.expect("its parent holds it");
    let catalog = runtime.catalog();

    let refused = within(catalog.set(child, SettingChange::Level(Permission::Workspace))).await;
    assert!(
        matches!(refused, Err(MekaError::SessionNotDrivable(_))),
        "{refused:?}"
    );
    within(catalog.set(child, SettingChange::Title(Some("A child".to_string()))))
        .await
        .expect("titled");
    assert_eq!(row(&store, child).await.title, "A child");
    drop(held);
    let refused = within(catalog.set(child, SettingChange::Approvals(true))).await;
    assert!(
        matches!(refused, Err(MekaError::SessionNotDrivable(_))),
        "{refused:?}"
    );
}

/// A spawned row answers who spawned it; a root's row, and an id with no row, answer none.
#[tokio::test(start_paused = true)]
async fn a_spawned_row_answers_its_parent_and_a_root_s_answers_none() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let parent = stored(&install, &runtime).await;
    let (child, _lock) = store
        .create_child_session_for_test(
            parent,
            Some(install.work()),
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's session");
    let catalog = runtime.catalog();

    let spawned = within(catalog.spawn_terms(child)).await.expect("asked");
    assert_eq!(spawned.and_then(|terms| terms.parent), Some(parent));
    let root = within(catalog.spawn_terms(parent)).await.expect("asked");
    assert!(root.is_none(), "{root:?}");
    let nobody = within(catalog.spawn_terms(Uuid::new_v4()))
        .await
        .expect("asked");
    assert!(nobody.is_none(), "{nobody:?}");
}

/// A dormant session's change is checked before anything is written: a level the installation
/// does not enable, a profile, a project and a directory it does not have leave the row as it was
/// and its lock free.
#[tokio::test(start_paused = true)]
async fn a_dormant_session_s_change_is_checked_before_anything_is_written() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let before = row(&store, id).await;
    let catalog = runtime.catalog();

    let refused = within(catalog.set(id, SettingChange::Level(Permission::Unrestricted))).await;
    assert!(
        matches!(refused, Err(MekaError::DisabledLevel { .. })),
        "{refused:?}"
    );
    let refused = within(catalog.set(id, SettingChange::Profile("missing".to_string()))).await;
    assert!(
        matches!(refused, Err(MekaError::ProfileNotConfigured { .. })),
        "{refused:?}"
    );
    let refused =
        within(catalog.set(id, SettingChange::Project(Some("nowhere".to_string())))).await;
    assert!(
        matches!(refused, Err(MekaError::UnknownProject { .. })),
        "{refused:?}"
    );
    within(catalog.set(id, SettingChange::Directory(install.work().join("absent"))))
        .await
        .expect_err("no such directory");

    let after = row(&store, id).await;
    assert_eq!(after.permission, before.permission);
    assert_eq!(after.profile, before.profile);
    assert_eq!(after.project, before.project);
    assert_eq!(after.cwd, before.cwd);
    assert_eq!(after.updated_at, before.updated_at);
    assert!(lock_is_free(&store, id).await);
}

/// A dormant session's change to what its row holds writes nothing: its row does not move.
#[tokio::test(start_paused = true)]
async fn a_dormant_session_s_change_to_what_its_row_holds_writes_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    wait(5).await;
    let before = row(&store, id).await;
    within(
        runtime
            .catalog()
            .set(id, SettingChange::Level(Permission::Read)),
    )
    .await
    .expect("set");
    assert_eq!(row(&store, id).await.updated_at, before.updated_at);
}

/// A dormant session's change to the level it would run at is written where its row records
/// none: the settings read from such a row give it the configured level, which the row does not
/// say, so the change is one of the row.
#[tokio::test(start_paused = true)]
async fn a_dormant_session_s_change_to_the_level_its_row_does_not_record_is_written() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    store
        .erase_recorded_permission(id)
        .await
        .expect("the level is erased");
    assert_eq!(row(&store, id).await.permission, None);
    let stands_in = within(runtime.catalog().show(id))
        .await
        .expect("shown")
        .record
        .settings
        .level;
    let record = within(runtime.catalog().set(id, SettingChange::Level(stands_in)))
        .await
        .expect("set");
    assert_eq!(record.settings.level, stands_in);
    assert_eq!(row(&store, id).await.permission, Some(stands_in));
}

/// A dormant session's change whose row is written and cannot be read after the write is
/// answered as the change it is, the settings as the change leaves them and no row, and is told
/// on the process's stream once the row reads: answered as an error, it would be made again,
/// found recorded and told to nobody. The row is made unreadable by its own write, through a
/// trigger a second connection sets, and readable again by that connection.
#[tokio::test(start_paused = true)]
async fn a_dormant_change_whose_row_does_not_read_back_is_answered_as_made_and_told_once_it_reads()
{
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let wanted = match row(&store, id).await.permission {
        Some(Permission::Workspace) => Permission::Read,
        _ => Permission::Workspace,
    };
    let other = rusqlite::Connection::open(store.database_path()).expect("a second connection");
    other
        .execute_batch(
            "CREATE TRIGGER unreadable AFTER UPDATE ON sessions \
             BEGIN UPDATE sessions SET pinned_at = x'00' WHERE id = NEW.id; END;",
        )
        .expect("a row its own write leaves unreadable");
    let mut process = runtime.subscribe(ReadFrom::Now);

    let record = within(runtime.catalog().set(id, SettingChange::Level(wanted)))
        .await
        .expect("a change that was written is answered as made");
    assert_eq!(record.settings.level, wanted);
    assert!(record.row.is_none(), "the row did not read: {record:?}");
    assert!(store.session_info(id).await.is_err(), "nor does it now");
    assert_eq!(
        records_announced(&mut process),
        0,
        "nothing is told while the row does not read"
    );

    other
        .execute_batch("DROP TRIGGER unreadable; UPDATE sessions SET pinned_at = NULL;")
        .expect("the row reads again");
    let told = within(async {
        loop {
            let published = process.next().await.expect("the stream goes on");
            if let ProcessEvent::Session(record) = &*published.event {
                return record.clone();
            }
        }
    })
    .await;
    assert_eq!(told.id(), Some(id));
    assert_eq!(
        told.row.as_ref().and_then(|row| row.permission),
        Some(wanted),
        "told with its row, which records the change"
    );
    assert_eq!(records_announced(&mut process), 0, "told once");
}

/// How many records `subscription` holds now, read without waiting.
fn records_told(subscription: &mut Subscription) -> usize {
    std::iter::from_fn(|| subscription.next().now_or_never().flatten())
        .filter(|published| matches!(&*published.event, Event::Session(_)))
        .count()
}

/// How many records `process` holds now, read without waiting.
fn records_announced(process: &mut ProcessSubscription) -> usize {
    std::iter::from_fn(|| process.next().now_or_never().flatten())
        .filter(|published| matches!(&*published.event, ProcessEvent::Session(_)))
        .count()
}

/// Several settings of a resident session change together, written and told once; or not at all,
/// nothing written or told, when one of them is refused, a profile that is gone or a directory
/// while a turn runs.
#[tokio::test(start_paused = true)]
async fn several_settings_of_a_resident_session_change_together_or_not_at_all() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    scripts.give(id, vec![holding(&gate)]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let mut process = runtime.subscribe(ReadFrom::Now);
    let catalog = runtime.catalog();

    let record = within(catalog.set_all(id, vec![
        SettingChange::Level(Permission::Workspace),
        SettingChange::Title(Some("Both".to_string())),
    ]))
    .await
    .expect("set");
    assert_eq!(
        (record.settings.level, record.settings.title.as_deref()),
        (Permission::Workspace, Some("Both"))
    );
    let written = row(&store, id).await;
    assert_eq!(
        (written.permission, written.title.as_str()),
        (Some(Permission::Workspace), "Both")
    );
    assert_eq!(records_told(&mut events), 1);
    assert_eq!(records_announced(&mut process), 1);

    let refused = within(catalog.set_all(id, vec![
        SettingChange::Level(Permission::Read),
        SettingChange::Profile("missing".to_string()),
    ]))
    .await;
    assert!(
        matches!(refused, Err(MekaError::ProfileNotConfigured { .. })),
        "{refused:?}"
    );
    within(handle.start(says("hold"))).await.expect("admitted");
    next_start(&mut events).await;
    let refused = within(catalog.set_all(id, vec![
        SettingChange::Level(Permission::Read),
        SettingChange::Directory(install.work()),
    ]))
    .await;
    assert!(
        matches!(refused, Err(MekaError::TurnInFlight { .. })),
        "{refused:?}"
    );
    assert_eq!(
        row(&store, id).await.permission,
        Some(Permission::Workspace)
    );
    assert_eq!(
        handle.live().settings.map(|settings| settings.level),
        Some(Permission::Workspace)
    );
    assert_eq!(records_told(&mut events), 0, "nothing told");
    assert_eq!(records_announced(&mut process), 0, "nothing announced");
    gate.cancel();
    next_end(&mut events).await;
}

/// Several settings of a dormant session change together, written and announced once; or not at
/// all when one is refused. Labels alone take no lock, so a session another process holds takes
/// them; a label beside another setting takes the lock first, and is refused with it.
#[tokio::test(start_paused = true)]
async fn several_settings_of_a_dormant_session_change_together_or_not_at_all() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    let catalog = runtime.catalog();

    within(catalog.set_all(id, vec![
        SettingChange::Level(Permission::Workspace),
        SettingChange::Approvals(true),
        SettingChange::Title(Some("Both".to_string())),
    ]))
    .await
    .expect("set");
    let written = row(&store, id).await;
    assert_eq!(
        (
            written.permission,
            written.approvals,
            written.title.as_str()
        ),
        (Some(Permission::Workspace), true, "Both")
    );
    assert_eq!(records_announced(&mut process), 1);
    assert_eq!(runtime.registered_for_test(), 0, "nothing registered");
    assert!(lock_is_free(&store, id).await, "no lock held");

    let refused = within(catalog.set_all(id, vec![
        SettingChange::Level(Permission::Read),
        SettingChange::Project(Some("nowhere".to_string())),
    ]))
    .await;
    assert!(
        matches!(refused, Err(MekaError::UnknownProject { .. })),
        "{refused:?}"
    );
    assert_eq!(row(&store, id).await.updated_at, written.updated_at);
    assert_eq!(records_announced(&mut process), 0, "nothing announced");

    let holder = install.runtime(&scripts).await;
    within(holder.session(id).status()).await.expect("held");
    within(catalog.set_all(id, vec![
        SettingChange::Title(Some("Held".to_string())),
        SettingChange::Pinned(true),
    ]))
    .await
    .expect("labels alone");
    let refused = within(catalog.set_all(id, vec![
        SettingChange::Title(Some("Locked".to_string())),
        SettingChange::Level(Permission::Read),
    ]))
    .await;
    assert!(
        matches!(&refused, Err(MekaError::SessionLocked(locked)) if *locked == id),
        "{refused:?}"
    );
    let after = row(&store, id).await;
    assert_eq!(
        (after.title.as_str(), after.permission),
        ("Held", Some(Permission::Workspace))
    );
}

/// An opening asked for while an edit holds its claim waits behind it, and opens once the claim
/// ends.
#[tokio::test(start_paused = true)]
async fn an_opening_asked_for_during_an_edit_waits_behind_its_claim() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let (mut claim, _task) = claimed(&runtime, id);
    // As an edit holds it: an opening that did not wait would meet the lock and be refused.
    claim.hold(store.lock_session(id).expect("the lock"));
    let opening = runtime.session(id);
    let mut status = opening.status();
    the_store_answers(&store, 20).await;
    assert!(
        (&mut status).now_or_never().is_none(),
        "the opening waits behind the claim"
    );
    drop(claim);
    within(status)
        .await
        .expect("opens once the claim has ended");
}

/// An edit asked for while another holds its claim waits for it, and is then an edit of the
/// session's rows in turn.
#[tokio::test(start_paused = true)]
async fn an_edit_asked_for_during_another_waits_for_its_claim() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let (claim, _task) = claimed(&runtime, id);
    let mut titled = runtime
        .catalog()
        .set(id, SettingChange::Title(Some("Later".to_string())));
    the_store_answers(&store, 20).await;
    assert!(
        (&mut titled).now_or_never().is_none(),
        "the edit waits for the claim"
    );
    drop(claim);
    within(titled)
        .await
        .expect("titled once the claim has ended");
    assert_eq!(row(&store, id).await.title, "Later");
    assert_eq!(runtime.registered_for_test(), 0);
}

/// An edit asked for while the session opens goes through the session once it is open, ahead of
/// what was sent to it after.
#[tokio::test(start_paused = true)]
async fn an_edit_asked_for_during_an_opening_goes_through_the_session_once_open() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let opening = runtime.session(id);
    let set = runtime
        .catalog()
        .set(id, SettingChange::Level(Permission::Workspace));
    let status = opening.status();
    let record = within(set).await.expect("set");
    assert_eq!(record.settings.level, Permission::Workspace);
    let status = within(status).await.expect("opens");
    assert_eq!(status.record.settings.level, Permission::Workspace);
    assert_eq!(
        opening.live().settings.map(|settings| settings.level),
        Some(Permission::Workspace)
    );
}

/// An edit of a session that is leaving waits for it to close, then edits its rows: it neither
/// opens the session again nor is refused by the lock the one leaving still holds.
#[tokio::test(start_paused = true)]
async fn an_edit_of_a_session_that_is_leaving_waits_for_it_then_edits_its_rows() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![stalled()]);
    let leaving = runtime.session(id);
    within(leaving.start(says("hello")))
        .await
        .expect("admitted");
    let released = leaving.release(Undelivered::Stay);
    within(leaving.status()).await.expect("leaving, it answers");

    let set = runtime
        .catalog()
        .set(id, SettingChange::Level(Permission::Workspace));
    within(released).await.expect("released");
    let record = within(set).await.expect("set");
    assert_eq!(record.settings.level, Permission::Workspace);
    assert_eq!(
        row(&store, id).await.permission,
        Some(Permission::Workspace)
    );
    assert_eq!(runtime.registered_for_test(), 0);
}

/// An edit sent to a resident session as its idle time passes is served or the session goes on:
/// it is never answered as closed. Run many times: which of a command and the idle time a session
/// serves first, when both are ready, is the loop's to pick.
#[tokio::test(start_paused = true)]
async fn an_edit_sent_as_a_session_s_idle_time_passes_is_never_answered_closed() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime_with(&scripts, idle_after_a_minute()).await;
    let catalog = runtime.catalog();
    for _ in 0..32 {
        let handle = within(runtime.create(install.session()))
            .await
            .expect("created");
        let id = handle.id().expect("its row is written");
        // Busy past its idle time, so the time has passed when it next asks.
        let go_on = handle.stall_for_test();
        wait(61).await;
        let set = catalog.set(id, SettingChange::Title(Some("Named".to_string())));
        if go_on.send(()).is_err() {
            tracing::debug!("the session stopped waiting");
        }
        let answered = within(set).await;
        assert!(
            !matches!(answered, Err(MekaError::SessionClosed)),
            "{answered:?}"
        );
        within(handle.release(Undelivered::Stay))
            .await
            .expect("released");
    }
}

/// A shutdown waits for an edit's claim, which holds a session's lock, before it closes the store;
/// a claim asked for once it has released the sessions is refused as leaving.
#[tokio::test(start_paused = true)]
async fn a_shutdown_waits_for_an_edit_s_claim_and_refuses_one_after() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let catalog = runtime.catalog();
    let (claim, _task) = claimed(&runtime, id);
    let shutting_down = tokio::spawn(runtime.clone().shutdown());
    // The store answers until the shutdown closes it, which it does only once the claim is gone.
    the_store_answers(&store, 20).await;
    assert!(
        !shutting_down.is_finished(),
        "the shutdown waits for the claim"
    );
    drop(claim);
    let report = within(shutting_down).await.expect("the shutdown ends");
    assert!(
        report.released.is_empty() && report.aborted.is_empty(),
        "a claim is no session it released: {report:?}"
    );

    let refused = within(catalog.set(id, SettingChange::Title(Some("Late".to_string())))).await;
    assert!(matches!(refused, Err(MekaError::Leaving)), "{refused:?}");
}

/// An opening that waits behind a claim when a shutdown releases the sessions does not open once
/// the claim ends: its commands are answered as leaving.
#[tokio::test(start_paused = true)]
async fn an_opening_behind_a_claim_as_a_shutdown_begins_does_not_open() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let (claim, _task) = claimed(&runtime, id);
    let opening = runtime.session(id);
    let status = opening.status();
    let shutting_down = tokio::spawn(runtime.clone().shutdown());
    registry_closed(&install, &runtime).await;
    drop(claim);
    within(shutting_down).await.expect("the shutdown ends");
    let refused = within(status).await;
    assert!(matches!(refused, Err(MekaError::Leaving)), "{refused:?}");
}

/// A stop of a sub-agent's session at work finds nothing to stop, named or not, and its turn goes
/// on to its end: only its parent drives it.
#[tokio::test(start_paused = true)]
async fn a_stop_finds_nothing_to_stop_on_a_sub_agent_s_session_at_work() {
    use crate::{
        session::tests::{requests_reach, until_ended, watch},
        tree::tests::{a_root, held_until, spawning, started_child},
    };
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        meka_agent::testing::tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let gate = CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;
    let mut watching = within(runtime.observe(child, Observer::default()))
        .await
        .expect("attached");

    let catalog = runtime.catalog();
    for named in [None, Some(Uuid::new_v4())] {
        let stopped = within(catalog.stop(child, named))
            .await
            .expect("nothing to stop");
        assert_eq!(stopped, Stopped { turn: None });
    }
    gate.cancel();
    let ending = loop {
        let published = within(watching.next()).await.expect("its events");
        if let Event::Turn(TurnEvent::Ended(closing)) = &*published.event {
            break closing.ending.status;
        }
    };
    assert_eq!(ending, meka_base::turn::TurnStatus::Succeeded);
    until_ended(&mut events).await;
}

/// A stop reaches the turn of a resident session, as the session's own command, and finds nothing
/// to stop on a dormant one, which it does not open.
#[tokio::test(start_paused = true)]
async fn a_stop_reaches_a_resident_session_and_finds_nothing_on_a_dormant_one() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let dormant = stored(&install, &runtime).await;
    let id = stored(&install, &runtime).await;
    let catalog = runtime.catalog();

    let stopped = within(catalog.stop(dormant, None))
        .await
        .expect("nothing to stop");
    assert_eq!(stopped, Stopped { turn: None });
    assert!(!registered(&runtime, dormant), "not opened for it");
    let (claim, _task) = claimed(&runtime, dormant);
    let stopped = within(catalog.stop(dormant, None))
        .await
        .expect("nothing to stop under a claim either");
    assert_eq!(stopped, Stopped { turn: None });
    drop(claim);

    let gate = CancellationToken::new();
    scripts.give(id, vec![holding(&gate)]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let TurnAdmitted { turn_id } = within(handle.start(says("hold"))).await.expect("admitted");
    next_start(&mut events).await;
    let other = Uuid::new_v4();
    let refused = within(catalog.stop(id, Some(other))).await;
    assert!(
        matches!(refused, Err(MekaError::TurnMismatch { named, .. }) if named == other),
        "{refused:?}"
    );
    let stopped = within(catalog.stop(id, None)).await.expect("stopped");
    assert_eq!(stopped, Stopped {
        turn: Some(turn_id)
    });
    let ended = next_end(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Canceled);
}

/// The session's own place in the registry is not the claim's: a claim's end takes only its own
/// entry, never the opening's that succeeded it.
#[tokio::test(start_paused = true)]
async fn a_claim_s_end_takes_only_its_own_entry() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let (claim, _task) = claimed(&runtime, id);
    let opening = runtime.session(id);
    drop(claim);
    within(opening.status()).await.expect("opens");
    assert!(
        runtime
            .resident(id)
            .is_some_and(|resident| resident.is_same_session_as(&opening)),
        "the opening keeps its place"
    );
}

// More of the reads and the edits.

/// A listing builds each record from its own row: a title a person set is told as set, and one
/// its first words give it as none. The store's tests have no count of the calls a read makes, so
/// that the listing asks nothing more is held by the code alone.
#[tokio::test(start_paused = true)]
async fn a_listing_tells_a_set_title_as_set_and_a_derived_one_as_none() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let derived = stored(&install, &runtime).await;
    let titled = stored(&install, &runtime).await;
    scripts.give(derived, vec![text_round("hi")]);
    let handle = runtime.session(derived);
    run_a_turn(&handle, "derived words").await;
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    let catalog = runtime.catalog();
    within(catalog.set(titled, SettingChange::Title(Some("Named".to_string()))))
        .await
        .expect("titled");

    let page = within(catalog.list(SessionFilter::default(), Page::default()))
        .await
        .expect("listed");
    let title_of = |id: Uuid| {
        let listed = page
            .sessions
            .iter()
            .find(|listed| listed.record.id() == Some(id))
            .expect("listed");
        (
            listed.record.settings.title.clone(),
            listed.record.row.as_ref().map(|row| row.title.clone()),
        )
    };
    assert_eq!(title_of(titled).0, Some("Named".to_string()));
    let (set, shown) = title_of(derived);
    assert_eq!(set, None, "a derived title is no title a person set");
    assert_eq!(shown, Some("derived words".to_string()));
}

/// A change sent to a resident session right behind its release is answered with the record of
/// the edit of its rows that the session, once gone, leaves to the catalog.
#[tokio::test(start_paused = true)]
async fn a_set_sent_behind_a_release_is_answered_by_an_edit_of_the_rows() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let go_on = handle.stall_for_test();
    let released = handle.release(Undelivered::Stay);
    let set = runtime
        .catalog()
        .set(id, SettingChange::Title(Some("After".to_string())));
    if go_on.send(()).is_err() {
        tracing::debug!("the session stopped waiting");
    }
    within(released).await.expect("released");
    let record = within(set).await.expect("set");
    assert_eq!(record.settings.title, Some("After".to_string()));
    assert_eq!(row(&store, id).await.title, "After");
    assert_eq!(runtime.registered_for_test(), 0);
}

/// A stop sent to a resident session right behind its release finds nothing to stop.
#[tokio::test(start_paused = true)]
async fn a_stop_sent_behind_a_release_finds_nothing_to_stop() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let go_on = handle.stall_for_test();
    let released = handle.release(Undelivered::Stay);
    let stop = runtime.catalog().stop(id, None);
    if go_on.send(()).is_err() {
        tracing::debug!("the session stopped waiting");
    }
    within(released).await.expect("released");
    assert_eq!(within(stop).await.expect("answered"), Stopped {
        turn: None
    });
}

/// A stop sent to a session that is still opening finds nothing to stop, and is not answered with
/// the refusal its opening then meets.
#[tokio::test(start_paused = true)]
async fn a_stop_sent_to_a_session_whose_opening_then_fails_finds_nothing_to_stop() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    lose_its_profile(&store, id).await;
    let opening = runtime.session(id);
    let stop = runtime.catalog().stop(id, None);
    within(opening.status())
        .await
        .expect_err("the opening fails");
    assert_eq!(within(stop).await.expect("answered"), Stopped {
        turn: None
    });
}

/// A change sent to a resident session right behind a shutdown's release is answered as leaving.
#[tokio::test(start_paused = true)]
async fn a_set_sent_behind_a_shutdown_s_release_is_answered_leaving() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let go_on = handle.stall_for_test();
    let catalog = runtime.catalog();
    let shutting_down = tokio::spawn(runtime.clone().shutdown());
    while !runtime.is_leaving() {
        tokio::task::yield_now().await;
    }
    let set = catalog.set(id, SettingChange::Title(Some("Late".to_string())));
    if go_on.send(()).is_err() {
        tracing::debug!("the session stopped waiting");
    }
    let refused = within(set).await;
    assert!(matches!(refused, Err(MekaError::Leaving)), "{refused:?}");
    within(shutting_down).await.expect("the shutdown ends");
}

/// A search filters by the canonical spelling of a directory, as a listing does: the long way
/// round finds what the canonical one finds, and a directory that holds no match finds nothing.
#[tokio::test(start_paused = true)]
async fn a_search_filters_by_the_canonical_directory() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("hi")]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "a zebra crossing").await;
    let catalog = runtime.catalog();
    let in_directory = |directory: PathBuf| SessionFilter {
        cwd: Some(directory),
        ..SessionFilter::default()
    };

    let found = within(catalog.search(
        "zebra",
        in_directory(install.work().join("..").join("work")),
        10,
    ))
    .await
    .expect("searched");
    assert_eq!(
        found
            .iter()
            .map(|hit| hit.session.record.id())
            .collect::<Vec<_>>(),
        [Some(id)]
    );
    let elsewhere = install.work().join("..");
    let found = within(catalog.search("zebra", in_directory(elsewhere), 10))
        .await
        .expect("searched");
    assert!(found.is_empty(), "{found:?}");
}

/// A stored session opened again shows what its last round measured before any turn of its own:
/// what its task shows, and the catalog's context.
#[tokio::test(start_paused = true)]
async fn a_session_opened_again_shows_what_its_last_round_measured() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![vec![
        MockEvent::Usage {
            input_tokens: 1_200,
        },
        MockEvent::Text {
            text: "measured".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "measure it").await;
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    let measured = store
        .load_context_tokens(id)
        .await
        .expect("read")
        .expect("a measurement on the row");

    let handle = runtime.session(id);
    within(handle.status()).await.expect("opens");
    let catalog = runtime.catalog();
    let live = within(catalog.show(id))
        .await
        .expect("shown")
        .live
        .expect("resident");
    assert_eq!(live.gauge.used, Some(measured));
    let context = within(catalog.context(id)).await.expect("its context");
    assert_eq!(context.gauge.used, Some(measured));
}

/// A change of profile shows the window of the profile the session is on now, at once.
#[tokio::test(start_paused = true)]
async fn a_change_of_profile_shows_the_new_profile_s_window_at_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    install.serve(
        &runtime,
        &CONFIG.replace(
            "model = \"other-model\"\n",
            "model = \"other-model\"\ncontext_window = 50000\n",
        ),
    );
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let before = handle.live().gauge.window;
    assert_ne!(before, Some(50_000));
    within(
        runtime
            .catalog()
            .set(id, SettingChange::Profile("other-profile".to_string())),
    )
    .await
    .expect("moved");
    assert_eq!(handle.live().gauge.window, Some(50_000));
}

/// The context read says there is no threshold when the session does not compact itself, and the
/// configured one when it does.
#[tokio::test(start_paused = true)]
async fn the_context_read_says_no_threshold_when_the_session_does_not_compact_itself() {
    let scripts = Scripts::new();
    for (more, threshold) in [
        ("\n[session]\nauto_compact = false\n", None),
        (
            "\n[session]\nauto_compact = true\ncontext_ceiling_percent = 70\n",
            Some(70),
        ),
    ] {
        let install = Install::with(more);
        let runtime = install.runtime(&scripts).await;
        let id = stored(&install, &runtime).await;
        let context = within(runtime.catalog().context(id))
            .await
            .expect("its context");
        assert_eq!(context.compact_at_percent, threshold, "{more}");
    }
}

/// The inbox read answers the items open on the session.
#[tokio::test(start_paused = true)]
async fn the_inbox_read_answers_the_items_open() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Nothing).await.runtime;
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let left = within(handle.enqueue(item("waiting work")))
        .await
        .expect("left")
        .item;
    let open = within(runtime.catalog().inbox(id))
        .await
        .expect("its inbox");
    assert_eq!(open.iter().map(|item| item.id).collect::<Vec<_>>(), [
        left.id
    ]);
}

/// An item of a dormant session taken back through the catalog is told withdrawn as asked.
#[tokio::test(start_paused = true)]
async fn an_item_of_a_dormant_session_taken_back_is_told_withdrawn_as_asked() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Nothing).await.runtime;
    let id = stored(&install, &runtime).await;
    let left = within(runtime.catalog().enqueue(id, item("waiting work")))
        .await
        .expect("left")
        .item;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(runtime.catalog().withdraw(id, left.id))
        .await
        .expect("withdrawn");
    let withdrawals: Vec<Option<Withdrawal>> =
        std::iter::from_fn(|| process.next().now_or_never().flatten())
            .filter_map(|published| match &*published.event {
                ProcessEvent::Inbox { change, .. } if change.item.id == left.id => {
                    Some(change.withdrawal)
                }
                _ => None,
            })
            .collect();
    assert_eq!(withdrawals, [Some(Withdrawal::Asked)]);
}

/// Showing a session counts the inbox items that wait for it, resident here or not; a listing
/// counts none.
#[tokio::test(start_paused = true)]
async fn showing_a_session_counts_the_items_waiting_for_it_and_a_listing_counts_none() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Nothing).await.runtime;
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    for words in ["one", "two"] {
        within(handle.enqueue(item(words))).await.expect("left");
    }
    let third = within(handle.enqueue(item("three")))
        .await
        .expect("left")
        .item;
    within(handle.withdraw(third.id)).await.expect("withdrawn");
    let catalog = runtime.catalog();

    let shown = within(catalog.show(id)).await.expect("shown");
    assert!(shown.live.is_some(), "resident here");
    assert_eq!(shown.inbox_pending, Some(2));
    let page = within(catalog.list(SessionFilter::default(), Page::default()))
        .await
        .expect("listed");
    assert!(
        page.sessions
            .iter()
            .all(|listed| listed.inbox_pending.is_none()),
        "a listing counts nothing"
    );
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    let shown = within(catalog.show(id)).await.expect("shown");
    assert!(shown.live.is_none(), "dormant");
    assert_eq!(shown.inbox_pending, Some(2));
}

/// The turns read answers where the next page begins while turns remain, and that page.
#[tokio::test(start_paused = true)]
async fn the_turns_read_answers_where_the_next_page_begins() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("one"), text_round("two")]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "first").await;
    run_a_turn(&handle, "second").await;
    let catalog = runtime.catalog();

    let first = within(catalog.turns(id, None, 1)).await.expect("its turns");
    assert_eq!(first.turns.len(), 1);
    let next = first.next_before.expect("a turn remains");
    let second = within(catalog.turns(id, Some(next), 1))
        .await
        .expect("its turns");
    assert_eq!(second.turns.len(), 1);
    assert_ne!(second.turns[0].id, first.turns[0].id);
    assert_eq!(second.next_before, None);
}

/// The record a change answers and publishes says what its profile serves, as every record does.
#[tokio::test(start_paused = true)]
async fn the_record_a_change_answers_says_what_its_profile_serves() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    install.serve(
        &runtime,
        &CONFIG.replace(
            "model = \"test-model\"\n",
            "model = \"test-model\"\nvision = false\n",
        ),
    );
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    let record = within(
        runtime
            .catalog()
            .set(id, SettingChange::Title(Some("Named".to_string()))),
    )
    .await
    .expect("titled");
    assert_eq!(record.profile.reads_images, Some(false), "{record:?}");
    loop {
        let published = within(events.next()).await.expect("goes on");
        if let Event::Session(record) = &*published.event {
            assert_eq!(record.profile.reads_images, Some(false), "{record:?}");
            break;
        }
    }
}

/// A claim an opening waits behind is still among those a shutdown waits for: aborted at the
/// deadline, it gives up the session's lock.
#[tokio::test(start_paused = true)]
async fn a_claim_an_opening_waits_behind_is_given_up_at_the_shutdown_s_deadline() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let _edit = an_edit_holding(&runtime, id).await;
    let _opening = runtime.session(id);
    within(runtime.clone().shutdown()).await;
    assert!(lock_is_free(&store, id).await, "the claim gave up the lock");
}

/// A claim still held at the shutdown's deadline is aborted where it stands: the shutdown ends,
/// and the session's lock is free.
#[tokio::test(start_paused = true)]
async fn a_claim_held_past_the_shutdown_s_deadline_is_aborted_and_gives_up_the_lock() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let _edit = an_edit_holding(&runtime, id).await;
    within(runtime.clone().shutdown()).await;
    assert!(lock_is_free(&store, id).await, "the claim gave up the lock");
}

/// An edit of a session just created, its row written by its first turn and not yet indexed by
/// the registry, goes to the session: its record is told on the session's feed.
#[tokio::test(start_paused = true)]
async fn an_edit_of_a_session_whose_row_was_just_written_goes_to_the_session() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    scripts.give_unwritten(vec![text_round("hi")]);
    let handle = within(runtime.create(NewSession {
        write_row: crate::process::WriteRow::AtFirstTurn,
        ..install.session()
    }))
    .await
    .expect("created");
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    run_a_turn(&handle, "hello").await;
    let id = handle.id().expect("the first turn wrote the row");
    while events.next().now_or_never().flatten().is_some() {}

    within(
        runtime
            .catalog()
            .set(id, SettingChange::Title(Some("Named".to_string()))),
    )
    .await
    .expect("titled");
    let mut told = false;
    while let Some(Some(published)) = events.next().now_or_never() {
        if let Event::Session(record) = &*published.event {
            told |= record.settings.title.as_deref() == Some("Named");
        }
    }
    assert!(told, "the session told its record");
}

/// A stop reaches a session that is leaving while its turn is still in flight. The release comes
/// once the turn's request is out, so the stalled reply waits out the stop the release makes: a
/// turn stopped before its request ends at once, and its session closes ahead of a later stop.
#[tokio::test(start_paused = true)]
async fn a_stop_reaches_a_session_that_is_leaving_with_its_turn_in_flight() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let provider = scripts.give(id, vec![stalled()]);
    let handle = runtime.session(id);
    let TurnAdmitted { turn_id } = within(handle.start(says("hello"))).await.expect("admitted");
    within(provider.streams_reach(1)).await;
    let released = handle.release(Undelivered::Stay);
    within(handle.status()).await.expect("leaving, it answers");
    let stopped = within(runtime.catalog().stop(id, None))
        .await
        .expect("stopped");
    assert_eq!(stopped, Stopped {
        turn: Some(turn_id)
    });
    within(released).await.expect("released");
}

/// A change of a session the store lacks is refused as not found and leaves nothing behind: no
/// lock file for a session that does not exist.
#[tokio::test(start_paused = true)]
async fn a_change_of_a_session_the_store_lacks_is_not_found_and_leaves_no_lock_file() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let nobody = Uuid::new_v4();
    let refused = within(
        runtime
            .catalog()
            .set(nobody, SettingChange::Level(Permission::Workspace)),
    )
    .await;
    assert!(
        matches!(refused, Err(MekaError::SessionNotFound(gone)) if gone == nobody),
        "{refused:?}"
    );
    let locks = install.work().join("..").join("data").join("locks");
    assert!(
        locks.is_dir(),
        "the store keeps its locks in {}",
        locks.display()
    );
    assert!(
        !locks.join(format!("{nobody}.lock")).exists(),
        "a lock file was left for a session that does not exist"
    );
}

/// A move of the session's profile that its row carries, made by another door, shows the new
/// profile's window as the next turn starts on it, before anything is measured.
#[tokio::test(start_paused = true)]
async fn a_move_the_row_carries_shows_the_new_profile_s_window_as_the_next_turn_starts() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    install.serve(
        &runtime,
        &CONFIG.replace(
            "model = \"other-model\"\n",
            "model = \"other-model\"\ncontext_window = 50000\n",
        ),
    );
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    scripts.give(id, vec![holding(&gate)]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    store
        .update_session(id, meka_store::SessionPatch {
            profile: Some("other-profile".to_string()),
            ..meka_store::SessionPatch::default()
        })
        .await
        .expect("moved");
    within(handle.start(says("hold"))).await.expect("admitted");
    next_start(&mut events).await;
    assert_eq!(handle.live().gauge.window, Some(50_000));
    gate.cancel();
    next_end(&mut events).await;
}

// Rewind, fork, export and compact.

/// A stored session with a turn behind it for each of `prompts`, its script holding `more` rounds
/// after them, let go again: dormant.
async fn with_turns(
    install: &Install,
    runtime: &Runtime,
    scripts: &Scripts,
    prompts: &[&str],
    more: Vec<Vec<MockEvent>>,
) -> Uuid {
    let id = stored(install, runtime).await;
    let mut rounds: Vec<Vec<MockEvent>> = prompts
        .iter()
        .map(|prompt| text_round(&format!("answered {prompt}")))
        .collect();
    rounds.extend(more);
    scripts.give(id, rounds);
    let handle = runtime.session(id);
    for prompt in prompts {
        run_a_turn(&handle, prompt).await;
    }
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    id
}

/// How many rewinds session `id`'s log holds.
async fn rewinds(store: &meka_store::Store, id: Uuid) -> usize {
    store
        .load_events(id)
        .await
        .expect("the log")
        .iter()
        .filter(|event| matches!(event, LogEvent::Repair { messages, .. } if messages.is_empty()))
        .count()
}

/// The messages of session `id`'s conversation.
async fn messages(store: &meka_store::Store, id: Uuid) -> usize {
    store
        .load_conversation(id)
        .await
        .expect("the conversation")
        .conversation
        .len()
}

/// The conversation's position, as a reader of its history is told it.
async fn position(catalog: &Catalog, id: Uuid) -> RowPosition {
    within(catalog.history(id, HistoryEdge::Before(None), 1))
        .await
        .expect("its history")
        .position
}

fn turns(count: usize) -> RewindTo {
    RewindTo::Turns(std::num::NonZeroUsize::new(count).expect("a count"))
}

/// What a caller is told of an edit whose session's task died under it.
fn died_while(doing: &str) -> String {
    format!("the session's task to {doing} ended before it did")
}

/// A stored session whose one turn took an item left for it, and a fire of its schedule when
/// `fired`, and failed before a request carried them, so they are in the conversation and
/// undelivered; resident in `runtime`, unless let go. Answers the session, the item and the fire.
async fn with_an_item_taken(
    install: &Install,
    runtime: &Runtime,
    scripts: &Scripts,
    fired: bool,
) -> (Uuid, Uuid, Option<Uuid>) {
    let store = runtime.store_for_test();
    let id = stored(install, runtime).await;
    scripts.give(id, vec![vec![MockEvent::Fail {
        message: "down".to_string(),
    }]]);
    let left = store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                id,
                meka_base::conversation::InboxClass::Followup,
                None,
                "read this",
            )
            .expect("an item"),
        )
        .await
        .expect("left")
        .id;
    let fire = if fired {
        Some(fire_next(&store, id).await.item_id)
    } else {
        None
    };
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says("go"))).await.expect("admitted");
    next_end(&mut events).await;
    for taken in std::iter::once(left).chain(fire) {
        let taken = store.inbox_store().get(taken).await.expect("read");
        assert_eq!(
            taken.map(|item| item.state()),
            Some(meka_base::inbox::InboxState::Appended)
        );
    }
    (id, left, fire)
}

/// A resident session's rewind tells the item the rewound turn had taken pending again, as the
/// rewind left it, ahead of the rewind's row.
#[tokio::test(start_paused = true)]
async fn a_resident_rewind_tells_the_item_it_offers_again_ahead_of_its_row() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Nothing).await.runtime;
    let (id, left, _) = with_an_item_taken(&install, &runtime, &scripts, false).await;
    let mut events = within(runtime.session(id).attach(Observer::default()))
        .await
        .expect("attached");
    within(runtime.catalog().rewind(id, turns(1), None))
        .await
        .expect("rewound");
    let mut told = Vec::new();
    while let Some(Some(published)) = events.next().now_or_never() {
        told.push(match &*published.event {
            Event::Inbox(change) if change.item.id == left => {
                format!("{:?} to {:?}", change.was, change.item.state())
            }
            Event::Recorded(crate::event::Recorded {
                row: crate::event::Row::Rewind { .. },
                ..
            }) => "the rewind".to_string(),
            _ => "else".to_string(),
        });
    }
    let at = told
        .iter()
        .position(|said| said == "the rewind")
        .expect("the rewind is told");
    assert_eq!(
        told.get(at.saturating_sub(1)),
        Some(&"Some(Appended) to Pending".to_string()),
        "{told:?}"
    );
}

/// A dormant session's rewind tells the process each item it offers again, as it left it.
#[tokio::test(start_paused = true)]
async fn a_dormant_rewind_tells_the_process_each_item_it_offers_again() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Nothing).await.runtime;
    let (id, left, _) = with_an_item_taken(&install, &runtime, &scripts, false).await;
    within(runtime.session(id).release(Undelivered::Stay))
        .await
        .expect("released");
    let mut process = runtime.subscribe(ReadFrom::Now);
    within(runtime.catalog().rewind(id, turns(1), None))
        .await
        .expect("rewound");
    let mut told = Vec::new();
    while let Some(Some(published)) = process.next().now_or_never() {
        if let ProcessEvent::Inbox {
            session,
            whose,
            change,
        } = &*published.event
        {
            told.push((
                *session,
                *whose,
                change.item.id,
                change.was,
                change.item.state(),
            ));
        }
    }
    assert_eq!(told, [(
        id,
        Sharing::Root,
        left,
        Some(meka_base::inbox::InboxState::Appended),
        meka_base::inbox::InboxState::Pending
    )]);
}

/// A dormant sub-agent's rewind tells each item it offers again as a sub-agent's, as its row
/// records it: one imported without its parent, here.
#[tokio::test(start_paused = true)]
async fn a_dormant_sub_agent_s_rewind_tells_its_items_as_a_sub_agent_s() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Nothing).await.runtime;
    let (id, left, _) = with_an_item_taken(&install, &runtime, &scripts, false).await;
    within(runtime.session(id).release(Undelivered::Stay))
        .await
        .expect("released");
    runtime
        .store_for_test()
        .run_sql_for_test(&format!(
            "UPDATE sessions SET subagent_spec_json = '{{}}' WHERE id = '{id}'"
        ))
        .await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    within(runtime.catalog().rewind(id, turns(1), None))
        .await
        .expect("rewound");
    assert_eq!(inbox_changes(&told(&mut process)), [(
        id,
        Sharing::Child,
        left,
        Some(InboxState::Appended),
        InboxState::Pending
    )]);
}

/// A dormant session's rewind tells the process nothing of an item it leaves as it was: a fire
/// withdrawn while its text was in the conversation loses its place there and stays withdrawn,
/// beside an item that is offered again and is told.
#[tokio::test(start_paused = true)]
async fn a_dormant_rewind_tells_nothing_of_an_item_whose_state_it_leaves() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Nothing).await.runtime;
    let store = runtime.store_for_test();
    let (id, left, fire) = with_an_item_taken(&install, &runtime, &scripts, true).await;
    let fire = fire.expect("the fire");
    let schedules = store
        .schedule_store()
        .list_schedules(id)
        .await
        .expect("listed");
    let schedule = schedules.first().expect("the schedule");
    store
        .schedule_store()
        .delete_schedule(&schedule.id)
        .await
        .expect("canceled")
        .expect("it was there");
    let withdrawn = store.inbox_store().get(fire).await.expect("read");
    assert_eq!(
        withdrawn.map(|item| (item.state(), item.appended_at.is_some())),
        Some((meka_base::inbox::InboxState::Withdrawn, true)),
        "withdrawn while its text is in the conversation"
    );
    within(runtime.session(id).release(Undelivered::Stay))
        .await
        .expect("released");
    let mut process = runtime.subscribe(ReadFrom::Now);
    within(runtime.catalog().rewind(id, turns(1), None))
        .await
        .expect("rewound");
    let mut told = Vec::new();
    while let Some(Some(published)) = process.next().now_or_never() {
        if let ProcessEvent::Inbox { change, .. } = &*published.event {
            told.push(change.item.id);
        }
    }
    assert_eq!(told, [left], "the fire is not told");
}

/// A rewind whose session's task dies once it has cut is answered as work that did not end, and
/// is not made again: the rows hold one cut.
#[tokio::test(start_paused = true)]
async fn a_rewind_whose_session_dies_after_its_cut_is_answered_unsettled_and_cut_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(
        &install,
        &runtime,
        &scripts,
        &["one", "two", "three"],
        vec![],
    )
    .await;
    let handle = runtime.session(id);
    let (there, go_on) = handle.hold_the_next_flight_for_test();
    let rewinding = runtime.catalog().rewind(id, turns(1), None);
    within(there).await.expect("held once it has cut");

    runtime.abort_for_test(id);
    let refused = within(rewinding).await;
    assert_eq!(
        refused.map(|_| ()).map_err(|error| error.to_string()),
        Err(MekaError::Internal(died_while("rewind the conversation")).to_string())
    );
    drop(go_on);
    assert_eq!(rewinds(&store, id).await, 1);
}

/// A rewind sent behind a release, which the session takes while it closes and so never begins,
/// is cut once, on the rows, once the session is gone.
#[tokio::test(start_paused = true)]
async fn a_rewind_sent_behind_a_release_is_cut_once_on_the_rows() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one", "two"], vec![
        stalled(),
    ])
    .await;
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says("three"))).await.expect("admitted");
    next_start(&mut events).await;

    // Both sent before the session serves either: the release first.
    let released = handle.release(Undelivered::Stay);
    let rewinding = runtime.catalog().rewind(id, turns(1), None);
    within(rewinding).await.expect("cut on the rows");
    within(released).await.expect("released");
    assert_eq!(rewinds(&store, id).await, 1);
}

/// An export whose session's task dies under it is made again, from the rows.
#[tokio::test(start_paused = true)]
async fn an_export_whose_session_dies_under_it_is_made_from_the_rows() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let handle = runtime.session(id);
    let (there, go_on) = handle.hold_the_next_flight_for_test();
    let exporting = runtime.catalog().export(id);
    within(there).await.expect("the export's task holds");

    runtime.abort_for_test(id);
    let exported = within(exporting).await.expect("made from the rows");
    drop(go_on);
    let archive = serde_json::to_string(&exported).expect("an archive");
    assert!(archive.contains(&id.to_string()));
}

/// A rewind unless the conversation has changed is refused once it has moved past the position
/// named, with where it is now, on a session resident here; and made at that position.
#[tokio::test(start_paused = true)]
async fn a_rewind_unless_changed_is_refused_once_the_log_has_moved() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![text_round(
        "answered two",
    )])
    .await;
    let catalog = runtime.catalog();
    let read = position(&catalog, id).await;
    let handle = runtime.session(id);
    run_a_turn(&handle, "two").await;
    let now = position(&catalog, id).await;

    let refused = within(catalog.rewind(id, turns(1), Some(read))).await;
    assert!(
        matches!(refused, Err(MekaError::Precondition { position }) if position == now.0),
        "{refused:?}"
    );
    assert_eq!(rewinds(&store, id).await, 0);
    within(catalog.rewind(id, turns(1), Some(now)))
        .await
        .expect("rewound at the position named");
}

/// The same, on a dormant session's rows.
#[tokio::test(start_paused = true)]
async fn a_dormant_rewind_unless_changed_is_refused_once_the_log_has_moved() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one", "two"], vec![]).await;
    let catalog = runtime.catalog();
    let now = position(&catalog, id).await;

    let refused = within(catalog.rewind(id, turns(1), Some(RowPosition(now.0 - 1)))).await;
    assert!(
        matches!(refused, Err(MekaError::Precondition { position }) if position == now.0),
        "{refused:?}"
    );
    assert_eq!(rewinds(&store, id).await, 0);
    within(catalog.rewind(id, turns(1), Some(now)))
        .await
        .expect("rewound at the position named");
    assert!(!registered(&runtime, id), "left dormant");
}

/// A rewind to a turn the context does not hold is refused as that, and cuts nothing.
#[tokio::test(start_paused = true)]
async fn a_rewind_to_a_turn_the_context_lacks_is_refused_and_cuts_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let elsewhere = Uuid::new_v4();

    let refused = within(
        runtime
            .catalog()
            .rewind(id, RewindTo::Turn(elsewhere), None),
    )
    .await;
    assert!(
        matches!(refused, Err(MekaError::TurnNotInContext { turn }) if turn == elsewhere),
        "{refused:?}"
    );
    assert_eq!(rewinds(&store, id).await, 0);
}

/// A rewind of more turns than the context holds is refused, naming how many it holds.
#[tokio::test(start_paused = true)]
async fn a_rewind_of_more_turns_than_the_context_holds_names_how_many_it_holds() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one", "two"], vec![]).await;

    let refused = within(runtime.catalog().rewind(id, turns(5), None)).await;
    assert!(
        matches!(refused, Err(MekaError::TooFewTurns { turns: 2 })),
        "{refused:?}"
    );
    within(runtime.catalog().rewind(id, turns(2), None))
        .await
        .expect("as many as it holds");
}

/// A rewind of a session another process holds is refused as locked, and cuts nothing.
#[tokio::test(start_paused = true)]
async fn a_rewind_of_a_session_another_process_holds_is_refused_as_locked() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let holder = install.runtime(&scripts).await;
    within(holder.session(id).status()).await.expect("held");

    let refused = within(runtime.catalog().rewind(id, turns(1), None)).await;
    assert!(
        matches!(&refused, Err(MekaError::SessionLocked(locked)) if *locked == id),
        "{refused:?}"
    );
    assert_eq!(rewinds(&store, id).await, 0);
}

/// A fork at a turn copies the conversation as it stood before that turn, and leaves the source
/// as it was.
#[tokio::test(start_paused = true)]
async fn a_fork_at_a_turn_copies_up_to_that_turn_and_leaves_the_source() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one", "two"], vec![]).await;
    let catalog = runtime.catalog();
    let context = within(catalog.context(id)).await.expect("its context");
    let second = context.messages[2]
        .turn_id
        .expect("the second turn's prompt");

    let copy = within(catalog.fork(id, Fork {
        at_turn: Some(second),
        ..Fork::default()
    }))
    .await
    .expect("forked");
    let copy = copy.id().expect("the copy's row");
    assert_eq!(messages(&store, copy).await, 2, "the first turn alone");
    assert_eq!(messages(&store, id).await, 4, "the source as it was");
}

/// A fork unless the source has changed is refused once it has moved past the position named.
#[tokio::test(start_paused = true)]
async fn a_fork_unless_changed_is_refused_once_the_source_moved() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one", "two"], vec![]).await;
    let catalog = runtime.catalog();
    let now = position(&catalog, id).await;

    let refused = within(catalog.fork(id, Fork {
        unless_changed: Some(RowPosition(now.0 - 1)),
        ..Fork::default()
    }))
    .await;
    assert!(
        matches!(refused, Err(MekaError::Precondition { position }) if position == now.0),
        "{refused:?}"
    );
    within(catalog.fork(id, Fork {
        unless_changed: Some(now),
        ..Fork::default()
    }))
    .await
    .expect("forked at the position named");
}

/// A fork lets its copy go: it opens here, from its own rows, once the fork is answered.
#[tokio::test(start_paused = true)]
async fn a_fork_s_copy_opens_here_after_the_fork() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    within(runtime.session(id).status())
        .await
        .expect("resident");

    let copy = within(runtime.catalog().fork(id, Fork::default()))
        .await
        .expect("forked");
    let copy = copy.id().expect("the copy's row");
    within(runtime.session(copy).status())
        .await
        .expect("the copy opens");
}

/// A session's row records the token that created it, and a fork's copy the token that made the
/// copy, never the source's: none for a host that has no tokens.
#[tokio::test(start_paused = true)]
async fn a_session_created_or_forked_records_the_token_that_did_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(NewSession {
        token_id: Some("creator".to_string()),
        ..install.session()
    }))
    .await
    .expect("created");
    let id = handle.id().expect("its row");
    assert_eq!(token_of(&store, id).await.as_deref(), Some("creator"));

    let catalog = runtime.catalog();
    let forked = within(catalog.fork(id, Fork {
        token_id: Some("forker".to_string()),
        ..Fork::default()
    }))
    .await
    .expect("forked")
    .id()
    .expect("the copy's row");
    assert_eq!(token_of(&store, forked).await.as_deref(), Some("forker"));
    let untokened = within(catalog.fork(id, Fork::default()))
        .await
        .expect("forked")
        .id()
        .expect("the copy's row");
    assert_eq!(token_of(&store, untokened).await, None);
}

/// A fork of a sub-agent's session is made, and its copy is a sub-agent's too, which nothing here
/// opens.
#[tokio::test(start_paused = true)]
async fn a_fork_of_a_sub_agent_s_session_is_a_sub_agent_s_copy() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let parent = stored(&install, &runtime).await;
    let (child, lock) = store
        .create_child_session_for_test(
            parent,
            Some(install.work()),
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's session");
    drop(lock);

    let copy = within(runtime.catalog().fork(child, Fork::default()))
        .await
        .expect("forked");
    let copy = copy.id().expect("the copy's row");
    let terms = store
        .spawn_terms(copy)
        .await
        .expect("read")
        .expect("a sub-agent's terms");
    assert_eq!(terms.parent, Some(parent));
    let refused = within(runtime.session(copy).status()).await;
    assert!(
        matches!(refused, Err(MekaError::SessionNotDrivable(_))),
        "{refused:?}"
    );
}

/// A fork of a session another process holds is refused as locked, and makes no copy.
#[tokio::test(start_paused = true)]
async fn a_fork_of_a_session_another_process_holds_is_refused_as_locked() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let holder = install.runtime(&scripts).await;
    within(holder.session(id).status()).await.expect("held");
    let before = within(
        runtime
            .catalog()
            .list(SessionFilter::default(), Page::default()),
    )
    .await
    .expect("listed")
    .sessions
    .len();

    let refused = within(runtime.catalog().fork(id, Fork::default())).await;
    assert!(
        matches!(&refused, Err(MekaError::SessionLocked(locked)) if *locked == id),
        "{refused:?}"
    );
    let after = within(
        runtime
            .catalog()
            .list(SessionFilter::default(), Page::default()),
    )
    .await
    .expect("listed")
    .sessions
    .len();
    assert_eq!(after, before, "no copy");
}

/// An export of a session another process holds is refused as locked.
#[tokio::test(start_paused = true)]
async fn an_export_of_a_session_another_process_holds_is_refused_as_locked() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let holder = install.runtime(&scripts).await;
    within(holder.session(id).status()).await.expect("held");

    let refused = within(runtime.catalog().export(id)).await.map(|_| ());
    assert!(
        matches!(&refused, Err(MekaError::SessionLocked(locked)) if *locked == id),
        "{refused:?}"
    );
}

/// A compaction of a dormant session makes it resident, and one whose session's task dies once it
/// has compacted is answered as work that did not end and is not made again.
#[tokio::test(start_paused = true)]
async fn a_compaction_whose_session_dies_after_it_is_answered_unsettled_and_made_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![
        text_round("a summary"),
        text_round("a summary again"),
    ])
    .await;
    let handle = runtime.session(id);
    let (there, go_on) = handle.hold_the_next_flight_for_test();
    let compacting = runtime.catalog().compact(id, Compact::default());
    within(there).await.expect("held once it has compacted");

    runtime.abort_for_test(id);
    let refused = within(compacting).await;
    assert_eq!(
        refused.map(|_| ()).map_err(|error| error.to_string()),
        Err(MekaError::Internal(died_while("compact the conversation")).to_string())
    );
    drop(go_on);
    assert_eq!(store.count_compactions(id).await.expect("counted"), 1);
}

/// A compaction sent to a session that then closes without beginning it is sent again, to the
/// session opened again, and made there once.
#[tokio::test(start_paused = true)]
async fn a_compaction_sent_to_a_session_that_closes_unbegun_is_made_once_on_it_opened_again() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    // The checkpoint's turn says something and submits nothing, so the summarizer writes it.
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![
        text_round("nothing to submit"),
        text_round("a summary"),
    ])
    .await;
    let handle = runtime.session(id);
    within(handle.status()).await.expect("resident");

    // Both sent while the session serves nothing, the release first.
    let go_on = handle.stall_for_test();
    let released = handle.release(Undelivered::Stay);
    let compacting = runtime.catalog().compact(id, Compact::default());
    drop(go_on);
    within(released).await.expect("released");
    let compacted = within(compacting)
        .await
        .expect("compacted on the session opened again");
    assert!(matches!(
        compacted.compaction.row,
        crate::event::Row::Compaction { .. }
    ));
    assert_eq!(store.count_compactions(id).await.expect("counted"), 1);
    assert!(registered(&runtime, id), "resident again");
}

// Delete, enqueue, withdraw and import.

/// A sub-agent's session under `parent`, written as a spawn writes it, its lock let go.
async fn child_of(install: &Install, store: &meka_store::Store, parent: Uuid) -> Uuid {
    let (child, lock) = store
        .create_child_session_for_test(
            parent,
            Some(install.work()),
            Vec::new(),
            None,
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's session");
    drop(lock);
    child
}

/// What `process` has been told and not yet read, without waiting.
fn told(process: &mut crate::stream::ProcessSubscription) -> Vec<Arc<ProcessEvent>> {
    let mut told = Vec::new();
    while let Some(Some(published)) = process.next().now_or_never() {
        told.push(published.event);
    }
    told
}

/// The deletions and releases among `told`, in order.
fn deletions(told: &[Arc<ProcessEvent>]) -> Vec<String> {
    told.iter()
        .filter_map(|event| match &**event {
            ProcessEvent::SessionDeleted { id } => Some(format!("deleted {id}")),
            ProcessEvent::Released { id, .. } => Some(format!("released {id}")),
            _ => None,
        })
        .collect()
}

/// The inbox changes among `told`, in order: the session and whose it is, the item, what it was
/// and what it is.
fn inbox_changes(
    told: &[Arc<ProcessEvent>],
) -> Vec<(Uuid, Sharing, Uuid, Option<InboxState>, InboxState)> {
    told.iter()
        .filter_map(|event| match &**event {
            ProcessEvent::Inbox {
                session,
                whose,
                change,
            } => Some((
                *session,
                *whose,
                change.item.id,
                change.was,
                change.item.state(),
            )),
            _ => None,
        })
        .collect()
}

/// What `subscription` was told last, once it has ended.
async fn last_told(mut subscription: Subscription) -> Arc<Event> {
    let mut last = None;
    while let Some(published) = within(subscription.next()).await {
        last = Some(published.event);
    }
    last.expect("something was told")
}

/// An item left for session `id` through the store, as another process leaves one.
async fn left_through_the_store(store: &meka_store::Store, id: Uuid) -> Uuid {
    store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                id,
                meka_base::conversation::InboxClass::Followup,
                None,
                "read this",
            )
            .expect("an item"),
        )
        .await
        .expect("left")
        .id
}

/// A resident session's delete is answered once it has closed: its rows are gone with its
/// sub-agent's, each told deleted ahead of its release, it closes, the registry holds it no more,
/// and its lock is given up.
#[tokio::test(start_paused = true)]
async fn a_resident_delete_closes_the_session_after_its_rows() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let child = child_of(&install, &store, id).await;
    let watching = within(runtime.session(id).attach(Observer::default()))
        .await
        .expect("attached");
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(runtime.catalog().delete(id)).await.expect("deleted");
    assert!(!registered(&runtime, id), "gone from the registry");
    assert!(store.lock_session(id).is_ok(), "its lock given up");
    assert_eq!(deletions(&told(&mut process)), [
        format!("deleted {child}"),
        format!("deleted {id}"),
        format!("released {id}"),
    ]);
    for gone in [id, child] {
        assert!(!store.session_exists(gone).await.expect("reads"), "deleted");
    }
    let last = last_told(watching).await;
    assert!(matches!(*last, Event::Closed), "{last:?}");
}

/// A delete while a turn runs is refused, as an export is, and deletes nothing.
#[tokio::test(start_paused = true)]
async fn a_delete_while_a_turn_runs_is_refused_and_deletes_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let gate = CancellationToken::new();
    let id = with_turns(&install, &runtime, &scripts, &[], vec![holding(&gate)]).await;
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says("hold"))).await.expect("admitted");
    next_start(&mut events).await;

    let refused = within(runtime.catalog().delete(id)).await;
    assert!(
        matches!(refused, Err(MekaError::TurnInFlight { .. })),
        "{refused:?}"
    );
    assert!(store.session_exists(id).await.expect("reads"), "kept");
    gate.cancel();
    next_end(&mut events).await;
    assert!(registered(&runtime, id), "still resident");
}

/// A resident delete the store refuses is answered with the store's error once the session has
/// closed: its rows stay, nothing is told deleted, and it closes.
#[tokio::test(start_paused = true)]
async fn a_delete_the_store_refuses_is_answered_its_error_and_leaves_the_rows() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let watching = within(runtime.session(id).attach(Observer::default()))
        .await
        .expect("attached");
    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_deletes BEFORE DELETE ON sessions BEGIN SELECT RAISE(ABORT, \
             'refused'); END",
        )
        .await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    let refused = within(runtime.catalog().delete(id)).await;
    assert!(
        matches!(refused, Err(MekaError::Database(_))),
        "{refused:?}"
    );
    assert!(store.session_exists(id).await.expect("reads"), "kept");
    assert_eq!(deletions(&told(&mut process)), [format!("released {id}")]);
    let last = last_told(watching).await;
    assert!(matches!(*last, Event::Closed), "{last:?}");
}

/// A dormant session's delete takes its tree, tells each row deleted, and leaves no lock held.
#[tokio::test(start_paused = true)]
async fn a_dormant_delete_takes_its_tree_and_tells_each_row_deleted() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let child = child_of(&install, &store, id).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(runtime.catalog().delete(id)).await.expect("deleted");
    assert_eq!(deletions(&told(&mut process)), [
        format!("deleted {child}"),
        format!("deleted {id}"),
    ]);
    for gone in [id, child] {
        assert!(!store.session_exists(gone).await.expect("reads"), "deleted");
    }
    assert!(!registered(&runtime, id), "not opened");
    assert!(lock_is_free(&store, id).await, "no lock held");
}

/// A delete of a session another process holds is refused as locked, and deletes nothing.
#[tokio::test(start_paused = true)]
async fn a_delete_of_a_session_another_process_holds_is_refused_as_locked() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let holder = install.runtime(&scripts).await;
    within(holder.session(id).status()).await.expect("held");

    let refused = within(runtime.catalog().delete(id)).await;
    assert!(
        matches!(&refused, Err(MekaError::SessionLocked(locked)) if *locked == id),
        "{refused:?}"
    );
    assert!(store.session_exists(id).await.expect("reads"), "kept");
}

/// A delete of a session the store lacks is not found.
#[tokio::test(start_paused = true)]
async fn a_delete_of_an_unknown_session_is_not_found() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = Uuid::new_v4();

    let refused = within(runtime.catalog().delete(id)).await;
    assert!(
        matches!(&refused, Err(MekaError::SessionNotFound(missing)) if *missing == id),
        "{refused:?}"
    );
}

/// A delete of a sub-agent's session is made, as HTTP's is: it takes the sub-agent and leaves its
/// parent.
#[tokio::test(start_paused = true)]
async fn a_delete_of_a_sub_agent_s_session_takes_it_and_leaves_its_parent() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let parent = stored(&install, &runtime).await;
    let child = child_of(&install, &store, parent).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(runtime.catalog().delete(child))
        .await
        .expect("deleted");
    assert_eq!(deletions(&told(&mut process)), [format!("deleted {child}")]);
    assert!(
        !store.session_exists(child).await.expect("reads"),
        "deleted"
    );
    assert!(store.session_exists(parent).await.expect("reads"), "kept");
}

/// A session's MCP resource subscriptions outlive its release, since it comes back, and go when
/// it is deleted, through every door that deletes one: a resident session's delete, a dormant
/// one's with the sub-agent in its tree, and the sweep of every session. Kept, they would have
/// the server watch for nobody, and nothing could end them.
#[tokio::test(start_paused = true)]
async fn a_session_s_resource_subscriptions_outlive_its_release_and_go_with_its_deletion() {
    let install = Install::with(
        "\n[[mcp.servers]]\nname = \"srv\"\ntransport = \"stdio\"\ncommand = \"true\"\ndisabled = \
         true\n",
    );
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let manager = runtime.assembly().mcp_manager.clone().expect("a client");
    let entry = manager.server_entry("srv").expect("the server's entry");
    let holds = |id: Uuid| manager.subscription_holders().contains(&id);

    let resident = stored(&install, &runtime).await;
    let handle = runtime.session(resident);
    within(handle.status()).await.expect("resident");
    entry.hold_for_test(resident, "file:///a");
    within(handle.release(Undelivered::Stay))
        .await
        .expect("released");
    assert!(holds(resident), "a release keeps what the session holds");
    within(runtime.session(resident).status())
        .await
        .expect("resident again");
    within(runtime.catalog().delete(resident))
        .await
        .expect("deleted");
    assert!(!holds(resident), "a resident session's delete");

    let dormant = stored(&install, &runtime).await;
    let child = child_of(&install, &store, dormant).await;
    entry.hold_for_test(dormant, "file:///a");
    entry.hold_for_test(child, "file:///b");
    within(runtime.catalog().delete(dormant))
        .await
        .expect("deleted");
    assert!(!holds(dormant), "a dormant session's delete");
    assert!(!holds(child), "the sub-agent deleted with it");

    let swept = stored(&install, &runtime).await;
    entry.hold_for_test(swept, "file:///a");
    within(runtime.catalog().delete_all()).await.expect("swept");
    assert!(!holds(swept), "the sweep of every session");
    assert!(
        entry.subscribed_uris_for_test().is_empty(),
        "nothing is left for the server to watch"
    );
}

/// The deletions no one asks for by id let go of what their sessions held too: a session the
/// process deletes when it lets it go for idleness, the retention sweep, and the sweep of what no
/// turn has touched within a window.
#[tokio::test(start_paused = true)]
async fn the_deletions_of_idle_and_expired_sessions_let_go_of_their_resource_subscriptions() {
    let install = Install::with(
        "\n[session]\nretention = \"1d\"\n\n[[mcp.servers]]\nname = \"srv\"\ntransport = \
         \"stdio\"\ncommand = \"true\"\ndisabled = true\n",
    );
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, crate::process::RuntimeSettings {
            delete_when_idle: true,
            ..idle_after_a_minute()
        })
        .await;
    let store = runtime.store_for_test();
    let manager = runtime.assembly().mcp_manager.clone().expect("a client");
    let entry = manager.server_entry("srv").expect("the server's entry");
    let holds = |id: Uuid| manager.subscription_holders().contains(&id);
    let expire = async |id: Uuid| {
        store
            .run_sql_for_test(&format!(
                "UPDATE sessions SET updated_at = '2029-12-01T00:00:00+00:00' WHERE id = '{id}'"
            ))
            .await;
    };

    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let idle = handle.id().expect("its row is written");
    entry.hold_for_test(idle, "file:///a");
    let watching = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    wait(61).await;
    assert!(
        matches!(*last_told(watching).await, Event::Closed),
        "closed"
    );
    assert!(!store.session_exists(idle).await.expect("reads"), "deleted");
    assert!(!holds(idle), "deleted for its idleness");

    let expired = stored(&install, &runtime).await;
    entry.hold_for_test(expired, "file:///a");
    expire(expired).await;
    within(runtime.sweep_expired()).await.expect("swept");
    assert!(
        !store.session_exists(expired).await.expect("reads"),
        "deleted"
    );
    assert!(!holds(expired), "the retention sweep");

    let unused = stored(&install, &runtime).await;
    entry.hold_for_test(unused, "file:///a");
    expire(unused).await;
    within(
        runtime
            .catalog()
            .delete_unused_for(Duration::from_secs(86_400)),
    )
    .await
    .expect("swept");
    assert!(
        !store.session_exists(unused).await.expect("reads"),
        "deleted"
    );
    assert!(!holds(unused), "the sweep of what no turn touched");
}

/// An item left for a dormant session where the process opens turns is told, then opens the
/// session and its turn at once: no sweep comes between.
#[tokio::test(start_paused = true)]
async fn an_item_left_for_a_dormant_session_opens_its_turn_at_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await.runtime;
    let id = with_turns(&install, &runtime, &scripts, &[], vec![text_round("read")]).await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    let asked = tokio::time::Instant::now();

    let left = within(runtime.catalog().enqueue(id, item("read this")))
        .await
        .expect("left");
    assert!(!left.replayed);
    let mut order = Vec::new();
    loop {
        let event = within(process.next()).await.expect("the stream").event;
        match &*event {
            ProcessEvent::Inbox {
                session, change, ..
            } if *session == id && change.was.is_none() => {
                order.push("told");
            }
            ProcessEvent::Resident { .. } => order.push("resident"),
            ProcessEvent::Turn {
                session,
                event: TurnEvent::Started(_),
                ..
            } if *session == id => {
                order.push("started");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(order, ["told", "resident", "started"]);
    assert_eq!(tokio::time::Instant::now(), asked, "opened at once");
}

/// An item left again on a dormant session under a key used before answers the earlier item, and
/// tells nothing more.
#[tokio::test(start_paused = true)]
async fn a_replayed_key_on_a_dormant_session_tells_nothing_more() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let keyed = || NewInboxItem {
        key: Some(("token".to_string(), "once".to_string())),
        ..item("read this")
    };
    let mut process = runtime.subscribe(ReadFrom::Now);

    let first = within(runtime.catalog().enqueue(id, keyed()))
        .await
        .expect("left");
    assert!(!registered(&runtime, id), "dormant still");
    let again = within(runtime.catalog().enqueue(id, keyed()))
        .await
        .expect("answered");
    assert!(!first.replayed && again.replayed);
    assert_eq!(again.item.id, first.item.id);
    assert_eq!(inbox_changes(&told(&mut process)), [(
        id,
        Sharing::Root,
        first.item.id,
        None,
        InboxState::Pending
    )]);
}

/// An item left for a session another process holds is refused as locked, and nothing is left.
#[tokio::test(start_paused = true)]
async fn an_item_left_for_a_session_another_process_holds_is_refused_as_locked() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let holder = install.runtime(&scripts).await;
    within(holder.session(id).status()).await.expect("held");

    let refused = within(runtime.catalog().enqueue(id, item("read this")))
        .await
        .map(|_| ());
    assert!(
        matches!(&refused, Err(MekaError::SessionLocked(locked)) if *locked == id),
        "{refused:?}"
    );
    let open = within(runtime.catalog().inbox(id))
        .await
        .expect("its inbox");
    assert!(open.is_empty(), "{open:?}");
}

/// An item left for a sub-agent's session is refused as not drivable.
#[tokio::test(start_paused = true)]
async fn an_item_left_for_a_sub_agent_s_session_is_refused_as_not_drivable() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let parent = stored(&install, &runtime).await;
    let child = child_of(&install, &store, parent).await;

    let refused = within(runtime.catalog().enqueue(child, item("read this")))
        .await
        .map(|_| ());
    assert!(
        matches!(refused, Err(MekaError::SessionNotDrivable(_))),
        "{refused:?}"
    );
}

/// An item of a session another process holds is taken back from here, with no lock, and told.
#[tokio::test(start_paused = true)]
async fn an_item_of_a_session_another_process_holds_is_taken_back_and_told() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let holder = install.open(&scripts, Serves::Nothing).await.runtime;
    within(holder.session(id).status()).await.expect("held");
    let left = left_through_the_store(&store, id).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    let taken = within(runtime.catalog().withdraw(id, left))
        .await
        .expect("taken back");
    assert_eq!(taken.state(), InboxState::Withdrawn);
    assert_eq!(inbox_changes(&told(&mut process)), [(
        id,
        Sharing::Root,
        left,
        Some(InboxState::Pending),
        InboxState::Withdrawn
    )]);
}

/// A dormant sub-agent's item taken back is told as a sub-agent's, as its row records it.
#[tokio::test(start_paused = true)]
async fn a_dormant_sub_agent_s_item_taken_back_is_told_as_a_sub_agent_s() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let parent = stored(&install, &runtime).await;
    let child = child_of(&install, &store, parent).await;
    let left = left_through_the_store(&store, child).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(runtime.catalog().withdraw(child, left))
        .await
        .expect("taken back");
    assert_eq!(inbox_changes(&told(&mut process)), [(
        child,
        Sharing::Child,
        left,
        Some(InboxState::Pending),
        InboxState::Withdrawn
    )]);
}

/// An item of another session is not open on this one, and is left where it is.
#[tokio::test(start_paused = true)]
async fn an_item_of_another_session_is_not_taken_back() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let this = stored(&install, &runtime).await;
    let other = stored(&install, &runtime).await;
    let left = left_through_the_store(&store, other).await;

    let refused = within(runtime.catalog().withdraw(this, left))
        .await
        .map(|_| ());
    assert!(
        matches!(&refused, Err(MekaError::InboxItemNotOpen { item }) if *item == left),
        "{refused:?}"
    );
    let still = store.inbox_store().get(left).await.expect("read");
    assert_eq!(still.map(|item| item.state()), Some(InboxState::Pending));
}

/// An import binds every session it holds to the profile named and its root to the level named,
/// and tells each created once, root first.
#[tokio::test(start_paused = true)]
async fn an_import_is_bound_to_a_profile_and_a_level_and_told_created_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    child_of(&install, &store, id).await;
    let archive = within(runtime.catalog().export(id))
        .await
        .expect("exported");
    let mut process = runtime.subscribe(ReadFrom::Now);

    let imported = within(runtime.catalog().import(archive, ImportBinding {
        profile: Some("other-profile".to_string()),
        level: Some(Permission::Workspace),
    }))
    .await
    .expect("imported");
    let rows: Vec<SessionSummary> = told(&mut process)
        .iter()
        .filter_map(|event| match &**event {
            ProcessEvent::SessionCreated(record) => Some(record.row.clone().expect("its row")),
            _ => None,
        })
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].parent_id, None, "the root first");
    assert_eq!((imported.root, imported.written), (rows[0].id, 2));
    assert_eq!(rows[1].parent_id, Some(rows[0].id));
    assert!(
        rows.iter().all(|row| row.profile == "other-profile"),
        "{rows:?}"
    );
    assert_eq!(rows[0].permission, Some(Permission::Workspace));
}

/// An import at a level this installation has not enabled is refused, and writes nothing.
#[tokio::test(start_paused = true)]
async fn an_import_at_a_level_not_enabled_is_refused_and_writes_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let archive = within(runtime.catalog().export(id))
        .await
        .expect("exported");
    let listed = || async {
        within(
            runtime
                .catalog()
                .list(SessionFilter::default(), Page::default()),
        )
        .await
        .expect("listed")
        .sessions
        .len()
    };
    let before = listed().await;

    let refused = within(runtime.catalog().import(archive, ImportBinding {
        profile: None,
        level: Some(Permission::Unrestricted),
    }))
    .await
    .map(|_| ());
    assert!(
        matches!(refused, Err(MekaError::DisabledLevel { .. })),
        "{refused:?}"
    );
    assert_eq!(listed().await, before, "nothing written");
}

/// An archive exported and imported reads back as the conversation it was exported from, under
/// a new id.
#[tokio::test(start_paused = true)]
async fn an_archive_exported_and_imported_reads_back_the_same_conversation() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one", "two"], vec![]).await;
    let archive = within(runtime.catalog().export(id))
        .await
        .expect("exported");

    let imported = within(runtime.catalog().import(archive, ImportBinding::default()))
        .await
        .expect("imported");
    let copy = imported.root;
    assert_ne!(copy, id);
    let read = |id| {
        let store = store.clone();
        async move {
            store
                .load_conversation(id)
                .await
                .expect("the conversation")
                .conversation
        }
    };
    assert_eq!(read(copy).await.as_slice(), read(id).await.as_slice());
}

/// A dormant delete holds its claim to its end: while it is in flight the session is registered,
/// and an edit of the same id asked meanwhile is served after it, on rows that are gone.
#[tokio::test(start_paused = true)]
async fn a_dormant_delete_holds_its_claim_until_it_has_ended() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let (there, go_on) = runtime.catalog().hold_dormant_edit_for_test(id);
    let deleting = runtime.catalog().delete(id);
    within(there).await.expect("held before its write");

    assert!(registered(&runtime, id), "claimed while it deletes");
    let meanwhile = runtime
        .catalog()
        .set(id, SettingChange::Title(Some("late".to_string())));
    drop(go_on);
    within(deleting).await.expect("deleted");
    let after = within(meanwhile).await;
    assert!(
        matches!(after, Err(MekaError::SessionNotFound(gone)) if gone == id),
        "{after:?}"
    );
}

/// A dormant withdrawal holds its claim to its end: while it is in flight the session is
/// registered, and a withdrawal of the same item asked meanwhile is served after it, and finds the
/// item taken back.
#[tokio::test(start_paused = true)]
async fn a_dormant_withdrawal_holds_its_claim_until_it_has_ended() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let left = left_through_the_store(&store, id).await;
    let (there, go_on) = runtime.catalog().hold_dormant_edit_for_test(id);
    let first = runtime.catalog().withdraw(id, left);
    within(there).await.expect("held before its write");

    assert!(
        registered(&runtime, id),
        "claimed while it takes the item back"
    );
    let second = runtime.catalog().withdraw(id, left);
    drop(go_on);
    let taken = within(first).await.expect("taken back");
    assert_eq!(taken.state(), InboxState::Withdrawn);
    let refused = within(second).await.map(|_| ());
    assert!(
        matches!(&refused, Err(MekaError::InboxItemNotOpen { item }) if *item == left),
        "{refused:?}"
    );
}

/// A dormant rewind holds its claim to its end: an opening asked for while it is in flight waits
/// behind it, rather than meeting the lock the rewind holds, and opens on the conversation the
/// rewind left, which its next turn sends.
#[tokio::test(start_paused = true)]
async fn a_dormant_rewind_holds_its_claim_until_it_has_ended() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one", "two"], vec![]).await;
    let provider = scripts.give(id, vec![text_round("answered three")]);
    let rewinding = runtime.catalog().rewind(id, turns(1), None);
    // Claimed as it is asked for, so the opening below is asked for while it is in flight.
    assert!(registered(&runtime, id), "claimed while it rewinds");
    let opening = runtime.session(id);
    let status = opening.status();
    within(rewinding).await.expect("rewound");
    within(status)
        .await
        .expect("the opening waits behind the rewind's claim, then opens");
    assert_eq!(rewinds(&store, id).await, 1);

    run_a_turn(&opening, "three").await;
    let sent: Vec<String> = provider.streams()[0]
        .messages
        .iter()
        .map(Message::text_content)
        .collect();
    assert!(
        sent.iter().any(|text| text.contains("answered one")),
        "{sent:?}"
    );
    assert!(
        !sent.iter().any(|text| text.contains("answered two")),
        "the session opened on the conversation before the rewind: {sent:?}"
    );
}

/// A dormant change of profile holds its claim to its end: an opening asked for while it is in
/// flight waits behind it, rather than meeting the lock the change holds, and opens on the profile
/// the change wrote, so the session runs the profile its row names.
#[tokio::test(start_paused = true)]
async fn a_dormant_change_of_profile_holds_its_claim_until_it_has_ended() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let moving = runtime
        .catalog()
        .set(id, SettingChange::Profile("other-profile".to_string()));
    // Claimed as it is asked for, so the opening below is asked for while it is in flight.
    assert!(registered(&runtime, id), "claimed while it changes");
    let opening = runtime.session(id);
    let status = opening.status();
    let moved = within(moving).await.expect("moved");
    assert_eq!(moved.settings.profile, "other-profile");
    let status = within(status)
        .await
        .expect("the opening waits behind the change's claim, then opens");
    assert_eq!(
        status.record.settings.profile, "other-profile",
        "the session runs a profile its row no longer names"
    );
    assert_eq!(row(&store, id).await.profile, "other-profile");
}

/// An item left for a session the store lacks is refused as not found, and leaves no lock file.
#[tokio::test(start_paused = true)]
async fn an_item_left_for_an_unknown_session_is_not_found_and_leaves_no_lock_file() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let nobody = Uuid::new_v4();

    let refused = within(runtime.catalog().enqueue(nobody, item("read this")))
        .await
        .map(|_| ());
    assert!(
        matches!(&refused, Err(MekaError::SessionNotFound(gone)) if *gone == nobody),
        "{refused:?}"
    );
    let locks = install.work().join("..").join("data").join("locks");
    assert!(
        locks.is_dir(),
        "the store keeps its locks in {}",
        locks.display()
    );
    assert!(
        !locks.join(format!("{nobody}.lock")).exists(),
        "a lock file was left for a session that does not exist"
    );
}

/// An item taken back from a session the store lacks is refused as not found.
#[tokio::test(start_paused = true)]
async fn an_item_taken_back_from_an_unknown_session_is_not_found() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let nobody = Uuid::new_v4();

    let refused = within(runtime.catalog().withdraw(nobody, Uuid::new_v4()))
        .await
        .map(|_| ());
    assert!(
        matches!(&refused, Err(MekaError::SessionNotFound(gone)) if *gone == nobody),
        "{refused:?}"
    );
}

/// A replayed key tells the watcher nothing where the process opens turns: the earlier item, left
/// by another process and still waiting, is found by the next poll, and the replay opens nothing.
#[tokio::test(start_paused = true)]
async fn a_replayed_key_opens_nothing_where_the_process_opens_turns() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Unheld).await.runtime;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &[], vec![text_round("read")]).await;
    let (token, key) = ("token".to_string(), "once".to_string());
    store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                id,
                meka_base::conversation::InboxClass::Followup,
                None,
                "read this",
            )
            .expect("an item")
            .idempotent(token.clone(), key.clone()),
        )
        .await
        .expect("left");
    let mut process = runtime.subscribe(ReadFrom::Now);
    let asked = tokio::time::Instant::now();

    let again = within(runtime.catalog().enqueue(id, NewInboxItem {
        key: Some((token, key)),
        ..item("read this")
    }))
    .await
    .expect("answered");
    assert!(again.replayed);
    loop {
        let event = within(process.next()).await.expect("the stream").event;
        if matches!(&*event, ProcessEvent::Resident { .. }) {
            break;
        }
    }
    assert!(
        tokio::time::Instant::now() > asked,
        "opened by the poll, not by the replay"
    );
}

/// An import answers its root's id, how many sessions it wrote, and tells its root first, whatever
/// the archive's order: here a sub-agent whose parent the archive lacks is listed ahead of it.
#[tokio::test(start_paused = true)]
async fn an_import_answers_its_root_first_whatever_the_archive_s_order() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    child_of(&install, &store, id).await;
    let archive = within(runtime.catalog().export(id))
        .await
        .expect("exported");
    let mut archive = serde_json::to_value(&archive).expect("as JSON");
    let sessions = archive["sessions"].as_array_mut().expect("its sessions");
    sessions.reverse();
    sessions[0]["parent_id"] = serde_json::json!(Uuid::new_v4().to_string());
    let archive = serde_json::from_value(archive).expect("an archive");
    let mut process = runtime.subscribe(ReadFrom::Now);

    let imported = within(runtime.catalog().import(archive, ImportBinding::default()))
        .await
        .expect("imported");
    let ids: Vec<Uuid> = told(&mut process)
        .iter()
        .filter_map(|event| match &**event {
            ProcessEvent::SessionCreated(record) => record.id(),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(messages(&store, ids[0]).await, 2, "the root first");
    assert_eq!(
        (imported.root, imported.written),
        (ids[0], 2),
        "the root the archive lists second, and both written"
    );
}

/// A dormant session's rewind tells the process the session's record after the items it offers
/// again, its row as the rewind left it.
#[tokio::test(start_paused = true)]
async fn a_dormant_rewind_tells_the_process_the_session_s_record_after_its_items() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.open(&scripts, Serves::Nothing).await.runtime;
    let (id, ..) = with_an_item_taken(&install, &runtime, &scripts, false).await;
    within(runtime.session(id).release(Undelivered::Stay))
        .await
        .expect("released");
    let mut process = runtime.subscribe(ReadFrom::Now);
    within(runtime.catalog().rewind(id, turns(1), None))
        .await
        .expect("rewound");
    let mut told = Vec::new();
    while let Some(Some(published)) = process.next().now_or_never() {
        told.push(published.event);
    }
    assert!(
        matches!(
            told.as_slice(),
            [.., item, record]
                if matches!(&**item, ProcessEvent::Inbox { .. })
                    && matches!(&**record, ProcessEvent::Session(record) if record.id() == Some(id))
        ),
        "{told:?}"
    );
}

/// A fork's copy is told as created, once, whether the source is resident here or dormant.
#[tokio::test(start_paused = true)]
async fn a_fork_s_copy_is_told_created_once_from_a_resident_source_and_a_dormant_one() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    for resident in [true, false] {
        if resident {
            within(runtime.session(id).status())
                .await
                .expect("resident");
        } else {
            let handle = runtime.session(id);
            within(handle.release(Undelivered::Stay))
                .await
                .expect("released");
            within(handle.closed()).await;
        }
        let mut process = runtime.subscribe(ReadFrom::Now);
        let copy = within(runtime.catalog().fork(id, Fork::default()))
            .await
            .expect("forked")
            .id()
            .expect("the copy's row");
        let mut created = 0;
        while let Some(Some(published)) = process.next().now_or_never() {
            if matches!(&*published.event, ProcessEvent::SessionCreated(record) if record.id() == Some(copy))
            {
                created += 1;
            }
        }
        assert_eq!(created, 1, "resident: {resident}");
    }
}

/// A fork's copy that its caller goes on in is open here by the time it is told created, so that
/// a host reading the copy's record as it is told reads what a session held here shows, as the
/// caller answers with it.
#[tokio::test(start_paused = true)]
async fn a_fork_s_copy_opened_for_its_caller_is_open_when_it_is_told_created() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    let forked = runtime
        .catalog()
        .fork_and_open(id, Fork::default(), OpenOptions::default());
    let copy = loop {
        let published = within(process.next()).await.expect("the process's events");
        if let ProcessEvent::SessionCreated(record) = &*published.event {
            break record.id().expect("the copy's row");
        }
    };
    let opened_when_told = runtime
        .lookup(copy)
        .map(|(_, live)| live.settings.is_some());
    assert_eq!(
        opened_when_told,
        Some(true),
        "told created before it was open"
    );
    let record = within(forked)
        .await
        .expect("forked")
        .expect("the copy opened");
    assert_eq!(record.id(), Some(copy));
}

/// A fork's copy that its caller goes on in is told created before anything tells it changed: its
/// opening, which its fork tells as its creation, is no news of its own.
#[tokio::test(start_paused = true)]
async fn a_fork_s_copy_opened_for_its_caller_is_told_created_before_it_is_told_changed() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    let copy = within(
        runtime
            .catalog()
            .fork_and_open(id, Fork::default(), OpenOptions::default()),
    )
    .await
    .expect("forked")
    .expect("the copy opened")
    .id()
    .expect("the copy's row");
    let mut told = Vec::new();
    while let Some(Some(published)) = process.next().now_or_never() {
        match &*published.event {
            ProcessEvent::SessionCreated(record) if record.id() == Some(copy) => {
                told.push("created");
            }
            ProcessEvent::Session(record) if record.id() == Some(copy) => told.push("changed"),
            ProcessEvent::Resident {
                id, created: false, ..
            } if *id == copy => told.push("changed"),
            _ => {}
        }
    }
    assert_eq!(told.first(), Some(&"created"), "{told:?}");
}

/// A fork whose copy cannot be opened, here because the row it copies names a profile the
/// configuration lost, is answered with the opening's refusal, and the copy is taken back: no row
/// of it is left and it is told created to nobody, whether the source is resident here or dormant,
/// and the source is as it was.
#[tokio::test(start_paused = true)]
async fn a_fork_whose_copy_cannot_be_opened_leaves_no_copy_and_tells_none() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    for resident in [true, false] {
        if resident {
            within(runtime.session(id).status())
                .await
                .expect("resident");
        }
        lose_its_profile(&store, id).await;
        let mut process = runtime.subscribe(ReadFrom::Now);

        let refused = within(runtime.catalog().fork_and_open(
            id,
            Fork::default(),
            OpenOptions::default(),
        ))
        .await
        .expect("the copy is made");
        assert!(
            matches!(&refused, Err(MekaError::ProfileNotConfigured { name, .. }) if name == "gone"),
            "resident: {resident}: {refused:?}"
        );
        let ids = within(store.all_session_ids())
            .await
            .expect("the sessions read");
        assert_eq!(ids, [id.to_string()], "resident: {resident}");
        while let Some(Some(published)) = process.next().now_or_never() {
            assert!(
                !matches!(
                    &*published.event,
                    ProcessEvent::SessionCreated(_) | ProcessEvent::SessionDeleted { .. }
                ),
                "resident: {resident}: {:?}",
                published.event
            );
        }
        assert_eq!(messages(&store, id).await, 2, "resident: {resident}");
        if resident {
            assert!(
                runtime.lookup(id).is_some(),
                "the source stays resident: it was not let go for the fork"
            );
            let handle = runtime.session(id);
            within(handle.release(Undelivered::Stay))
                .await
                .expect("released");
            within(handle.closed()).await;
        }
    }
}

/// A fork's copy is held from its id's minting to its opening, its lock handed from the fork to
/// the opening and never let go between the two: while the fork is held past its rows, another
/// process cannot take the copy, and an opening of it asked for here waits behind the fork and
/// opens the copy once the fork hands it over. The copy is told created once.
#[tokio::test(start_paused = true)]
async fn a_fork_s_copy_is_held_from_its_rows_to_its_opening() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let handle = runtime.session(id);
    within(handle.status()).await.expect("resident");
    let mut process = runtime.subscribe(ReadFrom::Now);
    let (copied, go_on) = handle.hold_the_next_flight_for_test();

    let forked = runtime
        .catalog()
        .fork_and_open(id, Fork::default(), OpenOptions::default());
    within(copied).await.expect("the copy is made");
    let copy: Uuid = within(store.all_session_ids())
        .await
        .expect("the sessions read")
        .iter()
        .map(|copy| copy.parse().expect("an id"))
        .find(|copy| *copy != id)
        .expect("the copy");
    // Locked as another process would lock it.
    let taken = store.lock_session(copy).err();
    assert!(
        matches!(&taken, Some(MekaError::SessionLocked(locked)) if *locked == copy),
        "another process cannot take the copy: {taken:?}"
    );
    let listed = runtime.session(copy).status();
    go_on.send(()).expect("the fork is held");
    let opened = within(forked)
        .await
        .expect("the copy is made")
        .expect("and opened");

    assert_eq!(opened.id(), Some(copy));
    let status = within(listed)
        .await
        .expect("the opening behind the fork opens the copy");
    assert_eq!(status.record.id(), Some(copy));
    let mut created = 0;
    while let Some(Some(published)) = process.next().now_or_never() {
        if matches!(&*published.event, ProcessEvent::SessionCreated(record) if record.id() == Some(copy))
        {
            created += 1;
        }
    }
    assert_eq!(created, 1);
}

/// A fork's copy whose opening is refused is taken back under the lock the opening leaves, never
/// let go between the two: held before the take-back's write, the copy cannot be taken by another
/// process, and it then goes, told to nobody.
#[tokio::test(start_paused = true)]
async fn a_fork_s_copy_whose_opening_is_refused_is_taken_back_under_its_lock() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let handle = runtime.session(id);
    within(handle.status()).await.expect("resident");
    let mut process = runtime.subscribe(ReadFrom::Now);
    let (copied, go_on) = handle.hold_the_next_flight_for_test();

    let forked = runtime
        .catalog()
        .fork_and_open(id, Fork::default(), OpenOptions {
            profile: Some("absent".to_string()),
            ..OpenOptions::default()
        });
    within(copied).await.expect("the copy is made");
    let copy: Uuid = within(store.all_session_ids())
        .await
        .expect("the sessions read")
        .iter()
        .map(|copy| copy.parse().expect("an id"))
        .find(|copy| *copy != id)
        .expect("the copy");
    let (taking_back, take_back) = runtime.catalog().hold_dormant_edit_for_test(copy);
    go_on.send(()).expect("the fork is held");
    within(taking_back)
        .await
        .expect("the take-back reaches its write");
    // Locked as another process would lock it.
    let taken = store.lock_session(copy).err();
    assert!(
        matches!(&taken, Some(MekaError::SessionLocked(locked)) if *locked == copy),
        "another process cannot take the copy: {taken:?}"
    );
    take_back.send(()).expect("the take-back is held");
    let refused = within(forked).await.expect("the copy is made");

    assert!(
        matches!(&refused, Err(MekaError::ProfileNotConfigured { name, .. }) if name == "absent"),
        "{refused:?}"
    );
    let ids = within(store.all_session_ids())
        .await
        .expect("the sessions read");
    assert_eq!(ids, [id.to_string()], "the copy is taken back");
    while let Some(Some(published)) = process.next().now_or_never() {
        assert!(
            !matches!(&*published.event, ProcessEvent::SessionCreated(_)),
            "{:?}",
            published.event
        );
    }
}

/// The change of a dormant session that its caller goes on in is told once the session is open
/// here, as a fork's copy is; a change refused opens nothing.
#[tokio::test(start_paused = true)]
async fn a_dormant_session_s_change_opened_for_its_caller_is_told_when_it_is_open() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let catalog = runtime.catalog();
    let mut process = runtime.subscribe(ReadFrom::Now);

    let refused = within(catalog.set_all_and_open(
        id,
        vec![SettingChange::Level(Permission::Unrestricted)],
        OpenOptions::default(),
    ))
    .await;
    assert!(
        matches!(refused, Err(MekaError::DisabledLevel { .. })),
        "{refused:?}"
    );
    assert_eq!(
        runtime.registered_for_test(),
        0,
        "a refused change opens nothing"
    );

    let changed = catalog.set_all_and_open(
        id,
        vec![SettingChange::Level(Permission::Workspace)],
        OpenOptions::default(),
    );
    loop {
        let published = within(process.next()).await.expect("the process's events");
        if matches!(&*published.event, ProcessEvent::Session(record) if record.id() == Some(id)) {
            break;
        }
    }
    let opened_when_told = runtime.lookup(id).map(|(_, live)| live.settings.is_some());
    assert_eq!(
        opened_when_told,
        Some(true),
        "told changed before it was open"
    );
    let (record, opened) = within(changed).await.expect("changed");
    assert_eq!(record.settings.level, Permission::Workspace);
    opened.expect("the session opened");
}

// What a process made for a command asks of the catalog.

/// An archive of one session on `profile`, with nothing said in it.
fn an_archive_on(profile: &str) -> meka_store::export::SessionExport {
    let archive = serde_json::json!({
        "format_version": meka_store::export::SESSION_EXPORT_FORMAT_VERSION_FOR_TEST,
        "meka_version": "0.0.0",
        "exported_at": "2020-01-01T00:00:00Z",
        "root_session_id": "11111111-1111-4111-8111-111111111111",
        "sessions": [{
            "id": "11111111-1111-4111-8111-111111111111",
            "parent_id": null,
            "created_at": "2020-01-01T00:00:00Z",
            "updated_at": "2020-01-01T00:00:00Z",
            "working_directory": null,
            "permission": null,
            "approvals": false,
            "capabilities_json": null,
            "additional_workspace_directories": [],
            "subagent_spec_json": null,
            "profile": profile,
            "stats": meka_base::stats::SessionStatsSnapshot::default(),
            "turns": [],
            "events": [],
            "scratchpad_entries": {},
        }],
        "blobs": [],
    });
    meka_store::export::parse_session_export(archive.to_string().as_bytes()).expect("an archive")
}

/// Every session `store` lists, the sub-agents' with them.
async fn every_session(store: &meka_store::Store) -> Vec<SessionSummary> {
    store
        .list_sessions(0, None, &SessionFilter {
            include_children: true,
            ..Default::default()
        })
        .await
        .expect("listed")
        .0
}

/// A `config.toml` that does not parse leaves nothing to check an archive's profile against.
/// The import is refused before anything is written and names the parse error, rather than
/// writing the archive's profile name unchecked over a warning.
#[tokio::test(start_paused = true)]
async fn an_import_over_a_config_that_does_not_parse_is_refused_before_anything_is_written() {
    let install = Install::configured("bogus = 1\n");
    let store = install.store_again().await;
    let runtime = install.commands_runtime(&store, meka_base::config::CliOverrides::default());

    let result = within(
        runtime
            .catalog()
            .import(an_archive_on("work"), ImportBinding::default()),
    )
    .await;

    let error = match result {
        Ok(_) => panic!("an unreadable config must refuse the import"),
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("failed to parse") && error.contains("bogus"),
        "the parse error is the answer: {error}"
    );
    let sessions = every_session(&store).await;
    assert!(
        sessions.is_empty(),
        "a refused import writes nothing: {sessions:?}"
    );
}

/// `--permission` naming a level `[permissions].enabled` leaves out binds no import to anything:
/// resolving records it as the settings' error and leaves `none` standing in for it, which the
/// import is refused over rather than binding its sessions to.
#[tokio::test(start_paused = true)]
async fn an_import_under_a_level_the_settings_refused_is_refused_and_writes_nothing() {
    let install = Install::new();
    let store = install.store_again().await;
    let runtime = install.commands_runtime(&store, meka_base::config::CliOverrides {
        permission: Some(Permission::Unrestricted),
        ..Default::default()
    });

    let refused = within(
        runtime
            .catalog()
            .import(an_archive_on("test-profile"), ImportBinding::default()),
    )
    .await
    .map(|imported| imported.root);

    assert!(
        matches!(&refused, Err(MekaError::Config(said)) if said.contains("`--permission`")),
        "{refused:?}"
    );
    let sessions = every_session(&store).await;
    assert!(sessions.is_empty(), "nothing written: {sessions:?}");
}

/// How many segments the session search index holds, which a merge makes one.
async fn index_segments(store: &meka_store::Store) -> i64 {
    // The store's one connection, lent to a test.
    store
        .call_for_test(|connection| -> rusqlite::Result<i64> {
            connection.query_row(
                "SELECT count(DISTINCT segid) FROM messages_fts_idx",
                [],
                |row| row.get(0),
            )
        })
        .await
}

/// A session of `store`'s whose words are in the search index.
async fn with_words(store: &meka_store::Store, words: &str) -> Uuid {
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    store
        .save_event_marking_inbox(
            id,
            &LogEvent::Append(meka_base::conversation::Message::user(words)),
            &[],
            None,
        )
        .await
        .expect("its words");
    id
}

/// A deletion of several sessions answers each in its place, in the order named: one another
/// process holds is refused and stops nothing after it. The search index is merged once, after,
/// and only when something went.
#[tokio::test(start_paused = true)]
async fn a_deletion_of_several_answers_each_in_its_place_and_merges_the_index_once_any_went() {
    let install = Install::new();
    let store = install.store_again().await;
    let runtime = install.commands_runtime(&store, meka_base::config::CliOverrides::default());
    let held = with_words(&store, "herons at the lake").await;
    let after = with_words(&store, "cranes at the river").await;
    let unknown = Uuid::new_v4();
    let _lock = store.lock_session(held).expect("another process holds it");
    let unmerged = index_segments(&store).await;
    assert!(
        unmerged > 1,
        "each write is a segment of its own: {unmerged}"
    );

    let refused = within(runtime.catalog().delete_each(vec![held]))
        .await
        .expect("answered");
    assert!(
        matches!(refused.outcomes.as_slice(), [Err(MekaError::SessionLocked(locked))] if *locked == held),
        "{refused:?}"
    );
    assert!(refused.merged.is_ok());
    assert_eq!(
        index_segments(&store).await,
        unmerged,
        "nothing went, so nothing was merged"
    );

    let deletions = within(runtime.catalog().delete_each(vec![held, unknown, after]))
        .await
        .expect("answered");
    match deletions.outcomes.as_slice() {
        [
            Err(MekaError::SessionLocked(locked)),
            Err(MekaError::SessionNotFound(missing)),
            Ok(()),
        ] => {
            assert_eq!((*locked, *missing), (held, unknown));
        }
        other => panic!("each answered in its place: {other:?}"),
    }
    assert!(deletions.merged.is_ok());
    assert!(store.session_exists(held).await.expect("reads"), "kept");
    assert!(
        !store.session_exists(after).await.expect("reads"),
        "deleted"
    );
    assert_eq!(index_segments(&store).await, 1, "merged once one went");
}

/// The sweeps answer how many sessions went and how many they left for being held: by age, the
/// ones no turn touched within the window; every one, otherwise.
#[tokio::test(start_paused = true)]
async fn the_sweeps_answer_what_went_and_what_they_left_for_being_held() {
    let install = Install::new();
    let store = install.store_again().await;
    let runtime = install.commands_runtime(&store, meka_base::config::CliOverrides::default());
    let catalog = runtime.catalog();
    let long_ago = (store.clock().now() - chrono::TimeDelta::days(100)).to_rfc3339();
    let old = with_words(&store, "old").await;
    let recent = with_words(&store, "recent").await;
    let held = with_words(&store, "held").await;
    for id in [old, held] {
        store
            .set_session_updated_at_for_test(id, &long_ago)
            .await
            .expect("aged");
    }
    let _lock = store.lock_session(held).expect("another process holds it");

    let swept = within(catalog.delete_unused_for(Duration::from_secs(30 * 86_400)))
        .await
        .expect("swept");
    assert_eq!((swept.deleted, swept.attached_elsewhere), (1, 1));
    assert!(!store.session_exists(old).await.expect("reads"));
    assert!(store.session_exists(recent).await.expect("reads"));

    let swept = within(catalog.delete_all()).await.expect("swept");
    assert_eq!((swept.deleted, swept.attached_elsewhere), (1, 1));
    assert!(!store.session_exists(recent).await.expect("reads"));
    assert!(store.session_exists(held).await.expect("reads"));
}

/// The ids a typed prefix resolves among are every session's, a sub-agent's with them.
#[tokio::test(start_paused = true)]
async fn the_ids_are_every_session_s_the_sub_agents_with_them() {
    let install = Install::new();
    let store = install.store_again().await;
    let runtime = install.commands_runtime(&store, meka_base::config::CliOverrides::default());
    let root = with_words(&store, "root").await;
    let child = child_of(&install, &store, root).await;

    let mut ids = within(runtime.catalog().ids()).await.expect("the ids");
    ids.sort();
    let mut expected = vec![root.to_string(), child.to_string()];
    expected.sort();
    assert_eq!(ids, expected);
}

/// A transcript is read while the session stands still: refused while its turn runs, and read
/// once the turn has ended, with what the turn said.
#[tokio::test(start_paused = true)]
async fn a_transcript_while_a_turn_runs_is_refused_and_one_after_it_reads_its_rows() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let gate = CancellationToken::new();
    let id = with_turns(&install, &runtime, &scripts, &[], vec![holding(&gate)]).await;
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says("hold"))).await.expect("admitted");
    next_start(&mut events).await;

    let refused = within(runtime.catalog().transcript(id)).await.map(|_| ());
    assert!(
        matches!(refused, Err(MekaError::TurnInFlight { .. })),
        "{refused:?}"
    );
    gate.cancel();
    next_end(&mut events).await;

    let transcript = within(runtime.catalog().transcript(id))
        .await
        .expect("read once the turn ended");
    let history = store.load_history(id).await.expect("the history");
    assert!(!history.is_empty());
    assert_eq!(transcript.history.len(), history.len());
}

/// A transcript of a session another process holds is refused as locked.
#[tokio::test(start_paused = true)]
async fn a_transcript_of_a_session_another_process_holds_is_refused_as_locked() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = with_turns(&install, &runtime, &scripts, &["one"], vec![]).await;
    let holder = install.runtime(&scripts).await;
    within(holder.session(id).status()).await.expect("held");

    let refused = within(runtime.catalog().transcript(id)).await.map(|_| ());
    assert!(
        matches!(&refused, Err(MekaError::SessionLocked(locked)) if *locked == id),
        "{refused:?}"
    );
}

/// The bearer-token fingerprint session `id`'s row records, read off the row: no reader of the
/// store hands it back.
async fn token_of(store: &meka_store::Store, id: Uuid) -> Option<String> {
    let id = id.to_string();
    store
        .call_for_test(move |connection| {
            connection.query_row("SELECT token_id FROM sessions WHERE id = ?1", [id], |row| {
                row.get(0)
            })
        })
        .await
}

/// A label set while an opening of the session here is in flight, which another process's lock
/// then refuses, is written all the same: a label needs no lock, and an edit the opening never
/// served is made on the rows.
#[tokio::test(start_paused = true)]
async fn a_label_routed_into_an_opening_that_is_refused_is_still_written() {
    let install = Install::new();
    let scripts = Scripts::new();
    let holder = install.runtime(&scripts).await;
    let id = stored(&install, &holder).await;
    within(holder.session(id).status()).await.expect("held");
    let other = install.runtime(&scripts).await;
    let store = other.store_for_test();

    // An opening here, as a turn or a feed asks for one, which the holder's lock refuses.
    let opening = other.session(id);
    let titled = other
        .catalog()
        .set(id, SettingChange::Title(Some("Named".to_string())));
    let refused = within(opening.status()).await;
    assert!(
        matches!(&refused, Err(MekaError::SessionLocked(locked)) if *locked == id),
        "{refused:?}"
    );
    within(titled).await.expect("the label is written");
    assert_eq!(row(&store, id).await.title, "Named");
}

/// A delete of a stored session routed into an opening that fails deletes the session: the
/// opening's refusal is no answer to an edit it never served.
#[tokio::test(start_paused = true)]
async fn a_delete_routed_into_an_opening_that_fails_still_deletes() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    lose_its_profile(&store, id).await;

    let opening = runtime.session(id);
    let deleted = runtime.catalog().delete(id);
    let refused = within(opening.status()).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotConfigured { .. })),
        "{refused:?}"
    );
    within(deleted).await.expect("deleted");
    assert!(!store.session_exists(id).await.expect("reads"), "deleted");
}

/// A change of profile routed into an opening that the session's lost profile refuses moves the
/// row onto the profile named, so the session opens on it after.
#[tokio::test(start_paused = true)]
async fn a_profile_change_routed_into_an_opening_its_lost_profile_refuses_repairs_the_row() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    lose_its_profile(&store, id).await;

    let opening = runtime.session(id);
    let repaired = runtime
        .catalog()
        .set(id, SettingChange::Profile("other-profile".to_string()));
    let refused = within(opening.status()).await;
    assert!(
        matches!(&refused, Err(MekaError::ProfileNotConfigured { .. })),
        "{refused:?}"
    );
    within(repaired).await.expect("moved");
    assert_eq!(row(&store, id).await.profile, "other-profile");
    within(runtime.session(id).status())
        .await
        .expect("opens on the profile it was moved to");
}
