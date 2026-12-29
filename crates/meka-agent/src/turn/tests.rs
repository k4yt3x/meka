use meka_base::{
    conversation::{InboxClass, ToolResultContent},
    inbox::InboxState,
};
use meka_provider::mock::text_round;
use meka_store::inbox::NewInboxItem;
use meka_tools::subagent::testing::binding_on;

use super::*;
use crate::{
    testing::{
        AwaitFinished, EnqueueWhileRunning, GatedFixture, SlowFixture, a_stalled_answer,
        agent_for_test, agent_that_compacts_for_test, agent_with_registry_for_test,
        agent_with_session, agent_with_session_over, answer_round, background_round,
        build_test_agent, call, checklist_call_round, complete_round, enqueue_later,
        register_checklist_tools, tool_round,
    },
    tests::{
        REJECTION, alternating_turns, image_source, send_file_registry,
        send_file_registry_without_a_loader,
    },
};

/// A schedule's fire, due at `due_at` and fired half an hour later, standing for three
/// occurrences and with what its gate printed.
fn late_fire(due_at: chrono::DateTime<chrono::Utc>) -> meka_base::inbox::Fire {
    meka_base::inbox::Fire {
        schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
        gate_output: Some("state: failed".to_string()),
        occurrences: 3,
        due_at,
        fired_at: due_at + chrono::Duration::minutes(30),
    }
}

/// A pending item of `origin` with `body`, as a read of the inbox hands one over.
fn pending_item(origin: meka_base::inbox::InboxOrigin, body: &str) -> meka_base::inbox::InboxItem {
    meka_base::inbox::InboxItem {
        id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        class: InboxClass::Steer,
        origin,
        body: body.to_string(),
        created_at: chrono::Utc::now(),
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    }
}

/// A tool that queues a schedule's fire for its own session while it runs, as a sweep would,
/// and keeps the item's id.
struct FireWhileRunning {
    store: Store,
    planted: std::sync::Mutex<Option<Uuid>>,
}

#[async_trait::async_trait]
impl meka_tools::Tool for FireWhileRunning {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "fire_while_running".to_string(),
            description: "test".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        let session_id = context.session_id.expect("a tool runs inside a session");
        let id = self
            .store
            .schedule_store()
            .queue_fire_for_test(
                session_id,
                "Check the deploy and report.",
                late_fire(chrono::Utc::now()),
            )
            .await?
            .item_id;
        *self.planted.lock().expect("the slot") = Some(id);
        Ok(meka_tools::ToolOutput::text("ran".to_string(), false))
    }
}

/// One tool round calling `enqueue_while_running`, then a text reply.
fn a_tool_round_then_done() -> Vec<Vec<MockEvent>> {
    vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-0".to_string(),
                name: "enqueue_while_running".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::ToolUse,
            },
        ],
        text_round("done"),
    ]
}

async fn agent_that_enqueues_while_running(
    rounds: Vec<Vec<MockEvent>>,
    class: InboxClass,
    body: &'static str,
) -> (Agent, Arc<MockProvider>, Store) {
    let provider = Arc::new(MockProvider::from_rounds(rounds));
    let store = Store::for_test().await;
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(EnqueueWhileRunning {
        store: store.clone(),
        class,
        body,
    })]);
    let agent = build_test_agent(Arc::clone(&provider) as Arc<dyn Provider>, registry, &store);
    (agent, provider, store)
}

/// The text the model reads in `message` beyond its context and its results, block by block:
/// the words as typed, an inbox item and a report as rendered.
fn text_blocks(message: &Message) -> Vec<&str> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. }
            | ContentBlock::Inbox { text, .. }
            | ContentBlock::Scheduled { text, .. }
            | ContentBlock::BackgroundReport { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_steer_lands_after_the_rounds_tool_results_and_is_delivered_on_the_next_accepted_request()
{
    let (agent, provider, store) = agent_that_enqueues_while_running(
        a_tool_round_then_done(),
        InboxClass::Steer,
        "also, what is 17*3?",
    )
    .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let requests = provider.streams();
    assert_eq!(requests.len(), 2, "the tool round and the request after it");
    let boundary = requests[1]
        .messages
        .last()
        .expect("the second request ends on the round's results");
    assert!(
        matches!(
            boundary.content.first(),
            Some(ContentBlock::ToolResult { .. })
        ),
        "the results lead the message: {boundary:?}"
    );
    let injected = text_blocks(boundary);
    assert_eq!(injected.len(), 1, "one item, one block: {boundary:?}");
    assert!(
        injected[0].starts_with("[Message from test, arrived ")
            && injected[0].contains("while you were working]\nalso, what is 17*3?"),
        "the header says who and when: {}",
        injected[0]
    );

    let session_id = agent.session_id().expect("the turn created a session");
    let items = store
        .inbox_store()
        .list_open(session_id)
        .await
        .expect("list");
    assert!(items.is_empty(), "delivered items are no longer open");
    // The round is on disk with the text in it, so a resume replays what the model saw.
    let stored = store.load_events(session_id).await.expect("load events");
    let persisted = stored
        .iter()
        .filter_map(|event| match event {
            meka_base::conversation::Event::Append(message) => Some(message),
            _ => None,
        })
        .find(|message| {
            matches!(
                message.content.first(),
                Some(ContentBlock::ToolResult { .. })
            )
        })
        .expect("the tool round was persisted");
    assert_eq!(text_blocks(persisted).len(), 1);
}

/// A fire queued while a tool runs is read behind the round's results as its schedule's
/// block, marked as in the conversation by the round's own save, announced where it landed
/// with its lateness, and reported read once the provider accepts the request carrying it.
#[tokio::test]
async fn a_fire_lands_after_the_rounds_tool_results_and_is_delivered_on_the_next_accepted_request()
{
    let provider = Arc::new(MockProvider::from_rounds(vec![
        tool_round(vec![call(
            "call-0",
            "fire_while_running",
            serde_json::json!({}),
        )]),
        text_round("done"),
    ]));
    let store = Store::for_test().await;
    let tool = Arc::new(FireWhileRunning {
        store: store.clone(),
        planted: std::sync::Mutex::new(None),
    });
    let registry =
        meka_tools::ToolRegistry::for_test(vec![Arc::clone(&tool) as Arc<dyn meka_tools::Tool>]);
    let mut agent = build_test_agent(Arc::clone(&provider) as Arc<dyn Provider>, registry, &store);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let fire_id = tool
        .planted
        .lock()
        .expect("the slot")
        .expect("the tool ran");

    let requests = provider.streams();
    assert_eq!(requests.len(), 2, "the tool round and the request after it");
    let boundary = requests[1].messages.last().expect("the round's results");
    assert!(
        matches!(
            boundary.content.first(),
            Some(ContentBlock::ToolResult { .. })
        ),
        "the results lead the message: {boundary:?}"
    );
    let fired = |message: &Message| -> Vec<(String, String, String)> {
        message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Scheduled {
                    schedule_id,
                    prompt,
                    text,
                } => Some((schedule_id.clone(), prompt.clone(), text.clone())),
                _ => None,
            })
            .collect()
    };
    let read = fired(boundary);
    assert!(
        matches!(
            read.as_slice(),
            [(schedule_id, prompt, text)]
                if schedule_id == "1a2b3c4d-0000-4000-8000-000000000000"
                    && prompt == "Check the deploy and report."
                    && text.starts_with("[Schedule 1a2b3c4d fired ")
                    && text.contains(
                        " while you were working]\n[Late by 30m; this fire replaces 3 \
                             missed occurrence(s)]\n\nCheck the deploy and report."
                    )
        ),
        "{boundary:?}"
    );

    let session_id = agent.session_id().expect("the turn created a session");
    let stored = store.load_events(session_id).await.expect("load events");
    let persisted = stored
        .iter()
        .filter_map(|event| match event {
            meka_base::conversation::Event::Append(message) => Some(message),
            _ => None,
        })
        .find(|message| {
            matches!(
                message.content.first(),
                Some(ContentBlock::ToolResult { .. })
            )
        })
        .expect("the tool round was persisted");
    assert_eq!(fired(persisted), read, "the round on disk holds the fire");
    assert_eq!(
        store
            .inbox_store()
            .get(fire_id)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Delivered
    );

    let events = recorder.events();
    let appended = events
        .iter()
        .position(|event| {
            matches!(
                event,
                EngineEvent::InboxAppended { blocks, late }
                    if matches!(blocks.as_slice(), [ContentBlock::Scheduled { .. }])
                        && late.as_slice() == [meka_base::ports::LateFire {
                            block: 0,
                            lateness: meka_base::ports::FireLateness {
                                late_by: chrono::Duration::minutes(30),
                                coalesced: 2,
                            },
                        }]
            )
        })
        .unwrap_or_else(|| panic!("the fire is announced where it landed: {events:?}"));
    let delivered = events
        .iter()
        .position(|event| {
            matches!(event, EngineEvent::InboxDelivered { item_ids } if item_ids == &[fire_id])
        })
        .unwrap_or_else(|| panic!("the fire is reported read: {events:?}"));
    assert!(appended < delivered, "{events:?}");
}

/// A fire waiting when a driver opens a turn on it rides the opening as its schedule's block,
/// announced with its lateness, and the turn is the schedule's: its row says so, and so does
/// the origin its requests report.
#[tokio::test]
async fn a_turn_opened_on_a_fire_reads_it_in_its_opening_as_the_schedule_s() {
    let (agent, provider, store, session_id, recorder) =
        agent_with_session(vec![text_round("on it")]).await;
    let inbox = store.inbox_store();
    let fire_id = store
        .schedule_store()
        .queue_fire_for_test(
            session_id,
            "Check the deploy and report.",
            late_fire(chrono::Utc::now()),
        )
        .await
        .expect("queue")
        .item_id;
    let waiting = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(waiting).expect("items"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let request = provider.streams().into_iter().next().expect("one request");
    let opening = request.messages.last().expect("the opening");
    assert!(
        matches!(
            opening.content.as_slice(),
            [
                ContentBlock::TurnContext { .. },
                ContentBlock::Scheduled { schedule_id, text, .. },
            ] if schedule_id == "1a2b3c4d-0000-4000-8000-000000000000"
                && text.starts_with("[Schedule 1a2b3c4d fired ")
                && !text.contains("while you were working")
                && text.contains("]\n[Late by 30m; this fire replaces 3 missed occurrence(s)]")
        ),
        "{opening:?}"
    );
    assert_eq!(
        request.turn_origin,
        Some(meka_base::turn::TurnSource::Schedule)
    );
    let turns = store
        .turn_store()
        .load_turns_for_test(session_id)
        .await
        .expect("turns");
    assert_eq!(turns.iter().map(|turn| turn.source).collect::<Vec<_>>(), [
        meka_base::turn::TurnSource::Schedule
    ]);
    assert_eq!(
        inbox.get(fire_id).await.expect("get").expect("row").state(),
        InboxState::Delivered
    );
    let events = recorder.events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            EngineEvent::MessageAppended { late, .. }
                if late.iter().map(|fire| fire.block).collect::<Vec<_>>() == [1]
        )),
        "{events:?}"
    );
}

/// A turn opened on fires alone is the schedule's; one opened on a fire and a message
/// somebody sent is a peer's, as one opened on messages alone is.
#[tokio::test]
async fn a_turn_opened_on_a_fire_and_a_message_is_a_peer_s() {
    let store = Store::for_test().await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    let inbox = store.inbox_store();
    store
        .schedule_store()
        .queue_fire_for_test(
            session_id,
            "Check the deploy and report.",
            late_fire(chrono::Utc::now()),
        )
        .await
        .expect("queue");
    inbox
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Steer,
                Some("test".to_string()),
                "and this",
            )
            .expect("item"),
        )
        .await
        .expect("enqueue");
    let waiting = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    let fires: Vec<_> = waiting
        .iter()
        .filter(|item| matches!(item.origin, meka_base::inbox::InboxOrigin::Fire(_)))
        .cloned()
        .collect();
    assert_eq!(fires.len(), 1);
    assert_eq!(
        crate::TurnInput::inbox(fires).expect("items").origin,
        meka_base::turn::TurnSource::Schedule
    );
    assert_eq!(
        crate::TurnInput::inbox(waiting).expect("items").origin,
        meka_base::turn::TurnSource::Inbox
    );
}

/// A driver's turn opens on the items the driver took and no other: its origin, and the ids
/// its host announced it with, were decided from that read. A fire that arrives between the
/// read and the opening is read at the turn's next pause, as one that came while the turn
/// worked, and a followup waits for the turn's end.
#[tokio::test]
async fn a_driver_s_turn_opens_on_the_items_it_was_handed_and_no_later_arrival() {
    let (agent, provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("the first"), text_round("and the second")]).await;
    let inbox = store.inbox_store();
    let first = store
        .schedule_store()
        .queue_fire_for_test(session_id, "First.", late_fire(chrono::Utc::now()))
        .await
        .expect("queue")
        .item_id;
    let handed_in = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    let second = store
        .schedule_store()
        .queue_fire_for_test(session_id, "Second.", meka_base::inbox::Fire {
            schedule_id: "2b3c4d5e-0000-4000-8000-000000000000".to_string(),
            ..late_fire(chrono::Utc::now())
        })
        .await
        .expect("queue")
        .item_id;
    let followup = inbox
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Followup,
                Some("test".to_string()),
                "and this",
            )
            .expect("item"),
        )
        .await
        .expect("enqueue")
        .id;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(handed_in).expect("items"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let requests = provider.streams();
    assert_eq!(requests.len(), 2, "the turn goes on to answer the arrival");
    let opening = requests[0].messages.last().expect("the opening");
    assert!(
        matches!(
            opening.content.as_slice(),
            [
                ContentBlock::TurnContext { .. },
                ContentBlock::Scheduled { schedule_id, .. },
            ] if schedule_id == "1a2b3c4d-0000-4000-8000-000000000000"
        ),
        "the opening holds the fire the driver took and nothing else: {opening:?}"
    );
    let behind = requests[1]
        .messages
        .last()
        .expect("the message behind the reply");
    assert!(
        behind.content.iter().any(|block| matches!(
            block,
            ContentBlock::Scheduled { schedule_id, text, .. }
                if schedule_id == "2b3c4d5e-0000-4000-8000-000000000000"
                    && text.contains("while you were working")
        )),
        "{behind:?}"
    );
    let turns = store
        .turn_store()
        .load_turns_for_test(session_id)
        .await
        .expect("turns");
    assert_eq!(turns.iter().map(|turn| turn.source).collect::<Vec<_>>(), [
        meka_base::turn::TurnSource::Schedule
    ]);
    let state = |id| {
        let inbox = inbox.clone();
        async move { inbox.get(id).await.expect("get").expect("row").state() }
    };
    assert_eq!(
        (
            state(first).await,
            state(second).await,
            state(followup).await
        ),
        (
            InboxState::Delivered,
            InboxState::Delivered,
            InboxState::Pending
        )
    );
}

/// A fire handed to a turn, and joined by an occurrence before the turn opens, is still what
/// the turn opens on: its schedule's waiting fire as it is by then, under the id it has by
/// then, which the driver that handed it in is told.
#[tokio::test]
async fn a_fire_joined_before_its_turn_opens_is_opened_on_as_it_is_by_then() {
    let (agent, provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("on it")]).await;
    let inbox = store.inbox_store();
    let first = store
        .schedule_store()
        .queue_fire_for_test(session_id, "Check.", late_fire(chrono::Utc::now()))
        .await
        .expect("queue")
        .item_id;
    let handed_in = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    let joined = store
        .schedule_store()
        .queue_fire_for_test(session_id, "Check.", late_fire(chrono::Utc::now()))
        .await
        .expect("queue");
    assert_eq!(
        joined.replaces,
        Some(first),
        "the occurrence joined the fire"
    );
    let opened_on = crate::InboxTaken::default();
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(handed_in)
                .expect("items")
                .telling(opened_on.clone()),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    assert_eq!(opened_on.ids(), [joined.item_id]);
    let request = provider.streams().into_iter().next().expect("one request");
    let opening = request.messages.last().expect("the opening");
    assert!(
        matches!(
            opening.content.as_slice(),
            [
                ContentBlock::TurnContext { .. },
                ContentBlock::Scheduled { text, .. },
            ] if text.contains("this fire replaces 6 missed occurrence(s)")
        ),
        "{opening:?}"
    );
    assert_eq!(
        inbox
            .get(joined.item_id)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Delivered
    );
}

/// A fire queued after the one a turn was handed was withdrawn is another fire: the turn was
/// announced with the first one's id, and nothing ties the second to it. The turn opens on
/// nothing, and the second fire waits for a turn opened on it.
#[tokio::test]
async fn a_fire_queued_after_the_one_handed_in_was_withdrawn_is_another_fire() {
    let (agent, provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("never asked")]).await;
    let inbox = store.inbox_store();
    let first = store
        .schedule_store()
        .queue_fire_for_test(session_id, "Check.", late_fire(chrono::Utc::now()))
        .await
        .expect("queue")
        .item_id;
    let handed_in = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    inbox.withdraw(first, None, None).await.expect("withdraw");
    let fresh = store
        .schedule_store()
        .queue_fire_for_test(session_id, "Check.", late_fire(chrono::Utc::now()))
        .await
        .expect("queue");
    assert_eq!(
        fresh.replaces, None,
        "precondition: a fire of its own, not a join"
    );
    let opened_on = crate::InboxTaken::default();
    let mut messages = Conversation::new();
    let error = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(handed_in)
                .expect("items")
                .telling(opened_on.clone()),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("what the turn was opened on is gone");
    assert!(matches!(error, MekaError::EmptyPrompt), "{error:?}");
    assert!(opened_on.ids().is_empty());
    assert!(provider.streams().is_empty(), "nothing was asked");
    assert_eq!(
        inbox
            .get(fresh.item_id)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Pending,
        "the later fire waits for a turn of its own"
    );
}

/// A turn that compacted on its way in and then found everything it was opened on taken back
/// failed at nothing. Its row says what its driver says of it, a turn somebody stopped.
#[tokio::test]
async fn an_opening_emptied_behind_a_compaction_is_recorded_as_a_stopped_turn() {
    let (mut agent, provider, store, session_id, _recorder) = agent_with_session(vec![
        text_round("the first answer"),
        text_round("a summary"),
    ])
    .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("the first question".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the first turn runs");
    // Any turn that has ended is past this window, so the next one compacts before it opens.
    agent.options.turn_retention = Some(std::time::Duration::from_nanos(1));
    let inbox = store.inbox_store();
    let item = inbox
        .enqueue(
            NewInboxItem::from_parts(session_id, InboxClass::Steer, None, "taken back")
                .expect("item"),
        )
        .await
        .expect("enqueue")
        .id;
    let handed_in = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    inbox.withdraw(item, None, None).await.expect("withdraw");

    let error = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(handed_in).expect("items"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("there is nothing to open on");
    assert!(matches!(error, MekaError::EmptyPrompt), "{error:?}");
    assert_eq!(
        provider.completions().len(),
        1,
        "precondition: the compaction ran on the way in"
    );
    let turns = store
        .turn_store()
        .load_turns_for_test(session_id)
        .await
        .expect("turns");
    let last = turns.last().expect("the emptied turn's row");
    assert_eq!(
        (last.status, last.reason, last.error.is_some()),
        (
            Some(meka_base::turn::TurnStatus::Canceled),
            Some(CancelReason::Client),
            false
        ),
        "{last:?}"
    );
}

#[tokio::test]
async fn a_followup_is_never_injected_mid_turn() {
    let (agent, provider, store) = agent_that_enqueues_while_running(
        a_tool_round_then_done(),
        InboxClass::Followup,
        "when you are done, also do this",
    )
    .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let requests = provider.streams();
    let boundary = requests[1].messages.last().expect("the round's results");
    assert!(
        text_blocks(boundary).is_empty(),
        "a followup waits for the turn to end: {boundary:?}"
    );
    let session_id = agent.session_id().expect("a session");
    let items = store
        .inbox_store()
        .list_open(session_id)
        .await
        .expect("list");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].state(), InboxState::Pending);
}

#[tokio::test]
async fn items_ride_a_typed_prompt_after_its_words_and_open_the_turn_alone_when_there_are_none() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("first"),
        text_round("second"),
    ]));
    let (agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let inbox = store.inbox_store();
    let steer = NewInboxItem::from_parts(
        session_id,
        InboxClass::Steer,
        Some("test".to_string()),
        "a steer",
    )
    .expect("item");
    let followup = NewInboxItem::from_parts(
        session_id,
        InboxClass::Followup,
        Some("test".to_string()),
        "a followup",
    )
    .expect("item");
    inbox.enqueue(steer).await.expect("enqueue");
    inbox.enqueue(followup).await.expect("enqueue");

    // Nothing handed in: the turn reads the inbox for itself at its opening.
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("typed words".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let opening = provider.streams()[0]
        .messages
        .last()
        .expect("the opening message")
        .clone();
    let blocks = text_blocks(&opening);
    assert_eq!(
        blocks.len(),
        3,
        "words, then one block per item: {opening:?}"
    );
    assert_eq!(blocks[0], "typed words");
    assert!(blocks[1].ends_with("]\na steer") && !blocks[1].contains("while you were working"));
    assert!(blocks[2].ends_with("]\na followup"));
    assert!(
        inbox.list_open(session_id).await.expect("list").is_empty(),
        "the accepted request delivered both"
    );

    // With nothing typed, the items are the whole opening message.
    inbox
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Steer,
                Some("test".to_string()),
                "alone",
            )
            .expect("item"),
        )
        .await
        .expect("enqueue");
    let waiting = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(waiting).expect("items"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let opening = provider.streams()[1]
        .messages
        .last()
        .expect("the opening message")
        .clone();
    let blocks = text_blocks(&opening);
    assert_eq!(blocks.len(), 1, "no words, one item: {opening:?}");
    assert!(blocks[0].ends_with("]\nalone"));
    assert!(matches!(
        crate::TurnInput::inbox(Vec::new()),
        Err(MekaError::EmptyPrompt)
    ));
}

/// The driver opens a turn on items with `Withdraw` retention. When the provider rejects
/// everything, the prompt leaves the conversation and the items are offered again, counted.
#[tokio::test]
async fn an_inbox_turn_that_fails_before_anything_is_appended_resets_its_items() {
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![MockEvent::Fail {
        message: "provider down".to_string(),
    }]]));
    let (agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let inbox = store.inbox_store();
    inbox
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Steer,
                Some("test".to_string()),
                "hello?",
            )
            .expect("item"),
        )
        .await
        .expect("enqueue");
    let waiting = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    let id = waiting[0].id;

    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(waiting)
                .expect("items")
                .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await;
    assert!(outcome.is_err(), "the provider rejected: {outcome:?}");
    assert_eq!(messages.len(), 0, "the prompt was withdrawn");
    let item = inbox.get(id).await.expect("get").expect("row");
    assert_eq!(item.state(), InboxState::Pending);
    // Offered again, not counted: the driver that opened the turn counts the attempt when it
    // defers the items, so a retry is measured where the retrying happens.
    assert_eq!(item.attempts, 0);
    let events = store.load_events(session_id).await.expect("events");
    assert!(
        matches!(
            events.last(),
            Some(meka_base::conversation::Event::Repair {
                replaced_count: 1,
                messages,
            }) if messages.is_empty()
        ),
        "the withdrawal is on disk too, so a resume does not find the prompt: {events:?}"
    );
}

/// The opening is announced once, as the message the conversation holds, after the turn
/// began and before the provider is asked: what a feed reader that did not open the turn is
/// shown above the reply.
#[tokio::test]
async fn a_turn_announces_the_message_it_opens_with() {
    let (agent, _provider, _store, _session, recorder) =
        agent_with_session(vec![text_round("reply")]).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn");
    let events = recorder.events();
    let position = |wanted: fn(&EngineEvent) -> bool| {
        events
            .iter()
            .position(wanted)
            .unwrap_or_else(|| panic!("missing from {events:?}"))
    };
    let started = position(|event| matches!(event, EngineEvent::TurnStarted { .. }));
    let announced = position(|event| matches!(event, EngineEvent::MessageAppended { .. }));
    let replied = position(|event| matches!(event, EngineEvent::AssistantTextDelta(_)));
    assert!(
        started < announced && announced < replied,
        "began at {started}, announced at {announced}, replied at {replied}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EngineEvent::MessageAppended { .. }))
            .count(),
        1
    );
    let EngineEvent::MessageAppended {
        message,
        outcomes,
        late,
    } = &events[announced]
    else {
        unreachable!()
    };
    let opening = messages.as_slice().first().expect("the opening");
    assert_eq!(
        serde_json::to_value(message).expect("json"),
        serde_json::to_value(opening).expect("json"),
        "the announcement is the message the conversation holds"
    );
    assert_eq!(message.text_content(), "hello");
    assert!(outcomes.is_empty() && late.is_empty());
    // The level the opening told the model is announced ahead of it, and is the row's.
    let opened = position(|event| matches!(event, EngineEvent::TurnOpened { .. }));
    assert!(started < opened && opened < announced, "opened at {opened}");
    let EngineEvent::TurnOpened { permission } = &events[opened] else {
        unreachable!()
    };
    assert_eq!(*permission, agent.cells().permission.get());
}

/// A turn stopped as abandoned, as its session stops one nobody is left attached to, stops at the
/// round boundary, and its row records the stop's own reason rather than one of the engine's.
#[tokio::test]
async fn a_turn_stopped_as_abandoned_records_abandoned() {
    let (agent, _provider, store, session, _recorder) =
        agent_with_session(vec![text_round("first"), text_round("second")]).await;
    let mut messages = Conversation::new();
    let cancellation = crate::TurnCancellation::new();
    cancellation.cancel(CancelReason::Abandoned);
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".into(), Vec::new()).expect("a prompt"),
            cancellation.clone(),
        )
        .await;
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "{outcome:?}"
    );
    assert_eq!(cancellation.reason(), Some(CancelReason::Abandoned));
    let turns = store
        .turn_store()
        .load_turns_for_test(session)
        .await
        .expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, Some(meka_base::turn::TurnStatus::Canceled));
    assert_eq!(turns[0].reason, Some(CancelReason::Abandoned));
}

/// A turn's row begins on the store's clock, the one the store ends it by. A store on a clock
/// that follows tokio's paused one from a date years off makes a read of the system's clock
/// show at once.
#[tokio::test(start_paused = true)]
async fn a_turn_s_row_begins_on_the_store_s_clock() {
    let start = chrono::DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
        .expect("a fixed instant")
        .with_timezone(&chrono::Utc);
    let store =
        Store::with_clock_for_test(meka_base::clock::Clock::following_tokio_for_test(start)).await;
    let agent = build_test_agent(
        Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
            text_round("reply"),
        ])),
        meka_tools::ToolRegistry::for_test(Vec::new()),
        &store,
    );
    let session = store
        .create_session(None, "test-profile")
        .await
        .expect("create session");
    agent.cells().session_id.set(session);
    agent
        .run_turn(
            &mut Conversation::new(),
            crate::TurnInput::from_parts("hello".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn answers");
    let turns = store
        .turn_store()
        .load_turns_for_test(session)
        .await
        .expect("turns");
    assert_eq!(turns.len(), 1, "{turns:?}");
    assert_eq!(turns[0].started_at, start.to_rfc3339());
}

/// A stop that comes down from the token a turn was derived from means what that token
/// stands for, and a stop of the turn's own keeps its own reason.
#[test]
fn a_derived_cancellation_means_its_parent_s_reason() {
    let parent = CancellationToken::new();
    let child = crate::TurnCancellation::child_of(&parent, CancelReason::Parent);
    assert_eq!(child.reason(), None, "nothing has stopped it");
    parent.cancel();
    assert_eq!(child.reason(), Some(CancelReason::Parent));

    let parent = CancellationToken::new();
    let own = crate::TurnCancellation::child_of(&parent, CancelReason::Parent);
    own.cancel(CancelReason::Abandoned);
    assert_eq!(own.reason(), Some(CancelReason::Abandoned));
    assert!(!parent.is_cancelled(), "a derived stop does not reach up");
}

/// What the door says about the prompt is what the request reports: a turn opened on a fire
/// is a schedule's, words nobody typed, and a typed prompt is a person's.
#[tokio::test]
async fn a_turns_requests_report_the_origin_its_door_stated() {
    let (agent, provider, store, session, _recorder) =
        agent_with_session(vec![text_round("ok"), text_round("ok")]).await;
    store
        .schedule_store()
        .queue_fire_for_test(session, "news", late_fire(chrono::Utc::now()))
        .await
        .expect("queue");
    let fires = store
        .inbox_store()
        .take_pending(session, &[], chrono::Utc::now())
        .await
        .expect("pending");
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(fires).expect("a fire"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("and now?".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let origins: Vec<_> = provider
        .streams()
        .iter()
        .map(|request| request.turn_origin)
        .collect();
    assert_eq!(origins, vec![
        Some(meka_base::turn::TurnSource::Schedule),
        Some(meka_base::turn::TurnSource::Client),
    ]);
    // The position goes with it: the schedule's turn is the first and no person opened it, the
    // typed one is the second and the first a person opened.
    let positions: Vec<_> = provider
        .streams()
        .iter()
        .map(|request| request.turn_position)
        .collect();
    assert_eq!(positions, vec![
        Some(meka_base::stats::TurnPosition {
            prompt_index: 0,
            turn_index: 1
        }),
        Some(meka_base::stats::TurnPosition {
            prompt_index: 1,
            turn_index: 2
        }),
    ]);
}

/// A turn that never closes still took its number: the turn after a canceled one is the
/// second, and the row learns both numbers when that one closes.
#[tokio::test]
async fn a_turn_canceled_before_its_first_request_still_took_its_number() {
    let (agent, provider, store, session, _recorder) =
        agent_with_session(vec![text_round("ok")]).await;
    let mut messages = Conversation::new();
    let canceled = crate::TurnCancellation::new();
    canceled.cancel(CancelReason::Client);
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".into(), Vec::new()).expect("a prompt"),
            canceled,
        )
        .await
        .expect_err("a canceled turn does not run");
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("again".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the next turn runs");
    let second = Some(meka_base::stats::TurnPosition {
        prompt_index: 2,
        turn_index: 2,
    });
    let positions: Vec<_> = provider
        .streams()
        .iter()
        .map(|request| request.turn_position)
        .collect();
    assert_eq!(positions, vec![second], "the canceled turn was the first");
    let row = store.load_session_stats(session).await.expect("stats");
    assert_eq!(row.turns, 1, "one turn closed");
    assert_eq!(row.turn_position, second);
}

/// Every request of a turn carries the turn's position, the tool round's included, and the
/// row keeps it once the turn closes.
#[tokio::test]
async fn a_turns_position_is_on_every_request_and_on_the_row() {
    // A call to a tool that does not exist: the agent answers it with an error result and
    // comes straight back, which is the second request of the same turn.
    let (agent, provider, store, session, _recorder) = agent_with_session(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-0".to_string(),
                name: "no_such_tool".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::ToolUse,
            },
        ],
        text_round("ok"),
    ])
    .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("read it".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let positions: Vec<_> = provider
        .streams()
        .iter()
        .map(|request| request.turn_position)
        .collect();
    let first = Some(meka_base::stats::TurnPosition {
        prompt_index: 1,
        turn_index: 1,
    });
    assert_eq!(positions, vec![first, first]);
    let row = store.load_session_stats(session).await.expect("stats");
    assert_eq!(row.turn_position, first);
}

/// A sub-agent's requests say which run of its conversation they are of, numbered once as the run
/// opens: one more than the turns its session has on record. Every request of a run says the one
/// number, whatever the run has appended by then: a round's results, and a steer that lands as a
/// reply ends, which reads as a turn's opening in the conversation and is none on record, so the
/// run after is the next. A session of its own says none: its turns have a position.
#[tokio::test]
async fn a_worker_s_requests_say_which_run_of_its_conversation_they_are_of() {
    use meka_provider::mock::MockStopReason;

    let steered = CancellationToken::new();
    let (mut agent, provider, store, session_id, _recorder) = agent_with_session(vec![
        tool_round(vec![call("call-0", "no_such_tool", serde_json::json!({}))]),
        text_round("looked into it"),
        vec![
            MockEvent::Hold {
                gate: steered.clone(),
            },
            MockEvent::Text {
                text: "the rest".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        text_round("narrowed"),
        text_round("and that"),
    ])
    .await;
    agent.role = crate::AgentRole::Worker(crate::WorkerLineage {
        prompt_id: None,
        parent_agent_id: None,
        root_session_id: None,
    });
    let mut messages = Conversation::new();
    ask(&agent, &mut messages, "look into it", Vec::new())
        .await
        .expect("the first run");
    // The second run's reply is held until a steer is written, so the steer lands as it ends.
    let steer = async {
        provider.streams_reach(3).await;
        let steer = NewInboxItem::from_parts(
            session_id,
            InboxClass::Steer,
            Some("test".to_string()),
            "narrow it to 2026",
        )
        .expect("item");
        store.inbox_store().enqueue(steer).await.expect("enqueue");
        steered.cancel();
    };
    let (second, ()) = tokio::join!(
        ask(&agent, &mut messages, "and the rest?", Vec::new()),
        steer
    );
    second.expect("the second run");
    ask(&agent, &mut messages, "and that one?", Vec::new())
        .await
        .expect("the third run");

    let runs: Vec<_> = provider
        .streams()
        .iter()
        .map(|request| request.worker_run)
        .collect();
    assert_eq!(runs.len(), 5, "{runs:?}");
    assert_eq!(runs[..2], [Some(1), Some(1)], "the task and its tool round");
    assert_eq!(
        runs[2..4],
        [Some(2), Some(2)],
        "the follow-up, before the steer and after it"
    );
    assert_eq!(runs[4], Some(3), "the steer was no run: {runs:?}");

    let (root, of_the_root, ..) = agent_with_session(vec![text_round("ok")]).await;
    ask(&root, &mut Conversation::new(), "hello", Vec::new())
        .await
        .expect("a session's own turn");
    assert_eq!(of_the_root.streams()[0].worker_run, None);
}

/// The session's tools as its next requests name them, with a registry that holds
/// `memory_read` and the agent its session's row.
async fn agent_with_a_tool(
    rounds: Vec<Vec<MockEvent>>,
) -> (Agent, Arc<MockProvider>, Store, uuid::Uuid) {
    agent_with_a_tool_on(MockProvider::from_rounds(rounds)).await
}

/// [`agent_with_a_tool`] on `provider` as given, for one that rejects a name.
async fn agent_with_a_tool_on(
    provider: MockProvider,
) -> (Agent, Arc<MockProvider>, Store, uuid::Uuid) {
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(MemoryReadFixture)]);
    let provider = Arc::new(provider);
    // The wire the registry asks whether a name is carried, as a session's own publishes it.
    registry.publish_profile_for_test(&meka_provider::PublishedProfile::detached(
        &meka_provider::ResolvedProfile {
            provider: Arc::clone(&provider) as Arc<dyn Provider>,
            profile: "test".to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        },
    ));
    let (agent, store) =
        agent_with_registry_for_test(Arc::clone(&provider) as Arc<dyn Provider>, registry).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    (agent, provider, store, session_id)
}

fn call_round(name: &str) -> Vec<MockEvent> {
    vec![
        MockEvent::ToolUseStart {
            id: format!("call-{name}"),
            name: name.to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"name": "notes"}),
        },
        MockEvent::MessageEnd {
            stop_reason: meka_provider::mock::MockStopReason::ToolUse,
        },
    ]
}

/// A call names its tool on the next request once the call reaches its tool, as Claude Code
/// records one, and the row keeps it once the turn closes; a name no tool answers to was never
/// called.
#[tokio::test]
async fn a_call_names_its_tool_once_it_reaches_it() {
    let (agent, provider, store, session) = agent_with_a_tool(vec![
        call_round("no_such_tool"),
        call_round("memory_read"),
        text_round("ok"),
    ])
    .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("read it".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let read = meka_base::stats::ToolUsed {
        name: "memory_read".to_string(),
        mcp: false,
    };
    let named: Vec<_> = provider
        .streams()
        .iter()
        .map(|request| request.tools_used.clone())
        .collect();
    assert_eq!(named, vec![Vec::new(), Vec::new(), vec![read.clone()]]);
    let row = store.load_session_stats(session).await.expect("stats");
    assert_eq!(row.tools_used, vec![read]);
}

/// A conversation read at a turn's start names the tools it holds calls to, as Claude Code
/// reads a resumed transcript, by the same rule: a call to a name no tool answers to is not
/// one.
#[tokio::test]
async fn a_conversation_read_at_a_turn_names_the_tools_it_called() {
    let (agent, provider, _store, _session) = agent_with_a_tool(vec![text_round("ok")]).await;
    let call = |id: &str, name: &str| {
        [
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: id.to_string(),
                    name: name.to_string(),
                    input: serde_json::json!({}),
                    unparsed: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: id.to_string(),
                    content: Vec::new(),
                    is_error: false,
                    display: None,
                }],
                provider_fields: None,
            },
        ]
    };
    let mut messages = Conversation::new();
    for message in call("call-0", "no_such_tool")
        .into_iter()
        .chain(call("call-1", "memory_read"))
    {
        messages.append(message);
    }
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("and now?".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let named = provider.streams().pop().expect("a request").tools_used;
    assert_eq!(named, vec![meka_base::stats::ToolUsed {
        name: "memory_read".to_string(),
        mcp: false,
    }]);
}

/// A tool whose name the serving wire rejects is refused at dispatch before it is reached, so it is
/// not a call the session made, live or read back from the conversation.
#[tokio::test]
async fn a_tool_the_wire_rejects_is_never_called() {
    let (agent, provider, _store, _session) = agent_with_a_tool_on(
        MockProvider::from_rounds(vec![call_round("memory_read"), text_round("ok")])
            .rejecting("memory_read"),
    )
    .await;
    let mut messages = Conversation::new();
    for _ in 0..2 {
        agent
            .run_turn(
                &mut messages,
                crate::TurnInput::from_parts("read it".into(), Vec::new()).expect("a prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
    }
    assert!(
        provider
            .streams()
            .iter()
            .all(|request| request.tools_used.is_empty()),
        "{:?}",
        provider
            .streams()
            .iter()
            .map(|request| request.tools_used.clone())
            .collect::<Vec<_>>()
    );
}

/// A server's listing of the tools `names`, each on an entry that never connects.
fn listing_of(names: &[&str]) -> meka_mcp::ServerTools {
    let entry = meka_mcp::testing::pending_entry("srv", meka_base::config::McpTransport::Stdio);
    meka_mcp::ServerTools {
        tools: names
            .iter()
            .map(|name| {
                Arc::new(meka_mcp::McpTool::for_test(
                    (*name).to_string(),
                    (*name).to_string(),
                    "listed".to_string(),
                    serde_json::json!({"type": "object", "properties": {}}),
                    meka_base::permission::Permission::Read,
                    Arc::clone(&entry),
                ))
            })
            .collect(),
        deferred: Vec::new(),
    }
}

/// What a session stages on its registry while a turn reads it, standing in for a server whose
/// listing changes in the middle of a round: `mcp__srv__y` in `mcp__srv__x`'s place.
struct StagesAListing(meka_tools::ToolRegistry);

#[async_trait::async_trait]
impl meka_tools::Tool for StagesAListing {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "stager".to_string(),
            description: "Stage a listing.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        meka_tools::mcp_adapter::stage_listing(&self.0, "srv", &listing_of(&["mcp__srv__y"]));
        Ok(meka_tools::ToolOutput::text("staged".to_string(), false))
    }
}

/// A listing staged while a round runs is the next round's: that round's request carries it, and
/// the round it arrived in keeps the list it began with, for its request and for its calls.
#[tokio::test]
async fn a_listing_staged_during_a_round_reaches_the_next_request_and_not_its_own() {
    let registry = meka_tools::ToolRegistry::for_test(Vec::new());
    meka_tools::mcp_adapter::stage_listing(&registry, "srv", &listing_of(&["mcp__srv__x"]));
    registry.take_staged();
    registry
        .register_for_test(Arc::new(StagesAListing(registry.clone())))
        .expect("the stager registers");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        crate::testing::tool_round(vec![
            call("call-stage", "stager", serde_json::json!({})),
            call("call-x", "mcp__srv__x", serde_json::json!({})),
        ]),
        text_round("done"),
    ]));
    registry.publish_profile_for_test(&meka_provider::PublishedProfile::detached(
        &meka_provider::ResolvedProfile {
            provider: Arc::clone(&provider) as Arc<dyn Provider>,
            profile: "test".to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        },
    ));
    let (agent, _store) =
        agent_with_registry_for_test(Arc::clone(&provider) as Arc<dyn Provider>, registry).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let streams = provider.streams();
    let names = |request: &meka_provider::mock::StreamRequest| -> Vec<String> {
        request.tools.iter().map(|tool| tool.name.clone()).collect()
    };
    let (first, second) = (names(&streams[0]), names(&streams[1]));
    assert!(
        first.contains(&"mcp__srv__x".to_string()) && !first.contains(&"mcp__srv__y".to_string()),
        "{first:?}"
    );
    assert!(
        second.contains(&"mcp__srv__y".to_string()) && !second.contains(&"mcp__srv__x".to_string()),
        "{second:?}"
    );
    assert!(
        streams[1]
            .tools_used
            .iter()
            .any(|used| used.name == "mcp__srv__x"),
        "the call in the round the listing arrived in reached the tool that round listed: {:?}",
        streams[1].tools_used
    );
}

/// A listing staged before a turn starts, as one a server lists while the turn waits out the MCP
/// grace, is the registry's once the turn is admitted, ahead of its opening: the opening's context
/// block names the server's tool, and the first request carries it.
#[tokio::test]
async fn a_listing_staged_before_a_turn_starts_is_in_its_opening_and_its_first_request() {
    let registry = meka_tools::ToolRegistry::for_test(Vec::new());
    meka_tools::mcp_adapter::stage_listing(&registry, "srv", &listing_of(&["mcp__srv__x"]));
    let provider = Arc::new(MockProvider::from_rounds(vec![text_round("done")]));
    registry.publish_profile_for_test(&meka_provider::PublishedProfile::detached(
        &meka_provider::ResolvedProfile {
            provider: Arc::clone(&provider) as Arc<dyn Provider>,
            profile: "test".to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        },
    ));
    let (agent, _store) =
        agent_with_registry_for_test(Arc::clone(&provider) as Arc<dyn Provider>, registry).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let first = &provider.streams()[0];
    assert!(
        first.tools.iter().any(|tool| tool.name == "mcp__srv__x"),
        "{:?}",
        first.tools
    );
    let opening: Vec<&str> = first
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::TurnContext { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        opening
            .iter()
            .any(|block| block.contains("[Available tools]") && block.contains("mcp__srv__x")),
        "{opening:?}"
    );
}

/// A listing staged while a turn waits out the MCP grace, as a server that connects in it stages
/// one, is the registry's before the turn reads it: the take stands behind the admission, so the
/// opening's context block names the server's tool.
#[tokio::test(start_paused = true)]
async fn a_listing_staged_while_a_turn_waits_out_the_grace_is_in_its_opening() {
    const GRACE: std::time::Duration = std::time::Duration::from_secs(10);
    let provider = Arc::new(MockProvider::from_rounds(vec![text_round("done")]));
    let resolved = meka_provider::ResolvedProfile {
        provider: Arc::clone(&provider) as Arc<dyn Provider>,
        profile: "test".to_string(),
        context_window: 200_000,
        vision: true,
        max_output_tokens: None,
    };
    let registry = meka_tools::ToolRegistry::for_test(Vec::new());
    registry.publish_profile_for_test(&meka_provider::PublishedProfile::detached(&resolved));
    // A server nothing connects: the admission waits the whole grace for it.
    let manager = meka_mcp::McpClientManager::prepare(
        &[meka_base::config::McpServerConfig::for_test("srv")],
        None,
        None,
        meka_mcp::McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let store = Store::for_test().await;
    let mut agent = crate::testing::build_test_agent_on(
        meka_tools::session::SessionMaterials {
            mcp_manager: Some(Arc::downgrade(&manager)),
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        resolved,
        Arc::new(meka_base::ports::Unattended),
        Arc::new(meka_base::ports::Unattended),
        registry.clone(),
    );
    agent.options.mcp_grace = GRACE;
    let mut messages = Conversation::new();
    let (turn, ()) = tokio::join!(
        agent.run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".into(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        ),
        async {
            tokio::time::sleep(GRACE / 2).await;
            meka_tools::mcp_adapter::stage_listing(&registry, "srv", &listing_of(&["mcp__srv__x"]));
        },
    );
    turn.expect("the turn runs");

    let first = &provider.streams()[0];
    let opening: Vec<&str> = first
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::TurnContext { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        opening
            .iter()
            .any(|block| block.contains("[Available tools]") && block.contains("mcp__srv__x")),
        "{opening:?}"
    );
}

/// An agent on a manager holding one optional server that nothing connects, so a turn's
/// admission waits `grace` for it: the agent, the provider it asks, what it tells and the manager,
/// which the agent holds only weakly.
async fn agent_waiting_on_a_server(
    grace: std::time::Duration,
) -> (
    Agent,
    Arc<MockProvider>,
    Arc<meka_base::ports::testing::Recorder>,
    Arc<meka_mcp::McpClientManager>,
) {
    let provider = Arc::new(MockProvider::from_rounds(vec![text_round("done")]));
    let manager = meka_mcp::McpClientManager::prepare(
        &[meka_base::config::McpServerConfig::for_test("srv")],
        None,
        None,
        meka_mcp::McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let store = Store::for_test().await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    let mut agent = crate::testing::build_test_agent_on(
        meka_tools::session::SessionMaterials {
            mcp_manager: Some(Arc::downgrade(&manager)),
            ..meka_tools::session::SessionMaterials::for_test(store)
        },
        meka_provider::ResolvedProfile {
            provider: Arc::clone(&provider) as Arc<dyn Provider>,
            profile: "test-profile".to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        },
        recorder.clone(),
        recorder.clone(),
        meka_tools::ToolRegistry::for_test(Vec::new()),
    );
    agent.options.mcp_grace = grace;
    (agent, provider, recorder, manager)
}

/// A stop while a turn waits out the MCP grace is heard at once, and refuses the turn before
/// anything is written for it: no session row, no event, no request.
#[tokio::test(start_paused = true)]
async fn a_stop_during_the_grace_refuses_the_turn_before_anything_is_written() {
    const GRACE: std::time::Duration = std::time::Duration::from_secs(10);
    let (agent, provider, recorder, _manager) = agent_waiting_on_a_server(GRACE).await;
    let cancellation = crate::TurnCancellation::new();
    let started = tokio::time::Instant::now();
    let mut messages = Conversation::new();
    let (turn, ()) = tokio::join!(
        agent.run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".into(), Vec::new()).expect("a prompt"),
            cancellation.clone(),
        ),
        async {
            tokio::time::sleep(GRACE / 2).await;
            cancellation.cancel(CancelReason::Client);
        },
    );
    assert!(matches!(turn, Err(MekaError::Interrupted)), "{turn:?}");
    assert_eq!(started.elapsed(), GRACE / 2, "the stop ended the wait");
    assert_eq!(agent.session_id(), None, "no session row was written");
    assert!(recorder.events().is_empty(), "{:?}", recorder.events());
    assert!(provider.streams().is_empty(), "nothing was asked");
}

/// The replies of a turn's rows, in order, with what was recorded about each.
async fn recorded_replies(
    store: &Store,
    session_id: uuid::Uuid,
) -> Vec<(Message, Option<meka_base::conversation::ReplyRecord>)> {
    store
        .load_events_with_timestamps_for_test(session_id)
        .await
        .expect("load")
        .into_iter()
        .filter_map(|(stamp, event)| match event {
            meka_base::conversation::Event::Append(message) if message.role == Role::Assistant => {
                Some((message, stamp.reply))
            }
            _ => None,
        })
        .collect()
}

/// Each reply is recorded with how it stopped and the profile that sent it, a round that
/// called a tool as much as the one that ended the turn, and the turn ends on the last.
#[tokio::test]
async fn every_reply_records_how_it_stopped() {
    use meka_provider::mock::MockStopReason;
    let (agent, _provider, store, session_id, _recorder) = agent_with_session(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "no_such_tool".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![
            MockEvent::Text {
                text: "half an answer".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::MaxTokens,
            },
        ],
    ])
    .await;
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(outcome.stop_reason, StopReason::MaxTokens);
    let replies = recorded_replies(&store, session_id).await;
    let stops: Vec<Option<StopReason>> = replies
        .iter()
        .map(|(_, reply)| {
            reply
                .as_ref()
                .and_then(|reply| reply.stop.as_ref())
                .map(|stop| stop.reason)
        })
        .collect();
    assert_eq!(stops, [
        Some(StopReason::ToolUse),
        Some(StopReason::MaxTokens)
    ]);
    assert!(
        replies
            .iter()
            .all(|(_, reply)| reply.as_ref().is_some_and(|reply| reply.profile.is_some())),
        "{replies:?}"
    );
}

/// A reply with nothing in it is recorded as it came, with nothing of Meka's in it, and a
/// surface is told by an event of its own; a refusal ends the turn as a refusal with what its
/// provider said of why, which the reply's record keeps, and with nothing said of why when the
/// provider said nothing, whatever the model wrote. What a provider says of a reply that ended as
/// an answer is the record's alone.
#[tokio::test]
async fn an_empty_reply_is_recorded_as_it_came_and_a_refusal_carries_its_providers_explanation() {
    use meka_provider::mock::MockStopReason;
    let (agent, _provider, store, session_id, recorder) = agent_with_session(vec![
        vec![
            MockEvent::Explanation {
                text: "Safeguards flagged this message.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::Refusal,
            },
        ],
        vec![
            MockEvent::Text {
                text: "I won't do that.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::Refusal,
            },
        ],
        vec![
            MockEvent::Text {
                text: "Done.".to_string(),
            },
            MockEvent::Explanation {
                text: "The model stopped.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ])
    .await;
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(outcome, TurnOutcome {
        stop_reason: StopReason::Refusal,
        explanation: Some("Safeguards flagged this message.".to_string()),
    });
    let replies = recorded_replies(&store, session_id).await;
    assert!(replies[0].0.content.is_empty(), "{replies:?}");
    assert_eq!(
        replies[0]
            .1
            .as_ref()
            .and_then(|record| record.stop.as_ref())
            .and_then(|stop| stop.explanation.as_deref()),
        Some("Safeguards flagged this message."),
        "{replies:?}"
    );
    let events = recorder.events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::NoAnswer))
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, EngineEvent::AssistantTextDelta(_))),
        "{events:?}"
    );
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("again".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(outcome, TurnOutcome::of(StopReason::Refusal));
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("once more".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(outcome, TurnOutcome::of(StopReason::EndTurn));
    let replies = recorded_replies(&store, session_id).await;
    assert_eq!(
        replies
            .last()
            .and_then(|(_, record)| record.as_ref())
            .and_then(|record| record.stop.as_ref())
            .and_then(|stop| stop.explanation.as_deref()),
        Some("The model stopped."),
        "{replies:?}"
    );
}

/// A reply that ended, with a stop landing before the turn read its end, is recorded as it
/// came, as every reply that ends is, even when it holds nothing, and said as one that ended
/// with nothing, as a replay of the log says it; the stop, the model and the spend are its
/// record's.
#[tokio::test]
async fn an_empty_reply_a_stop_lands_behind_is_recorded() {
    use meka_provider::mock::MockStopReason;
    let (agent, _provider, store, session_id, recorder) = agent_with_session(vec![vec![
        MockEvent::Usage { input_tokens: 7 },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
        MockEvent::Stall { ms: 400 },
    ]])
    .await;
    let cancellation = crate::TurnCancellation::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancellation.cancel(CancelReason::Client);
        }
    });
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            cancellation,
        )
        .await;
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "{outcome:?}"
    );
    let replies = recorded_replies(&store, session_id).await;
    let (reply, record) = replies.last().expect("the reply is recorded");
    assert!(reply.content.is_empty(), "{reply:?}");
    let record = record.as_ref().expect("a record");
    assert_eq!(record.cut, None);
    assert_eq!(
        record.stop.as_ref().map(|stop| stop.reason),
        Some(StopReason::EndTurn)
    );
    assert!(
        recorder
            .events()
            .iter()
            .any(|event| matches!(event, EngineEvent::NoAnswer)),
        "{:?}",
        recorder.events()
    );
}

/// What a driver hands over after it said its stream failed, the calls a Chat Completions
/// stream assembles to its end among it, goes to the attempt's partial reply and is never
/// shown, so the retry the failure allows still runs.
#[tokio::test]
async fn what_a_failed_stream_held_is_never_shown_and_leaves_the_retry() {
    use meka_provider::mock::MockStopReason;
    let (agent, _provider, _store, _session_id, recorder) = agent_with_session(vec![
        vec![MockEvent::FailStreamHolding {
            message: "connection reset".to_string(),
            held: vec![
                MockEvent::ToolUseStart {
                    id: "call-held".to_string(),
                    name: "file_read".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"path": "notes.txt"}),
                },
            ],
        }],
        vec![
            MockEvent::Text {
                text: "answered on the retry".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ])
    .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the retry carries the turn");
    assert!(
        !recorder.events().iter().any(|event| matches!(
            event,
            EngineEvent::ToolCallComposing { id, .. }
                | EngineEvent::ToolCallStarted { id, .. } if id == "call-held"
        )),
        "{:?}",
        recorder.events()
    );
    assert!(
        messages
            .iter()
            .any(|message| message.text_content().contains("answered on the retry"))
    );
}

/// What a draw order shows of `events`, one word per event.
fn shown(events: Vec<EngineEvent>) -> Vec<String> {
    events
        .into_iter()
        .map(|event| match event {
            EngineEvent::ThinkingProgress { .. } => "progress".to_string(),
            EngineEvent::ThinkingDelta(words) => format!("thinking:{words}"),
            EngineEvent::ThinkingBlock { content } => format!("thought:{content}"),
            EngineEvent::ThinkingEnded => "ended".to_string(),
            EngineEvent::RedactedThinking => "redacted".to_string(),
            EngineEvent::AssistantTextDelta(words) => format!("text:{words}"),
            EngineEvent::ToolCallComposing { id, .. } => format!("composing:{id}"),
            EngineEvent::ToolCallStarted { id, .. } => format!("started:{id}"),
            other => format!("{other:?}"),
        })
        .collect()
}

/// Every part is drawn as it arrives, whichever parts before it are still open, as on an
/// endpoint that closes each part when the reply ends: the answer overtakes the thought before
/// it, which is ended on the surfaces first, and each call is announced and started as it
/// comes. The ends that arrive last draw nothing a surface has already shown.
#[test]
fn a_part_is_drawn_as_it_arrives_and_ends_the_thought_it_overtakes() {
    let thinking = |words: &str| EngineEvent::ThinkingDelta(words.to_string());
    let thought = |words: &str| EngineEvent::ThinkingBlock {
        content: words.to_string(),
    };
    let text = |words: &str| EngineEvent::AssistantTextDelta(words.to_string());
    let progress = || EngineEvent::ThinkingProgress {
        estimated_tokens: None,
    };
    let composing = |id: &str| EngineEvent::ToolCallComposing {
        id: id.to_string(),
        name: "file_read".to_string(),
    };
    let started = |id: &str| EngineEvent::ToolCallStarted {
        id: id.to_string(),
        name: "file_read".to_string(),
        input: serde_json::json!({}),
        display_summary: None,
        unparsed: None,
    };
    let mut order = DrawOrder::default();
    assert_eq!(shown(order.arrive(0, thinking("plan"))), ["thinking:plan"]);
    assert_eq!(shown(order.arrive(0, thinking(" it"))), ["thinking: it"]);
    assert_eq!(shown(order.arrive(1, text("The "))), [
        "thought:plan it",
        "text:The "
    ]);
    assert_eq!(shown(order.arrive(1, text("answer"))), ["text:answer"]);
    assert_eq!(shown(order.arrive(2, composing("a"))), ["composing:a"]);
    assert_eq!(shown(order.arrive(3, composing("b"))), ["composing:b"]);
    assert!(order.arrive(0, thought("plan it")).is_empty());
    assert_eq!(shown(order.arrive(2, started("a"))), ["started:a"]);
    assert_eq!(shown(order.arrive(3, started("b"))), ["started:b"]);

    // A call overtakes a thought as the answer does.
    let mut order = DrawOrder::default();
    assert_eq!(shown(order.arrive(0, thinking("plan"))), ["thinking:plan"]);
    assert_eq!(shown(order.arrive(1, composing("a"))), [
        "thought:plan",
        "composing:a"
    ]);

    // A thought nothing overtakes ends as its block reads.
    let mut order = DrawOrder::default();
    assert_eq!(shown(order.arrive(0, thinking("plan"))), ["thinking:plan"]);
    assert_eq!(shown(order.arrive(0, thought("the plan"))), [
        "thought:the plan"
    ]);
    assert_eq!(shown(order.arrive(1, text("answer"))), ["text:answer"]);

    // A thought's own words and progress keep it open, and the answer overtakes it at its own
    // place as at any other.
    let mut order = DrawOrder::default();
    assert_eq!(shown(order.arrive(0, thinking("plan"))), ["thinking:plan"]);
    assert_eq!(shown(order.arrive(0, progress())), ["progress"]);
    assert_eq!(shown(order.arrive(0, thinking(" it"))), ["thinking: it"]);
    assert_eq!(shown(order.arrive(0, text("answer"))), [
        "thought:plan it",
        "text:answer"
    ]);
    assert!(order.arrive(0, thought("plan it")).is_empty());
}

/// The end of a thought ends that thought alone: the late end of one that was overtaken, and
/// the end of one that showed nothing, leave the thought of another part open. With no thought
/// open, the end of one that showed nothing is passed on as it came.
#[test]
fn the_end_of_a_thought_ends_no_other_part_s_thought() {
    let thinking = |words: &str| EngineEvent::ThinkingDelta(words.to_string());
    let thought = |words: &str| EngineEvent::ThinkingBlock {
        content: words.to_string(),
    };
    let mut order = DrawOrder::default();
    assert_eq!(shown(order.arrive(0, thinking("first"))), [
        "thinking:first"
    ]);
    assert_eq!(shown(order.arrive(2, thinking("second"))), [
        "thought:first",
        "thinking:second"
    ]);
    assert!(order.arrive(0, thought("first")).is_empty());
    assert!(order.arrive(1, EngineEvent::ThinkingEnded).is_empty());
    assert_eq!(shown(order.arrive(2, thinking(" more"))), [
        "thinking: more"
    ]);
    assert_eq!(shown(order.arrive(2, thought("second more"))), [
        "thought:second more"
    ]);
    assert_eq!(shown(order.arrive(3, EngineEvent::ThinkingEnded)), [
        "ended"
    ]);
}

/// A thought that was overtaken ends once: its own end draws only the words it drew after, and
/// nothing when it drew none. A thought that showed no words ends as one, and the withheld
/// block it stood for is still said when its end arrives.
#[test]
fn an_overtaken_thought_ends_once_and_then_for_what_it_drew_since() {
    let thinking = |words: &str| EngineEvent::ThinkingDelta(words.to_string());
    let thought = |words: &str| EngineEvent::ThinkingBlock {
        content: words.to_string(),
    };
    let text = |words: &str| EngineEvent::AssistantTextDelta(words.to_string());
    let mut order = DrawOrder::default();
    assert_eq!(shown(order.arrive(0, thinking("first"))), [
        "thinking:first"
    ]);
    assert_eq!(shown(order.arrive(1, text("answer"))), [
        "thought:first",
        "text:answer"
    ]);
    assert_eq!(shown(order.arrive(0, thinking(" second"))), [
        "thinking: second"
    ]);
    assert_eq!(shown(order.arrive(1, text(" more"))), [
        "thought: second",
        "text: more"
    ]);
    assert_eq!(shown(order.arrive(0, thinking(" third"))), [
        "thinking: third"
    ]);
    assert_eq!(shown(order.arrive(0, thought("first second third"))), [
        "thought: third"
    ]);
    // Its end was its own, so the next thought at the place ends as any other.
    assert_eq!(shown(order.arrive(0, thinking("again"))), [
        "thinking:again"
    ]);
    assert_eq!(shown(order.arrive(0, thought("again"))), ["thought:again"]);

    let mut order = DrawOrder::default();
    let progress = EngineEvent::ThinkingProgress {
        estimated_tokens: None,
    };
    assert_eq!(shown(order.arrive(0, progress)), ["progress"]);
    assert_eq!(shown(order.arrive(1, text("answer"))), [
        "ended",
        "text:answer"
    ]);
    assert_eq!(shown(order.arrive(0, EngineEvent::RedactedThinking)), [
        "redacted"
    ]);
}

/// What a reply of `events` drew of its reasoning and its answer, one word per event, and the
/// blocks it recorded.
async fn drawn_and_recorded(events: Vec<MockEvent>) -> (Vec<String>, Vec<ContentBlock>) {
    let (agent, _provider, _store, _session_id, recorder) = agent_with_session(vec![events]).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn");
    let drawn = recorder
        .events()
        .into_iter()
        .filter(|event| {
            matches!(
                event,
                EngineEvent::ThinkingProgress { .. }
                    | EngineEvent::ThinkingDelta(_)
                    | EngineEvent::ThinkingBlock { .. }
                    | EngineEvent::ThinkingEnded
                    | EngineEvent::RedactedThinking
                    | EngineEvent::AssistantTextDelta(_)
            )
        })
        .collect();
    let reply = messages
        .iter()
        .find(|message| message.role == Role::Assistant)
        .expect("the reply")
        .content
        .clone();
    (shown(drawn), reply)
}

/// An answer streams while the reasoning before it is still open, as llama.cpp sends a reply:
/// the thought ends on the surfaces when the answer starts, each of the answer's words is drawn
/// as it arrives, the block's own end at the reply's end draws no second thought, and the
/// record keeps each part in its place.
#[tokio::test]
async fn an_answer_streams_while_the_reasoning_before_it_is_still_open() {
    use meka_provider::mock::MockStopReason;
    let (drawn, reply) = drawn_and_recorded(vec![
        MockEvent::ThinkingProgress {
            estimated_tokens: None,
        },
        MockEvent::ThinkingDelta {
            text: "pondering".to_string(),
        },
        MockEvent::Place { place: 1 },
        MockEvent::Text {
            text: "The ".to_string(),
        },
        MockEvent::Text {
            text: "answer.".to_string(),
        },
        MockEvent::Place { place: 0 },
        MockEvent::ThinkingComplete { opaque: None },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ])
    .await;
    assert_eq!(drawn, [
        "progress",
        "thinking:pondering",
        "thought:pondering",
        "text:The ",
        "text:answer."
    ]);
    let [
        ContentBlock::Thinking { parts, .. },
        ContentBlock::Text { text, .. },
    ] = reply.as_slice()
    else {
        panic!("{reply:?}");
    };
    assert_eq!(meka_base::conversation::reasoning_text(parts), "pondering");
    assert_eq!(text, "The answer.");
}

/// A part that opens inside a thought on the stream (OpenRouter's `redacted_thinking` inside
/// the thinking it follows) is drawn after the thought has ended on the surfaces, rather than
/// over its live row, and the record keeps each part in its place.
#[tokio::test]
async fn a_part_that_opens_inside_a_thought_is_drawn_after_the_thought_ends() {
    use meka_provider::mock::MockStopReason;
    let (drawn, reply) = drawn_and_recorded(vec![
        MockEvent::ThinkingProgress {
            estimated_tokens: None,
        },
        MockEvent::ThinkingDelta {
            text: "summary".to_string(),
        },
        MockEvent::Place { place: 1 },
        MockEvent::ThinkingProgress {
            estimated_tokens: None,
        },
        MockEvent::RedactedThinking {
            data: "SEALED".to_string(),
        },
        MockEvent::Place { place: 0 },
        MockEvent::ThinkingComplete {
            opaque: Some(meka_base::conversation::OpaqueReasoning::Signed {
                signature: "S".to_string(),
            }),
        },
        MockEvent::Place { place: 2 },
        MockEvent::Text {
            text: "899".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ])
    .await;
    assert_eq!(drawn, [
        "progress",
        "thinking:summary",
        "thought:summary",
        "progress",
        "redacted",
        "text:899"
    ]);
    assert!(
        matches!(reply.as_slice(), [
            ContentBlock::Thinking { .. },
            ContentBlock::RedactedThinking { .. },
            ContentBlock::Text { .. },
        ]),
        "{reply:?}"
    );
}

/// A reply stopped mid-stream is recorded whole, its reasoning and the call it made included,
/// as cut by the stop; the context the next request sends keeps none of it, since the call
/// never ran and reasoning cut short carries nothing a provider takes back.
#[tokio::test]
async fn a_stopped_reply_is_recorded_whole_and_its_context_holds_no_unrun_call() {
    use meka_provider::mock::MockStopReason;
    let (agent, _provider, store, session_id, _recorder) = agent_with_session(vec![vec![
        MockEvent::ThinkingDelta {
            text: "pondering".to_string(),
        },
        MockEvent::ThinkingComplete { opaque: None },
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "file_read".to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"path": "notes.txt"}),
        },
        MockEvent::Sleep { ms: 5000 },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ]])
    .await;
    let cancellation = crate::TurnCancellation::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancellation.cancel(CancelReason::Client);
        }
    });
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            cancellation,
        )
        .await;
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "{outcome:?}"
    );
    let replies = recorded_replies(&store, session_id).await;
    let (reply, record) = replies.last().expect("the reply is recorded");
    assert!(
        matches!(reply.content.as_slice(), [
            ContentBlock::Thinking { .. },
            ContentBlock::ToolUse { .. }
        ]),
        "{reply:?}"
    );
    let record = record.as_ref().expect("a record");
    assert_eq!(record.cut, Some(meka_base::conversation::ReplyCut::Stopped));
    assert_eq!(record.stop, None);
    // Reasoning cut short carries nothing a provider takes back, so the context keeps none of
    // a reply that held no words.
    let view = Conversation::from_events(store.load_view_events(session_id).await.expect("view"));
    let last = view.last().expect("the prompt stands in the context");
    assert_eq!(last.role, meka_base::conversation::Role::User, "{last:?}");
    assert_eq!(
        messages.as_slice().last(),
        Some(last),
        "memory holds what the store holds"
    );
}

/// The first round of a reply that thought, made a call and then waited, for a test to cut.
fn a_reply_with_a_call_then(last: MockEvent) -> Vec<MockEvent> {
    vec![
        MockEvent::ThinkingDelta {
            text: "pondering".to_string(),
        },
        MockEvent::ThinkingComplete { opaque: None },
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "file_read".to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"path": "notes.txt"}),
        },
        last,
    ]
}

/// A round of calls that stopped at the output limit is said once the round has run, after
/// its call, where a replay of the log says it; a round that asked for its calls is not said.
#[tokio::test]
async fn a_round_cut_at_the_limit_is_said_after_its_calls() {
    use meka_provider::mock::MockStopReason;
    let (agent, _provider, _store, _session_id, recorder) = agent_with_session(vec![
        a_reply_with_a_call_then(MockEvent::MessageEnd {
            stop_reason: MockStopReason::MaxTokens,
        }),
        a_reply_with_a_call_then(MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        }),
        vec![
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ])
    .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let events = recorder.events();
    let stopped: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, EngineEvent::ReplyStopped { .. }))
        .map(|(place, _)| place)
        .collect();
    let completed: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, EngineEvent::ToolCallCompleted { .. }))
        .map(|(place, _)| place)
        .collect();
    assert_eq!(stopped.len(), 1, "{events:?}");
    assert!(
        completed.len() == 2 && completed[0] < stopped[0] && stopped[0] < completed[1],
        "{events:?}"
    );
}

/// A refusal a provider returned whole, with nothing streamed, reaches a surface as its words,
/// as a streamed refusal's do.
#[tokio::test]
async fn a_whole_reply_s_refusal_is_shown() {
    use meka_provider::mock::MockStopReason;
    let (mut agent, _provider, _store, _session_id, recorder) = agent_with_session(vec![vec![
        MockEvent::Refusal {
            text: "I can't help with that.".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]])
    .await;
    agent.options.streaming = false;
    let outcome = agent
        .run_turn(
            &mut Conversation::new(),
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(outcome.stop_reason, StopReason::Refusal);
    assert!(
        recorder.events().iter().any(|event| matches!(
            event,
            EngineEvent::AssistantTextDelta(text) if text == "I can't help with that."
        )),
        "{:?}",
        recorder.events()
    );
}

/// A prompt that goes when its turn produced nothing still goes when the turn was stopped while
/// the model thought: the reply is recorded and the context keeps none of it, so nothing the
/// prompt drew stands.
#[tokio::test]
async fn a_prompt_withdrawn_on_a_stop_goes_though_a_reply_was_recorded() {
    use meka_provider::mock::MockStopReason;
    let (agent, _provider, store, session_id, _recorder) = agent_with_session(vec![vec![
        MockEvent::ThinkingDelta {
            text: "pondering".to_string(),
        },
        MockEvent::ThinkingComplete { opaque: None },
        MockEvent::Sleep { ms: 5000 },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]])
    .await;
    let cancellation = crate::TurnCancellation::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancellation.cancel(CancelReason::Client);
        }
    });
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new())
                .expect("a prompt")
                .retaining(PromptRetention::Withdraw),
            cancellation,
        )
        .await;
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "{outcome:?}"
    );
    assert!(
        !recorded_replies(&store, session_id).await.is_empty(),
        "the reply is on record"
    );
    let view = Conversation::from_events(store.load_view_events(session_id).await.expect("view"));
    assert!(view.is_empty(), "the prompt is withdrawn: {view:?}");
    assert!(messages.is_empty(), "{messages:?}");
}

/// A reply whose stream fails after it began is recorded whole as failed, its reasoning and
/// call included, and the context the next request sends holds none of it, since it held no
/// words.
#[tokio::test]
async fn a_failed_reply_is_recorded_whole_and_its_context_holds_no_unrun_call() {
    let (agent, _provider, store, session_id, _recorder) =
        agent_with_session(vec![a_reply_with_a_call_then(MockEvent::Fail {
            message: "the stream broke".to_string(),
        })])
        .await;
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await;
    assert!(outcome.is_err(), "{outcome:?}");
    let replies = recorded_replies(&store, session_id).await;
    let (reply, record) = replies.last().expect("the reply is recorded");
    assert!(
        matches!(reply.content.as_slice(), [
            ContentBlock::Thinking { .. },
            ContentBlock::ToolUse { .. }
        ]),
        "{reply:?}"
    );
    assert_eq!(
        record.as_ref().and_then(|record| record.cut),
        Some(meka_base::conversation::ReplyCut::Failed)
    );
    let view = Conversation::from_events(store.load_view_events(session_id).await.expect("view"));
    assert_eq!(
        view.last().map(|last| last.role),
        Some(meka_base::conversation::Role::User),
        "the context keeps none of a reply that held no words: {:?}",
        view.last()
    );
}

/// A reply an inbox interrupt cuts is recorded whole as interrupted, its call included, and
/// the request that carries the message holds the reasoning without the call.
#[tokio::test]
async fn an_interrupted_reply_is_recorded_whole_and_the_next_request_holds_no_unrun_call() {
    let (agent, provider, store, session_id, _recorder) = agent_with_session(vec![
        a_reply_with_a_call_then(MockEvent::Sleep { ms: 5000 }),
        text_round("carrying on with your message"),
    ])
    .await;
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "stop, do this instead",
        std::time::Duration::from_millis(300),
    );
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs on");
    enqueued.await.expect("enqueued");
    let replies = recorded_replies(&store, session_id).await;
    let (reply, record) = replies.first().expect("the cut reply is recorded");
    assert!(
        matches!(reply.content.as_slice(), [
            ContentBlock::Thinking { .. },
            ContentBlock::ToolUse { .. }
        ]),
        "{reply:?}"
    );
    assert_eq!(
        record.as_ref().and_then(|record| record.cut),
        Some(meka_base::conversation::ReplyCut::Interrupted)
    );
    let requests = provider.streams();
    assert_eq!(requests.len(), 2, "the cut request and the one after it");
    assert!(
        !requests[1]
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::ToolUse { .. })),
        "{:?}",
        requests[1].messages
    );
}

fn notices(recorder: &meka_base::ports::testing::Recorder) -> Vec<String> {
    recorder
        .events()
        .iter()
        .filter_map(|event| match event {
            EngineEvent::Notice(notice) => Some(notice.text.clone()),
            _ => None,
        })
        .collect()
}

/// A stream cut by a stop on a backend that reports usage only with its last event has
/// measured nothing. The gauge keeps the last measurement rather than reading zero, which
/// would silence the ceiling check until the next uncut round.
#[tokio::test]
async fn a_cut_stream_leaves_the_last_occupancy_standing() {
    let (agent, _provider, store, session_id, _recorder) = agent_with_session(vec![
        vec![
            MockEvent::Usage { input_tokens: 500 },
            MockEvent::Text {
                text: "measured".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::EndTurn,
            },
        ],
        a_stalled_answer("the first half", " never sent"),
    ])
    .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("measure".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the measured turn runs");
    assert_eq!(agent.cells().context_occupancy(), 500);

    let cancellation = crate::TurnCancellation::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            cancellation.cancel(CancelReason::Client);
        }
    });
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("again".to_string(), Vec::new()).expect("a prompt"),
            cancellation,
        )
        .await;
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "the stream was cut: {outcome:?}"
    );
    assert_eq!(
        agent.cells().context_occupancy(),
        500,
        "the cut round measured nothing, so the last measurement stands"
    );
    assert_eq!(
        store.load_context_tokens(session_id).await.expect("load"),
        Some(500),
        "and the row keeps it too"
    );
}

/// A reply that arrived whole and reports no usage still records: the measurement, whatever
/// it says, is what clears the reservation a whole read made this round, and a backend that
/// never reports usage would otherwise pile reservations up across rounds until every read
/// was cut to the floor. Only a stream cut before it measured keeps the last figure.
#[tokio::test]
async fn an_uncut_round_that_reports_no_usage_still_clears_the_reservation() {
    let (agent, _provider, _store, _session_id, _recorder) =
        agent_with_session(vec![text_round("unmeasured")]).await;
    agent
        .cells()
        .context_reserved
        .store(1_000, std::sync::atomic::Ordering::Relaxed);
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(
        agent.cells().context_occupancy(),
        0,
        "the round measured nothing and said so; the reservation went with it"
    );
}

/// A rewind is a rewrite like a compaction: what the model was shown of files and of its own
/// argument mistakes goes with the turns, or a `file_edit` after `/rewind` trusts a read the
/// model no longer holds and a repeated mistake gets no hint.
#[tokio::test]
async fn a_rewrite_forgets_the_files_read_and_the_advisories_shown() {
    let (agent, _provider, _store, _session_id, _recorder) =
        agent_with_session(vec![text_round("ok")]).await;
    agent
        .tool_registry()
        .record_read_for_test(std::path::PathBuf::from("/tmp/read.txt"))
        .await;
    meka_base::sync::lock(&agent.schema_advisories_sent).insert("file_edit".to_string());
    agent.cells().record_context_tokens(1_000);

    agent
        .reset_conversation_markers(&meka_base::conversation::Conversation::new())
        .await;

    assert_eq!(agent.tool_registry().tracked_reads_for_test().await, 0);
    assert!(meka_base::sync::lock(&agent.schema_advisories_sent).is_empty());
    assert_eq!(
        agent.cells().context_occupancy(),
        0,
        "an emptied conversation reads as turn zero"
    );
}

/// An interrupt does not wait for the answer being streamed: the stream is dropped, the text
/// that had arrived is kept as the answer so far, the message follows it, and the same turn
/// carries on with a request that ends on the message.
#[tokio::test]
async fn an_interrupt_cuts_a_streaming_answer_and_the_turn_goes_on_with_it() {
    let (agent, provider, store, session_id, recorder) = agent_with_session(vec![
        a_stalled_answer("the first half", " and the rest, never sent"),
        text_round("carrying on with your message"),
    ])
    .await;
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "stop, do this instead",
        std::time::Duration::from_millis(300),
    );
    let started = std::time::Instant::now();
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs on");
    let item_id = enqueued.await.expect("enqueued");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "the stalled answer was cut, not waited out: {:?}",
        started.elapsed()
    );

    let conversation = messages.as_slice();
    assert_eq!(
        conversation.len(),
        4,
        "prompt, partial, message, answer: {conversation:?}"
    );
    assert_eq!(conversation[1].role, Role::Assistant);
    assert_eq!(conversation[1].text_content(), "the first half");
    assert_eq!(conversation[2].role, Role::User);
    let injected = text_blocks(&conversation[2]);
    assert_eq!(injected.len(), 1, "{:?}", conversation[2]);
    assert!(
        injected[0].starts_with("[Message from test, arrived ")
            && injected[0].contains("while you were working]\nstop, do this instead"),
        "{}",
        injected[0]
    );
    assert_eq!(
        conversation[3].text_content(),
        "carrying on with your message"
    );

    let requests = provider.streams();
    assert_eq!(requests.len(), 2, "the cut request and the one after it");
    assert_eq!(
        requests[1]
            .messages
            .last()
            .map(|message| text_blocks(message)),
        Some(injected.clone()),
        "the second request ends on the message"
    );
    let item = store
        .inbox_store()
        .get(item_id)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(item.state(), InboxState::Delivered);
    let stored = store.load_events(session_id).await.expect("events");
    assert_eq!(stored.len(), 4, "four appends and no repair: {stored:?}");
    assert!(
        stored
            .iter()
            .all(|event| matches!(event, meka_base::conversation::Event::Append(_))),
        "{stored:?}"
    );
    assert!(
        notices(&recorder)
            .iter()
            .any(|text| text == "Interrupted the answer to read a message from 'test'."),
        "the cut is announced: {:?}",
        notices(&recorder)
    );
}

/// A steer that arrives while the model writes the reply that gets nudged rides the nudge,
/// the way one rides a tool round's results: the model reads it with the list, and the item
/// is stamped as carried by the nudge's save.
#[tokio::test]
async fn a_steer_that_arrives_during_the_nudged_reply_rides_the_nudge() {
    use meka_provider::mock::MockStopReason;

    let (agent, provider, store, session_id, _recorder) = agent_with_session(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["write the tests"]}),
        ),
        vec![
            MockEvent::Sleep { ms: 400 },
            MockEvent::Text {
                text: "I have planned it.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        complete_round("edit-1", 1),
        answer_round("done", MockStopReason::EndTurn),
    ])
    .await;
    register_checklist_tools(&agent, &store);
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Steer,
        "and name the file",
        std::time::Duration::from_millis(150),
    );
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs on");
    let item_id = enqueued.await.expect("enqueued");

    let nudge = messages
        .as_slice()
        .iter()
        .find(|message| message.is_nudge())
        .expect("the reply with the item open was nudged");
    assert!(
        text_blocks(nudge)
            .iter()
            .any(|text| text.contains("while you were working]\nand name the file")),
        "the steer rides the nudge: {nudge:?}"
    );
    let requests = provider.streams();
    assert!(
        requests[2]
            .messages
            .last()
            .is_some_and(|last| last.is_nudge() && text_blocks(last).len() == 1),
        "the request after the nudge carries the nudge and the steer as one message"
    );
    let item = store
        .inbox_store()
        .get(item_id)
        .await
        .expect("read")
        .expect("the item");
    assert_eq!(item.state(), meka_base::inbox::InboxState::Delivered);
}

/// A steer that arrives while the model writes the reply that would end the turn is answered
/// in the same turn: the reply is kept, the steer follows it, and the model answers again,
/// rather than the steer waiting for whichever turn opens next.
#[tokio::test]
async fn a_steer_that_arrives_during_the_final_reply_continues_the_turn() {
    use meka_provider::mock::MockStopReason;

    let (agent, provider, store, session_id, _recorder) = agent_with_session(vec![
        vec![
            MockEvent::Sleep { ms: 400 },
            MockEvent::Text {
                text: "first answer".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        answer_round("second answer", MockStopReason::EndTurn),
    ])
    .await;
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Steer,
        "and in French",
        std::time::Duration::from_millis(150),
    );
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("answer".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs on");
    let item_id = enqueued.await.expect("enqueued");

    assert!(
        matches!(outcome, TurnOutcome {
            stop_reason: StopReason::EndTurn,
            ..
        }),
        "{outcome:?}"
    );
    let requests = provider.streams();
    assert_eq!(
        requests.len(),
        2,
        "the steer earned the turn a second request"
    );
    let last = requests[1].messages.last().expect("a message");
    assert!(
        last.role == Role::User
            && text_blocks(last)
                .iter()
                .any(|text| text.ends_with("while you were working]\nand in French")),
        "the second request ends on the steer: {last:?}"
    );
    let replies: Vec<String> = messages
        .as_slice()
        .iter()
        .filter(|message| message.role == Role::Assistant)
        .map(Message::text_content)
        .collect();
    assert_eq!(replies, ["first answer", "second answer"]);
    let item = store
        .inbox_store()
        .get(item_id)
        .await
        .expect("read")
        .expect("the item");
    assert_eq!(item.state(), meka_base::inbox::InboxState::Delivered);
}

/// An interrupt that lands during a nudge round rides the nudge, as a text block behind the
/// nudge's own: the message stays a nudge by its shape, and the person's words stay the
/// person's, in memory and in the store alike.
#[tokio::test]
async fn an_interrupt_during_a_nudge_round_rides_the_nudge() {
    use meka_provider::mock::MockStopReason;

    let (agent, _provider, store, session_id, _recorder) = agent_with_session(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["write the tests"]}),
        ),
        answer_round("I have planned it.", MockStopReason::EndTurn),
        vec![
            MockEvent::Sleep { ms: 5000 },
            MockEvent::Text {
                text: "late".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        answer_round("carrying on", MockStopReason::EndTurn),
        complete_round("edit-1", 1),
        answer_round("done", MockStopReason::EndTurn),
    ])
    .await;
    register_checklist_tools(&agent, &store);
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "actually, this",
        std::time::Duration::from_millis(300),
    );
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs on");
    enqueued.await.expect("enqueued");

    let view = messages.as_slice();
    let nudge_at = view
        .iter()
        .position(Message::is_nudge)
        .unwrap_or_else(|| panic!("the reply with the item open was nudged: {view:?}"));
    let nudge = &view[nudge_at];
    assert!(
        text_blocks(nudge)
            .iter()
            .any(|text| text.contains("while you were working]\nactually, this")),
        "the item rides the nudge as a block of its own: {nudge:?}"
    );
    assert_eq!(
        view[nudge_at + 1].role,
        Role::Assistant,
        "and nothing else was put between the nudge and the reply: {view:?}"
    );
    let stored = store
        .load_conversation(session_id)
        .await
        .expect("the stored conversation")
        .conversation;
    assert_eq!(
        stored
            .as_slice()
            .iter()
            .filter(|message| message.is_nudge())
            .count(),
        view.iter().filter(|message| message.is_nudge()).count(),
        "the store reads the same nudges back"
    );
    assert!(
        stored.as_slice().iter().any(|message| {
            message.is_nudge()
                && text_blocks(message)
                    .iter()
                    .any(|text| text.contains("actually, this"))
        }),
        "with the person's words as the person's, behind the nudge: {:?}",
        stored.as_slice()
    );
}

/// Nothing had streamed when the interrupt landed, so there is no answer to put the message
/// after: it joins the prompt that was cut, and the log still ends on that one appended
/// opening.
#[tokio::test]
async fn an_interrupt_before_the_provider_answers_joins_the_prompt_it_cut() {
    let (agent, provider, store, session_id, _recorder) = agent_with_session(vec![
        vec![
            MockEvent::Sleep { ms: 5000 },
            MockEvent::Text {
                text: "late".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::EndTurn,
            },
        ],
        text_round("carrying on"),
    ])
    .await;
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "actually, this",
        std::time::Duration::from_millis(300),
    );
    let started = std::time::Instant::now();
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs on");
    let item_id = enqueued.await.expect("enqueued");
    assert!(started.elapsed() < std::time::Duration::from_secs(3));

    let conversation = messages.as_slice();
    assert_eq!(
        conversation.len(),
        2,
        "the joined prompt and the answer: {conversation:?}"
    );
    let joined = text_blocks(&conversation[0]);
    assert_eq!(joined.len(), 2, "{:?}", conversation[0]);
    assert_eq!(joined[0], "work");
    assert!(
        joined[1].contains("while you were working]\nactually, this"),
        "{}",
        joined[1]
    );
    let requests = provider.streams();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1]
            .messages
            .last()
            .map(|message| text_blocks(message)),
        Some(joined.clone())
    );
    let stored = store.load_events(session_id).await.expect("events");
    assert!(
        matches!(
            stored.as_slice(),
            [
                meka_base::conversation::Event::Append(_),
                meka_base::conversation::Event::Repair {
                    replaced_count: 1,
                    messages
                },
                meka_base::conversation::Event::Append(_),
                meka_base::conversation::Event::Append(_),
            ] if messages.is_empty()
        ),
        "the prompt was taken back and put again with the message: {stored:?}"
    );
    assert_eq!(
        store
            .inbox_store()
            .get(item_id)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Delivered
    );
}

/// Events that enqueue an interrupt for their session the moment the event a test waits for
/// is told, as a message that arrives while a reply streams.
struct InterruptsAt {
    store: Store,
    session_id: Uuid,
    awaited: fn(&EngineEvent) -> bool,
    body: &'static str,
}

#[async_trait::async_trait]
impl meka_base::ports::Events for InterruptsAt {
    async fn emit(&self, event: EngineEvent) {
        if (self.awaited)(&event) {
            self.store
                .inbox_store()
                .enqueue(
                    NewInboxItem::from_parts(
                        self.session_id,
                        InboxClass::Interrupt,
                        Some("test".to_string()),
                        self.body,
                    )
                    .expect("item"),
                )
                .await
                .expect("enqueue");
        }
    }

    fn may_retry_silently(&self) -> bool {
        true
    }
}

/// A reply an interrupt cut before it held words is recorded and left out of the context, and
/// the message joins the prompt. The history still shows the reply where it was said, as it
/// shows one a stop or a failed stream cut: the joined prompt takes the place of the prompt's
/// own row alone.
#[tokio::test(start_paused = true)]
async fn a_reply_cut_by_an_interrupt_that_joined_the_prompt_stays_in_the_history() {
    let gate = CancellationToken::new();
    let (mut agent, _provider, store, session_id, _recorder) = agent_with_session(vec![
        a_reply_with_a_call_then(MockEvent::Hold { gate: gate.clone() }),
        text_round("carrying on with your message"),
    ])
    .await;
    agent.cells.events = Arc::new(InterruptsAt {
        store: store.clone(),
        session_id,
        awaited: |event| matches!(event, EngineEvent::ThinkingDelta(_)),
        body: "stop, do this instead",
    });
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs on");
    let replies = recorded_replies(&store, session_id).await;
    let (cut, record) = replies.first().expect("the cut reply is recorded");
    assert_eq!(
        record.as_ref().and_then(|record| record.cut),
        Some(meka_base::conversation::ReplyCut::Interrupted),
        "precondition: the first reply on record is the one the interrupt cut"
    );
    let history = store
        .history_messages(session_id)
        .await
        .expect("the history");
    let texts: Vec<Vec<&str>> = history.iter().map(text_blocks).collect();
    assert_eq!(
        history.iter().filter(|message| *message == cut).count(),
        1,
        "the history holds the reply the interrupt cut: {texts:?}"
    );
    assert_eq!(
        history.len(),
        3,
        "the cut reply, the joined prompt and the answer: {texts:?}"
    );
}

/// An interrupt whose prompt cannot be saved puts back the outcomes it claimed with the
/// interrupt: no message carries them, so a later turn reads them, where otherwise nothing
/// would.
#[tokio::test]
async fn an_interrupt_that_cannot_save_its_prompt_puts_its_outcomes_back() {
    let (mut agent, _provider, store, session_id, _recorder) = agent_with_session(vec![
        vec![
            MockEvent::Sleep { ms: 5000 },
            MockEvent::Text {
                text: "late".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::EndTurn,
            },
        ],
        text_round("carrying on"),
    ])
    .await;
    agent.enable_background_for_test(2);
    let task = meka_base::task::BackgroundTask {
        id: uuid::Uuid::new_v4().to_string(),
        session_id,
        tool: "shell_execute".to_string(),
        label: "cargo test".to_string(),
        status: meka_base::task::TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    let background = store.background_store();
    background
        .start_background_task(&task)
        .await
        .expect("start");
    background
        .finish_background_task(
            &task.id,
            meka_base::task::TaskStatus::Completed,
            Some("42 passed".to_string()),
            None,
        )
        .await
        .expect("finish");
    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_the_prompt BEFORE INSERT ON messages \
                 WHEN NEW.content LIKE '%unsavable prompt%' \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .await;
    let _enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "actually, this",
        std::time::Duration::from_millis(300),
    );
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("unsavable prompt".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await;
    assert!(outcome.is_err(), "the prompt cannot be saved: {outcome:?}");
    let undelivered = background
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("tasks");
    assert_eq!(undelivered.len(), 1, "the outcome is offered again");
}

/// A finished task's outcome, read for a turn to carry, as a session reads the outcomes ready.
async fn claimed_outcome(store: &Store, session_id: Uuid) -> Vec<meka_base::task::BackgroundTask> {
    let task = meka_base::task::BackgroundTask {
        id: uuid::Uuid::new_v4().to_string(),
        session_id,
        tool: "shell_execute".to_string(),
        label: "cargo test".to_string(),
        status: meka_base::task::TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    let background = store.background_store();
    background
        .start_background_task(&task)
        .await
        .expect("start");
    background
        .finish_background_task(
            &task.id,
            meka_base::task::TaskStatus::Completed,
            Some("42 passed".to_string()),
            None,
        )
        .await
        .expect("finish");
    let mut ready = background
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("the outcomes ready");
    ready.retain(|ready| ready.id == task.id);
    assert_eq!(ready.len(), 1, "ready");
    ready
}

/// A turn refused before it opens, here for a history holding an image on a profile without
/// vision, puts back the outcomes it was to carry, so a turn that can carry them reads them.
#[tokio::test]
async fn a_turn_refused_before_it_opens_puts_its_outcomes_back() {
    let (mut agent, provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("seen")]).await;
    agent.enable_background_for_test(2);
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("a profile that reads images runs the turn");
    agent.set_provider(meka_provider::ResolvedProfile {
        provider: provider.clone(),
        profile: "text-only".to_string(),
        context_window: 200_000,
        vision: false,
        max_output_tokens: None,
    });
    let claimed = claimed_outcome(&store, session_id).await;
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::outcomes(claimed),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("refused for the history's image");
    let undelivered = store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("tasks");
    assert_eq!(undelivered.len(), 1, "the outcome is offered again");
}

/// A turn that fails with its prompt unsaved, and cannot save it on the way out either, puts
/// back the outcomes the prompt carries: no stored message holds them.
#[tokio::test]
async fn a_failed_turn_whose_prompt_cannot_be_saved_puts_its_outcomes_back() {
    let (mut agent, _provider, store, session_id, _recorder) =
        agent_with_session(vec![vec![MockEvent::Fail {
            message: "the provider broke".to_string(),
        }]])
        .await;
    agent.enable_background_for_test(2);
    let claimed = claimed_outcome(&store, session_id).await;
    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_the_prompt BEFORE INSERT ON messages \
                 WHEN NEW.content LIKE '%unsavable prompt%' \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("unsavable prompt".to_string(), Vec::new())
                .expect("a prompt")
                .riding(claimed),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the provider fails");
    let undelivered = store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("tasks");
    assert_eq!(undelivered.len(), 1, "the outcome is offered again");
}

/// The blocking path has nothing partial to keep, so a whole reply still being generated is
/// dropped and the turn goes on as the streaming path does when nothing had streamed.
#[tokio::test]
async fn an_interrupt_drops_a_blocking_reply_still_being_generated_and_goes_on() {
    let (mut agent, provider, store, session_id, _recorder) = agent_with_session(vec![
        vec![
            MockEvent::Sleep { ms: 3000 },
            MockEvent::Text {
                text: "never delivered".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::EndTurn,
            },
        ],
        text_round("carrying on"),
    ])
    .await;
    agent.options.streaming = false;
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "now",
        std::time::Duration::from_millis(50),
    );
    let started = std::time::Instant::now();
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs on");
    enqueued.await.expect("enqueued");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(provider.completions().len(), 2);
    assert_eq!(messages.len(), 2);
    assert_eq!(text_blocks(&messages.as_slice()[0]).len(), 2);
    assert_eq!(messages.as_slice()[1].text_content(), "carrying on");
}

/// A tool is never cut: an interrupt that lands while one runs is read at the boundary after
/// its results, exactly as a steer is.
#[tokio::test]
async fn an_interrupt_during_a_tool_round_waits_for_its_results() {
    let (agent, provider, store) = agent_that_enqueues_while_running(
        a_tool_round_then_done(),
        InboxClass::Interrupt,
        "faster, please",
    )
    .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let requests = provider.streams();
    assert_eq!(requests.len(), 2, "the tool round and the request after it");
    let boundary = requests[1]
        .messages
        .last()
        .expect("the second request ends on the round's results");
    assert!(
        matches!(
            boundary.content.first(),
            Some(ContentBlock::ToolResult { .. })
        ),
        "the results lead the message: {boundary:?}"
    );
    let injected = text_blocks(boundary);
    assert_eq!(injected.len(), 1, "{boundary:?}");
    assert!(
        injected[0].contains("while you were working]\nfaster, please"),
        "{}",
        injected[0]
    );
    let session_id = agent.session_id().expect("the turn created a session");
    assert!(
        store
            .inbox_store()
            .list_open(session_id)
            .await
            .expect("list")
            .is_empty()
    );
    let stored = store.load_events(session_id).await.expect("events");
    assert!(
        stored
            .iter()
            .all(|event| matches!(event, meka_base::conversation::Event::Append(_))),
        "nothing was cut or taken back: {stored:?}"
    );
}

/// A driver-opened turn cut before the provider accepted anything still withdraws its prompt
/// when it then fails, and the interrupt that joined the prompt is offered again with it.
#[tokio::test]
async fn a_withdrawn_prompt_takes_the_interrupt_that_joined_it_back_too() {
    let (agent, _provider, store, session_id, _recorder) = agent_with_session(vec![
        vec![
            MockEvent::Sleep { ms: 5000 },
            MockEvent::Text {
                text: "late".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::EndTurn,
            },
        ],
        vec![MockEvent::Fail {
            message: "provider down".to_string(),
        }],
    ])
    .await;
    let inbox = store.inbox_store();
    let opener = inbox
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Steer,
                Some("test".to_string()),
                "hello?",
            )
            .expect("item"),
        )
        .await
        .expect("enqueue")
        .id;
    let waiting = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "and this",
        std::time::Duration::from_millis(300),
    );
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(waiting)
                .expect("items")
                .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await;
    let interrupt = enqueued.await.expect("enqueued");
    assert!(outcome.is_err(), "the provider rejected: {outcome:?}");
    assert_eq!(messages.len(), 0, "the prompt was withdrawn");
    for id in [opener, interrupt] {
        let item = inbox.get(id).await.expect("get").expect("row");
        assert_eq!(item.state(), InboxState::Pending, "{item:?}");
        assert_eq!(
            item.attempts, 0,
            "counted by the driver, not the withdrawal"
        );
    }
    let events = store.load_events(session_id).await.expect("events");
    assert!(
        matches!(
            events.last(),
            Some(meka_base::conversation::Event::Repair {
                replaced_count: 1,
                messages,
            }) if messages.is_empty()
        ),
        "{events:?}"
    );
}

/// An outcome an interrupt lands on a withdrawable prompt keeps the prompt when the turn then
/// fails: the row is stamped, so the message is the report's only copy, and the item that
/// joined with it rides the kept prompt rather than being offered again.
#[tokio::test]
async fn a_prompt_an_interrupt_landed_an_outcome_on_is_kept_when_the_turn_fails() {
    use meka_base::task::{BackgroundTask, TaskStatus};
    let (mut agent, _provider, store, session_id, _recorder) = agent_with_session(vec![
        vec![
            MockEvent::Sleep { ms: 5000 },
            MockEvent::Text {
                text: "late".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::EndTurn,
            },
        ],
        vec![MockEvent::Fail {
            message: "provider down".to_string(),
        }],
    ])
    .await;
    agent.enable_background_for_test(2);
    let background = store.background_store();
    let task = BackgroundTask {
        id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
        session_id,
        tool: "shell_execute".to_string(),
        label: "cargo test".to_string(),
        status: TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: chrono::Utc::now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    background
        .start_background_task(&task)
        .await
        .expect("start");
    background
        .finish_background_task(
            &task.id,
            TaskStatus::Completed,
            Some("42 passed".to_string()),
            None,
        )
        .await
        .expect("finish");
    let inbox = store.inbox_store();
    inbox
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Steer,
                Some("test".to_string()),
                "hello?",
            )
            .expect("item"),
        )
        .await
        .expect("enqueue");
    let waiting = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "and this",
        std::time::Duration::from_millis(300),
    );
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(waiting)
                .expect("items")
                .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await;
    let interrupt = enqueued.await.expect("enqueued");
    assert!(outcome.is_err(), "the provider rejected: {outcome:?}");
    assert_eq!(
        messages.len(),
        1,
        "the prompt is kept: {:?}",
        messages.as_slice()
    );
    let prompt = &messages.as_slice()[0];
    assert!(
        text_blocks(prompt)
            .iter()
            .any(|text| text.contains("42 passed")),
        "the report rides the kept prompt: {prompt:?}"
    );
    assert!(
        background
            .list_undelivered_background_tasks(session_id)
            .await
            .expect("list")
            .is_empty(),
        "the row stays stamped"
    );
    let item = inbox.get(interrupt).await.expect("get").expect("row");
    assert_eq!(
        item.state(),
        InboxState::Appended,
        "the item rides the kept prompt: {item:?}"
    );
    let events = store.load_events(session_id).await.expect("events");
    assert!(
        matches!(
            events.last(),
            Some(meka_base::conversation::Event::Append(message))
                if text_blocks(message).iter().any(|text| text.contains("42 passed"))
        ),
        "the kept prompt is the log's end: {events:?}"
    );
}

/// A turn opened on items that were all withdrawn while it started has nothing to say, and
/// says nothing: no message, no request, no row.
#[tokio::test]
async fn a_turn_whose_items_were_all_withdrawn_while_it_started_sends_nothing() {
    let (agent, provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("unreachable")]).await;
    let inbox = store.inbox_store();
    let id = inbox
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Steer,
                Some("test".to_string()),
                "never mind",
            )
            .expect("item"),
        )
        .await
        .expect("enqueue")
        .id;
    let waiting = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    // Between the driver's read and the turn's own: the window a DELETE can land in.
    inbox.withdraw(id, None, None).await.expect("withdraw");
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(waiting)
                .expect("items")
                .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await;
    assert!(
        matches!(outcome, Err(MekaError::EmptyPrompt)),
        "{outcome:?}"
    );
    assert_eq!(messages.len(), 0);
    assert!(provider.streams().is_empty(), "no request went out");
    assert!(
        store
            .load_events(session_id)
            .await
            .expect("events")
            .is_empty()
    );
}

/// A turn is told ended last, after everything it says, the withdrawal of a prompt it took back
/// included.
#[tokio::test]
async fn a_turn_is_told_ended_after_everything_it_says() {
    let (agent, _provider, _store, _session_id, recorder) =
        agent_with_session(vec![vec![MockEvent::Fail {
            message: "the gateway broke".to_string(),
        }]])
        .await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new())
                .expect("a prompt")
                .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the provider failed");
    let events = recorder.events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::PromptWithdrawn)),
        "precondition: the prompt was taken back: {events:?}"
    );
    assert!(
        matches!(events.last(), Some(EngineEvent::TurnEnded { .. })),
        "{events:?}"
    );
}

/// A profile with `vision` off is refused a turn over a history that holds an image before
/// any request leaves, with the remedy, and the same history runs again on a profile that
/// reads images.
#[tokio::test]
async fn a_profile_without_vision_is_refused_a_turn_over_a_history_with_images() {
    use meka_provider::mock::MockStopReason;
    let answer = |text: &str| {
        vec![
            MockEvent::Text {
                text: text.to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]
    };
    let (agent, provider, store, session_id, _recorder) =
        agent_with_session(vec![answer("seen"), answer("seen again")]).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("a profile that reads images runs the turn");
    let events_before = store.load_events(session_id).await.expect("events").len();

    let text_only = |vision: bool| meka_provider::ResolvedProfile {
        provider: provider.clone(),
        profile: "text-only".to_string(),
        context_window: 200_000,
        vision,
        max_output_tokens: None,
    };
    agent.set_provider(text_only(false));
    let refused = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("and now?".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("a profile without vision is refused the history's image");
    assert!(
        matches!(&refused, MekaError::Config(message) if message.contains("'text-only' does not read images") && message.contains("1 image;")),
        "{refused}"
    );
    assert_eq!(provider.streams().len(), 1, "no request went out");
    assert_eq!(
        store.load_events(session_id).await.expect("events").len(),
        events_before,
        "the refusal leaves no trace"
    );

    agent.set_provider(text_only(true));
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("and now?".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("a profile that reads images runs the same history");
    assert_eq!(provider.streams().len(), 2);
}

/// A repair riding a request an interrupt cut was never judged, so the tier is tried again on
/// the next refusal rather than skipped for the one after, which destroys more.
#[tokio::test]
async fn an_interrupt_does_not_spend_the_degrade_tier_it_cut() {
    use meka_provider::mock::MockStopReason;
    let (agent, provider, store, session_id, _recorder) = agent_with_session(vec![
        // Refused: the attachments tier strips the image and retries.
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        // The retry, cut by an interrupt before it answers.
        vec![
            MockEvent::Sleep { ms: 5000 },
            MockEvent::Text {
                text: "late".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        // Refused again: only the attachments tier has anything to remove here, so a walk
        // that had moved past it would fail the turn.
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        text_round("I could not see that image."),
    ])
    .await;
    let enqueued = enqueue_later(
        &store,
        session_id,
        InboxClass::Interrupt,
        "also, hurry",
        std::time::Duration::from_millis(300),
    );
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await;
    enqueued.await.expect("enqueued");
    assert!(
        matches!(
            outcome,
            Ok(TurnOutcome {
                stop_reason: StopReason::EndTurn,
                ..
            })
        ),
        "the tier the cut put back is spent on the next refusal, and the turn gets through: \
             {outcome:?}"
    );
    assert_eq!(provider.streams().len(), 4);
    let user = &messages.as_slice()[0];
    assert!(
        user.content
            .iter()
            .all(|block| !matches!(block, ContentBlock::Image { .. })),
        "the refused image is gone, replaced once: {user:?}"
    );
    assert!(
        text_blocks(user)
            .iter()
            .any(|text| text.contains("while you were working]\nalso, hurry")),
        "and the message that cut the retry rode the prompt: {user:?}"
    );
}

/// The text that streamed before the connection died is kept: it was on screen, and losing it
/// from the conversation and the store makes the user re-ask for what they had already read.
#[tokio::test]
async fn a_mid_stream_failure_keeps_the_text_that_had_arrived() {
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Text {
            text: "the first half".to_string(),
        },
        MockEvent::FailStream {
            message: "connection reset".to_string(),
        },
    ]]));
    let (agent, store) = agent_for_test(provider as Arc<dyn Provider>).await;
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await;
    assert!(
        matches!(outcome, Err(MekaError::StreamError(_))),
        "the failure is still reported: {outcome:?}"
    );
    let last = messages.as_slice().last().expect("the partial answer");
    assert_eq!(last.role, Role::Assistant);
    assert_eq!(last.text_content(), "the first half");
    let stored = store
        .load_events(agent.session_id().expect("the turn created the session"))
        .await
        .expect("load");
    assert!(
        stored.iter().any(|event| matches!(
            event,
            meka_base::conversation::Event::Append(message) if message.text_content() == "the first half"
        )),
        "and it is in the store, so a resume shows it: {stored:?}"
    );
}

use std::sync::Arc;

use meka_base::{
    conversation::{Conversation, Message, Role},
    error::MekaError,
};
use meka_provider::{
    Provider,
    mock::{MockEvent, MockProvider},
};

use super::PromptRetention;
use crate::tests::agent_at_for_test;

fn unreachable_provider(rounds: usize) -> Arc<MockProvider> {
    Arc::new(MockProvider::from_rounds(
        (0..rounds)
            .map(|_| {
                vec![MockEvent::Fail {
                    message: "error sending request: connection refused".to_string(),
                }]
            })
            .collect(),
    ))
}

/// The case this exists for: Meka up, provider unreachable, a schedule firing on its
/// interval for the length of the outage. Each fire persists its prompt before the call and
/// then fails, so without withdrawal the conversation collects one unanswered message per fire.
#[tokio::test]
async fn a_provider_outage_leaves_no_residue_from_scheduled_fires() {
    let (agent, store) = agent_for_test(unreachable_provider(12)).await;
    let mut messages = Conversation::new();

    for _ in 0..12 {
        agent
            .run_turn(
                &mut messages,
                crate::TurnInput::from_parts(
                    "[Schedule 7f3a1b2c fired] check the news".to_string(),
                    Vec::new(),
                )
                .expect("a prompt")
                .retaining(PromptRetention::Withdraw),
                crate::TurnCancellation::new(),
            )
            .await
            .expect_err("the provider is unreachable");
    }

    assert!(
        messages.is_empty(),
        "a day of failed fires must not accumulate: {:?}",
        messages.as_slice()
    );
    // And the withdrawal reached disk, so resuming the session does not bring them back.
    let session_id = agent
        .session_id()
        .expect("the first turn created the session");
    let events = store.load_events(session_id).await.expect("load events");
    assert!(
        Conversation::from_events(events).is_empty(),
        "the materialized view is empty after a reload too"
    );
}

/// A `Keep` prompt survives a failed turn, in the conversation and on disk.
///
/// `Keep` exists because the prompt may carry something that exists nowhere else: a
/// background outcome, whose row is stamped delivered before the turn starts and is never
/// handed out again. A failed turn that discards it therefore destroys the only copy, and the
/// user's retry finds nothing left to retry with.
///
/// This covers the ordinary failure, where the eager persist succeeded and the withdrawal arm
/// must decline to fire. The `!user_saved` arm beside it is covered by
/// `a_kept_prompt_survives_a_turn_whose_store_could_not_persist_it`.
#[tokio::test]
async fn a_kept_prompt_survives_a_failed_turn() {
    let (agent, store) = agent_for_test(unreachable_provider(1)).await;
    let mut messages = Conversation::new();

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts(
                "[Background task reporting] 7f3a1c22 was canceled after 11s.".to_string(),
                Vec::new(),
            )
            .expect("a prompt")
            .retaining(PromptRetention::Keep),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the provider is unreachable");

    assert!(
        messages
            .as_slice()
            .iter()
            .any(|message| format!("{message:?}").contains("was canceled")),
        "the outcome must still be in the conversation: {:?}",
        messages.as_slice()
    );
    let session_id = agent
        .session_id()
        .expect("the first turn created the session");
    let events = store.load_events(session_id).await.expect("load events");
    assert!(
        !Conversation::from_events(events).is_empty(),
        "and on disk, so a resume still carries it"
    );
}

/// A `Keep` prompt survives a failed turn whose *store* failed too.
///
/// This is the arm the sibling above cannot reach: `pop_unsaved` runs only when the eager
/// persist failed, so a healthy store never gets there, and popping would take out of the
/// conversation a report the model has read by then. `SQLITE_BUSY` with a second Meka on the
/// store is the ordinary way in.
///
/// The store is broken by dropping the table under a live connection, the same way
/// `a_turn_whose_store_breaks_does_not_announce_every_memory_as_deleted` does it: a real
/// failure on the real write path rather than a stub.
#[tokio::test]
async fn a_kept_prompt_survives_a_turn_whose_store_could_not_persist_it() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let (agent, store) = agent_at_for_test(unreachable_provider(1), &path).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();

    // Between creating the session and running the turn, so the session exists and only the
    // message write fails, which is exactly the state the arm is guarded on.
    rusqlite::Connection::open(&path)
        .expect("second connection")
        .execute_batch("DROP TABLE messages;")
        .expect("drop the table");

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts(
                "[Background task reporting] 7f3a1c22 was canceled after 11s.".to_string(),
                Vec::new(),
            )
            .expect("a prompt")
            .retaining(PromptRetention::Keep),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the provider is unreachable");

    assert!(
        messages
            .as_slice()
            .iter()
            .any(|message| format!("{message:?}").contains("was canceled")),
        "the outcome is the only copy there is, so a store that cannot hold it must not be a \
             reason to drop it as well: {:?}",
        messages.as_slice()
    );
}

/// Hide the store's `messages` table under a live connection, and put it back. The eager save
/// fails while it is hidden; every write after the restore succeeds, which is the sequence a
/// transient `SQLITE_BUSY` on the first write produces.
/// Wait until the provider has been asked `rounds` times. A test that hides the table
/// mid-turn keys on this rather than on a timer: every round's rows are on disk before the
/// next round is asked for, and a timer reads a slow runner's first round as a later one.
async fn provider_asked(provider: &MockProvider, rounds: usize) {
    while provider.streams().len() + provider.completions().len() < rounds {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

fn hide_messages_table(path: &std::path::Path, hidden: bool) {
    let statement = if hidden {
        "ALTER TABLE messages RENAME TO messages_hidden;"
    } else {
        "ALTER TABLE messages_hidden RENAME TO messages;"
    };
    rusqlite::Connection::open(path)
        .expect("second connection")
        .execute_batch(statement)
        .expect("rename the table");
}

/// The row order on disk after a turn whose prompt could not be saved eagerly and whose
/// stream then died with text on screen: the prompt first, then the partial answer. A partial
/// persisted ahead of the lazy prompt save would replay as an answer before its question, and
/// a `Withdraw` turn's `pop_unsaved` would take it out of memory in the prompt's place.
#[tokio::test]
async fn a_partial_answer_never_lands_on_disk_ahead_of_its_prompt() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Sleep { ms: 300 },
        MockEvent::Text {
            text: "the first half".to_string(),
        },
        MockEvent::FailStream {
            message: "connection reset".to_string(),
        },
    ]]));
    let (agent, store) = agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();

    hide_messages_table(&path, true);
    // Back once the round has been asked for: the eager prompt save has failed by then, and
    // the round's sleep holds the window open.
    let restore = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            provider_asked(&provider, 1).await;
            hide_messages_table(&path, false);
        }
    });

    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await;
    restore.await.expect("the table was restored");
    assert!(
        matches!(outcome, Err(MekaError::StreamError(_))),
        "the failure is still reported: {outcome:?}"
    );

    let stored: Vec<String> = store
        .load_events(session_id)
        .await
        .expect("load")
        .into_iter()
        .filter_map(|event| match event {
            meka_base::conversation::Event::Append(message) => Some(message.text_content()),
            _ => None,
        })
        .collect();
    let prompt_at = stored
        .iter()
        .position(|text| text.contains("hello"))
        .expect("the prompt reached disk once the store recovered");
    let partial_at = stored
        .iter()
        .position(|text| text == "the first half")
        .expect("the partial answer reached disk");
    assert!(
        prompt_at < partial_at,
        "the prompt must precede its answer on disk: {stored:?}"
    );
    assert_eq!(
        messages.as_slice().len(),
        stored.len(),
        "memory and disk describe the same conversation: {:?} vs {stored:?}",
        messages.as_slice()
    );
}

/// A compaction that runs inside the turn persists the prompt with its tail, so it counts as
/// the prompt's persist, or the lazy save on the 2xx writes a second copy after the boundary
/// whenever the eager one had failed.
#[tokio::test]
async fn a_compaction_inside_the_turn_counts_as_the_prompts_persist() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        // The summarizer, slowed so the store is back before the rewrite is persisted.
        vec![MockEvent::Sleep { ms: 300 }, MockEvent::Text {
            text: "summary".to_string(),
        }],
        vec![MockEvent::Text {
            text: "the answer".to_string(),
        }],
    ]));
    let (mut agent, store) =
        agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    agent.options.auto_compact = true;
    // Two prior messages of ~1000 estimated tokens each overrun 80% of this window, so the
    // proactive projection compacts before the first request.
    agent.set_context_window_for_test(2_000);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();
    let body = "x".repeat(4_000);
    messages.append(Message::user(format!("earlier {body}")));
    messages.append(Message {
        role: Role::Assistant,
        content: vec![meka_base::conversation::ContentBlock::Text {
            text: format!("earlier answer {body}"),
            provider_fields: None,
        }],
        provider_fields: None,
    });

    hide_messages_table(&path, true);
    // Back once the round has been asked for: the eager prompt save has failed by then, and
    // the round's sleep holds the window open.
    let restore = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            provider_asked(&provider, 1).await;
            hide_messages_table(&path, false);
        }
    });

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("the prompt".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn succeeds once the store is back");
    restore.await.expect("the table was restored");

    let events = store.load_events(session_id).await.expect("load");
    assert!(
        events.iter().any(|event| matches!(
            event,
            meka_base::conversation::Event::CompactBoundary { .. }
        )),
        "the proactive compaction ran: {events:?}"
    );
    let prompt_copies = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                meka_base::conversation::Event::Append(message)
                    if message.role == Role::User && message.text_content().contains("the prompt")
            )
        })
        .count();
    assert_eq!(
        prompt_copies, 1,
        "the prompt is on disk exactly once: {events:?}"
    );
    assert_eq!(
        Conversation::from_events(events).as_slice().len(),
        messages.as_slice().len(),
        "a replay of the store is the conversation in memory: {:?}",
        messages.as_slice()
    );
}

/// A compaction that runs inside the turn carries an opening no save of its own took to disk,
/// and with it the report the opening holds: the compaction's write delivers those outcomes, so
/// nothing reports them a second time.
#[tokio::test]
async fn a_compaction_that_carries_an_unsaved_opening_delivers_the_outcomes_it_reports() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        // The summarizer, slowed so the store is back before the rewrite is persisted.
        vec![MockEvent::Sleep { ms: 300 }, MockEvent::Text {
            text: "summary".to_string(),
        }],
        vec![MockEvent::Text {
            text: "the answer".to_string(),
        }],
    ]));
    let (mut agent, store) =
        agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    agent.options.auto_compact = true;
    // Two prior messages of ~1000 estimated tokens each overrun 80% of this window, so the
    // proactive projection compacts before the first request.
    agent.set_context_window_for_test(2_000);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();
    let body = "x".repeat(4_000);
    messages.append(Message::user(format!("earlier {body}")));
    messages.append(Message {
        role: Role::Assistant,
        content: vec![meka_base::conversation::ContentBlock::Text {
            text: format!("earlier answer {body}"),
            provider_fields: None,
        }],
        provider_fields: None,
    });
    let riding = claimed_outcome(&store, session_id).await;
    let task = riding[0].id.clone();

    hide_messages_table(&path, true);
    // Back once the round has been asked for: the eager prompt save has failed by then, and
    // the round's sleep holds the window open.
    let restore = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            provider_asked(&provider, 1).await;
            hide_messages_table(&path, false);
        }
    });

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("the prompt".to_string(), Vec::new())
                .expect("a prompt")
                .riding(riding),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn succeeds once the store is back");
    restore.await.expect("the table was restored");

    let events = store.load_events(session_id).await.expect("load");
    assert!(
        events.iter().any(|event| matches!(
            event,
            meka_base::conversation::Event::CompactBoundary { .. }
        )),
        "precondition: the proactive compaction ran: {events:?}"
    );
    let row = store
        .background_store()
        .background_task_by_id(&task)
        .await
        .expect("read")
        .expect("the task");
    assert!(
        row.delivered_at.is_some(),
        "delivered by the write that carried its report to disk: {row:?}"
    );
    assert_eq!(
        provider.streams().len() + provider.completions().len(),
        2,
        "the summarizer and one answer: nothing was reported a second time"
    );
}

/// A conversation long enough to compact, each message near a thousand estimated tokens.
fn two_long_messages() -> Conversation {
    let mut messages = Conversation::new();
    let body = "x".repeat(4_000);
    messages.append(Message::user(format!("earlier {body}")));
    messages.append(Message {
        role: Role::Assistant,
        content: vec![meka_base::conversation::ContentBlock::Text {
            text: format!("earlier answer {body}"),
            provider_fields: None,
        }],
        provider_fields: None,
    });
    messages
}

/// An item of `session_id`'s inbox that says "a word taken back", waiting for a turn.
async fn an_item_that_waits(store: &Store, session_id: uuid::Uuid) -> uuid::Uuid {
    store
        .inbox_store()
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Followup,
                Some("a peer".to_string()),
                "a word taken back",
            )
            .expect("an item"),
        )
        .await
        .expect("left")
        .id
}

/// Put the store's `messages` table back and take `item` back, once the provider has been asked
/// `rounds` times: the eager save of the opening has failed by then, and the request the
/// provider is slow to answer holds the window open.
fn taking_back_once_asked(
    path: &std::path::Path,
    provider: &Arc<MockProvider>,
    store: &Store,
    item: uuid::Uuid,
    rounds: usize,
) -> tokio::task::JoinHandle<meka_store::inbox::Withdrawal> {
    tokio::spawn({
        let path = path.to_path_buf();
        let provider = Arc::clone(provider);
        let store = store.clone();
        async move {
            provider_asked(&provider, rounds).await;
            hide_messages_table(&path, false);
            store
                .inbox_store()
                .withdraw(item, None, None)
                .await
                .expect("the withdrawal")
        }
    })
}

/// Whether the context `store` holds for `session_id` says `words`.
async fn the_stored_context_says(store: &Store, session_id: uuid::Uuid, words: &str) -> bool {
    format!(
        "{:?}",
        store
            .load_conversation(session_id)
            .await
            .expect("the conversation")
            .conversation
            .as_slice()
    )
    .contains(words)
}

/// An opening whose eager save failed is carried to disk by the compaction that runs ahead of
/// the turn's first request. An item taken back while the summary is written, a withdrawal
/// answered as made, is left out of the opening the compaction keeps: the words beside it are
/// kept, the request that follows does not carry the item, and the item stays withdrawn with no
/// stamp beside the withdrawal.
#[tokio::test]
async fn an_item_taken_back_while_a_compaction_carries_its_unsaved_opening_is_not_carried() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        // The summarizer, slowed so the withdrawal lands before the rewrite is persisted.
        vec![MockEvent::Sleep { ms: 300 }, MockEvent::Text {
            text: "summary".to_string(),
        }],
        vec![MockEvent::Text {
            text: "the answer".to_string(),
        }],
    ]));
    let (mut agent, store) =
        agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    agent.options.auto_compact = true;
    // The two prior messages overrun 80% of this window, so the proactive projection compacts
    // before the first request.
    agent.set_context_window_for_test(2_000);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = two_long_messages();
    let item = an_item_that_waits(&store, session_id).await;

    hide_messages_table(&path, true);
    let withdrawal = taking_back_once_asked(&path, &provider, &store, item, 1);
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("the prompt".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn succeeds once the store is back");
    let answered = withdrawal.await.expect("the withdrawal ran");
    assert!(
        matches!(answered, meka_store::inbox::Withdrawal::Withdrawn(_)),
        "the withdrawal was answered as made: {answered:?}"
    );
    let events = store.load_events(session_id).await.expect("load");
    assert!(
        events.iter().any(|event| matches!(
            event,
            meka_base::conversation::Event::CompactBoundary { .. }
        )),
        "the proactive compaction ran: {events:?}"
    );
    // The turn's own request, the last made, after the withdrawal was answered.
    let asked = provider.streams();
    let sent = format!("{:?}", asked.last().expect("asked").messages);
    assert!(sent.contains("the prompt"), "the words are kept: {sent}");
    assert!(!sent.contains("a word taken back"), "{sent}");
    assert!(!the_stored_context_says(&store, session_id, "a word taken back").await);
    assert!(the_stored_context_says(&store, session_id, "the prompt").await);
    let row = store
        .inbox_store()
        .get(item)
        .await
        .expect("read")
        .expect("the item");
    assert_eq!(
        (row.state(), row.appended_at, row.delivered_at),
        (meka_base::inbox::InboxState::Withdrawn, None, None)
    );
}

/// An opening that carries one item and nothing else, its eager save failed, is left with
/// nothing to say once the item is taken back while the compaction ahead of its first request
/// writes its summary. The compaction writes nothing and is on record as stopped, no request is
/// made for the opening, and the turn ends as one that opened on nothing, its opening out of
/// memory and in no row.
#[tokio::test]
async fn an_unsaved_opening_whose_only_item_is_taken_back_under_a_compaction_opens_on_nothing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::Sleep { ms: 300 }, MockEvent::Text {
            text: "summary".to_string(),
        }],
        vec![MockEvent::Text {
            text: "never asked".to_string(),
        }],
    ]));
    let (mut agent, store) =
        agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    agent.options.auto_compact = true;
    agent.set_context_window_for_test(2_000);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = two_long_messages();
    let before = messages.as_slice().len();
    let item = an_item_that_waits(&store, session_id).await;
    let waiting = store
        .inbox_store()
        .take_pending(session_id, &[], store.clock().now())
        .await
        .expect("the items that wait");

    hide_messages_table(&path, true);
    let withdrawal = taking_back_once_asked(&path, &provider, &store, item, 1);
    let ended = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(waiting)
                .expect("an item to open on")
                .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await;
    withdrawal.await.expect("the withdrawal ran");
    assert!(
        matches!(ended, Err(MekaError::EmptyPrompt)),
        "the turn opened on nothing: {ended:?}"
    );
    assert_eq!(
        provider.streams().len() + provider.completions().len(),
        1,
        "the summarizer alone was asked"
    );
    assert_eq!(messages.as_slice().len(), before, "the opening left memory");
    let events = store.load_events(session_id).await.expect("load");
    assert!(
        !events.iter().any(|event| matches!(
            event,
            meka_base::conversation::Event::CompactBoundary { .. }
        )),
        "no compaction was written for it: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            meka_base::conversation::Event::CompactionFailed(given_up) if given_up.error.is_none()
        )),
        "the compaction is on record as stopped, with no failure: {events:?}"
    );
    assert!(!the_stored_context_says(&store, session_id, "a word taken back").await);
}

/// The same under the compaction a provider's overflow sets going, for an opening that is kept if
/// unanswered: its one item is taken back while the emergency summary is written, and the turn
/// ends as one that opened on nothing, not as an overflow, with no request made again and the
/// opening saved by nothing.
#[tokio::test]
async fn an_unsaved_opening_whose_only_item_is_taken_back_under_an_overflow_opens_on_nothing() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        // The turn's first request: too large.
        vec![MockEvent::FailContextOverflow {
            message: "prompt is too long: 250000 tokens > 200000 maximum".to_string(),
        }],
        // The emergency summarizer, slowed so the withdrawal lands while it writes.
        vec![MockEvent::Sleep { ms: 300 }, MockEvent::Text {
            text: "summary".to_string(),
        }],
        vec![MockEvent::Text {
            text: "never asked".to_string(),
        }],
    ]));
    let (mut agent, store) =
        agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    agent.options.auto_compact = true;
    // Wide enough that nothing compacts ahead of the request.
    agent.set_context_window_for_test(200_000);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();
    for round in 0..4 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message::assistant_text(format!("answer {round}")));
    }
    let before = messages.as_slice().len();
    let item = an_item_that_waits(&store, session_id).await;
    let waiting = store
        .inbox_store()
        .take_pending(session_id, &[], store.clock().now())
        .await
        .expect("the items that wait");

    hide_messages_table(&path, true);
    let withdrawal = taking_back_once_asked(&path, &provider, &store, item, 2);
    let ended = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(waiting).expect("an item to open on"),
            crate::TurnCancellation::new(),
        )
        .await;
    withdrawal.await.expect("the withdrawal ran");
    assert!(
        matches!(ended, Err(MekaError::EmptyPrompt)),
        "the turn opened on nothing: {ended:?}"
    );
    assert_eq!(
        provider.streams().len() + provider.completions().len(),
        2,
        "the request that overflowed and the summarizer, and no request after them"
    );
    assert_eq!(messages.as_slice().len(), before, "the opening left memory");
    assert!(!the_stored_context_says(&store, session_id, "a word taken back").await);
}

/// Every door of a whole read, driven through the loop: the read tool's gauge is the agent's
/// own cells, so the usage the provider just reported is what the read is sized against; the
/// dispatcher records the reply as sized; the spill pass leaves it inline; and the next
/// measurement clears the reservation.
async fn run_a_whole_read(
    entry: &str,
    usage_before_the_read: u64,
    usage_after: u64,
) -> (Agent, Store, Conversation, Uuid) {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Usage {
                input_tokens: usage_before_the_read,
            },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "scratchpad_read".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "big"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![
            MockEvent::Usage {
                input_tokens: usage_after,
            },
            MockEvent::Text {
                text: "done".to_string(),
            },
        ],
    ]));
    let (mut agent, store) = agent_with_registry_for_test(
        provider as Arc<dyn Provider>,
        meka_tools::ToolRegistry::for_test(Vec::new()),
    )
    .await;
    agent.options.auto_compact = true;
    agent.set_context_window_for_test(200_000);
    // The production registry over the agent's own cells, which is where the read tool's
    // gauge comes from.
    agent.tool_registry = meka_tools::ToolRegistry::build_default_for_test(
        &meka_tools::session::SessionMaterials {
            skills: meka_base::skills::SkillCache::disabled(),
            memories: meka_store::memory::MemoryStore::disabled(),
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        agent.cells(),
        &agent.options,
        meka_tools::subagent::no_children_for_test(),
    )
    .expect("registry");
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    store
        .save_scratchpad_entry(session_id, "big", entry)
        .await
        .expect("save");

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("read it".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn");
    (agent, store, messages, session_id)
}

fn the_read_reply(messages: &Conversation) -> String {
    messages
        .as_slice()
        .iter()
        .flat_map(|message| message.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } if tool_use_id == "call-1" => Some(ContentBlock::tool_result_text_content(content)),
            _ => None,
        })
        .expect("the read was answered")
}

#[tokio::test]
async fn a_whole_read_of_a_spilled_output_reaches_the_model_intact() {
    // 10k of 200k used: 150k tokens of headroom, far more than the 100 KB asked for.
    let (_agent, store, messages, session_id) =
        run_a_whole_read(&"x".repeat(100_000), 10_000, 40_000).await;
    let reply = the_read_reply(&messages);
    assert!(
        reply.starts_with(&"x".repeat(100_000)),
        "the whole entry, not a preview: {}",
        &reply[..reply.len().min(200)]
    );
    assert!(reply.ends_with("(showing lines 1-1 of 1)"), "{reply}");
    let entries = store
        .list_scratchpad_entries(session_id)
        .await
        .expect("list");
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        vec!["big"],
        "the reply was not spilled into a second copy"
    );
}

#[tokio::test]
async fn a_whole_read_is_cut_to_the_agents_own_gauge_and_a_measurement_clears_it() {
    // 120k of 200k used against a ceiling at 160k: 40k tokens of room, which under the bound
    // is 404 whole lines of 99 digits and four digits of the next, above the inline floor;
    // the cut moves back to the end of line 404.
    let entry = format!("{}\n", "7".repeat(99)).repeat(1000);
    let (agent, store, messages, session_id) = run_a_whole_read(&entry, 120_000, 160_000).await;
    let reply = the_read_reply(&messages);
    assert!(
        reply.ends_with(
            "(showing lines 1-404 of 1000, cut to what fits in the context window now; \
                 continue from line 405)"
        ),
        "{}",
        &reply[reply.len() - 200..]
    );
    assert_eq!(
        agent
            .cells()
            .context_reserved
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "the round's measurement carries what was reserved, so the reservation is spent"
    );
    assert_eq!(
        agent
            .cells()
            .context_tokens
            .load(std::sync::atomic::Ordering::Relaxed),
        160_000
    );
    assert_eq!(
        store.load_context_tokens(session_id).await.expect("load"),
        Some(160_000),
        "the row carries the last measurement, for the resume that seeds from it"
    );
}

/// A round's own measurement is checked against the ceiling before the next request, so a
/// tool loop overshoots the line by one round rather than by the whole loop. Each tool round
/// reports its usage; where a compaction is expected to follow, the summarizer's `complete`
/// call consumes a scripted round of its own, so the script carries one there.
async fn run_a_tool_loop(
    occupancy_before_the_turn: Option<u64>,
    usages: &[(u64, bool)],
) -> (Arc<MockProvider>, Conversation) {
    use meka_provider::mock::MockStopReason;

    let mut rounds = Vec::new();
    // An occupancy past the ceiling compacts at the turn's start, before any round: the
    // summarizer's round comes first in the script.
    if occupancy_before_the_turn.is_some() {
        rounds.push(text_round("the summary before the loop"));
    }
    for (index, (usage, compaction_follows)) in usages.iter().enumerate() {
        rounds.push(vec![
            MockEvent::Usage {
                input_tokens: *usage,
            },
            MockEvent::ToolUseStart {
                id: format!("call-{index}"),
                name: "does_not_exist".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]);
        if *compaction_follows {
            rounds.push(text_round("the summary"));
        }
    }
    rounds.push(text_round("done"));
    let provider = Arc::new(MockProvider::from_rounds(rounds));
    let (agent, _store) =
        agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    if let Some(occupancy) = occupancy_before_the_turn {
        agent.cells().record_context_tokens(occupancy);
    }
    // Enough history for the split to have a head to summarize.
    let mut messages = Conversation::new();
    for round in 0..4 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message::assistant_text(format!("answer {round}")));
    }
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    (provider, messages)
}

#[tokio::test]
async fn a_round_past_the_ceiling_compacts_before_the_next_request() {
    // The ceiling is 160k of 200k. The summarizer takes the `text_round` after the second tool
    // round, and the model's next request answers "done".
    let (provider, _messages) = run_a_tool_loop(None, &[(100_000, false), (170_000, true)]).await;
    assert_eq!(
        provider.completions().len(),
        1,
        "the summarizer ran once, between the second round and the next request"
    );
    let requests = provider.streams();
    assert_eq!(
        requests.len(),
        3,
        "two tool rounds and the request after compaction"
    );
    assert!(
        requests[2].messages.len() < requests[1].messages.len(),
        "the request after the compaction carries less than the one before it"
    );
}

/// A compaction that leaves the context past the line, this turn's own rounds included, is not
/// repeated every round; a measurement under the ceiling re-arms the check.
#[tokio::test]
async fn a_crossing_is_answered_once_until_a_measurement_reads_under_the_ceiling() {
    let (provider, _messages) = run_a_tool_loop(None, &[
        (100_000, false),
        (170_000, true),
        (175_000, false),
        (100_000, false),
        (170_000, true),
    ])
    .await;
    assert_eq!(
        provider.completions().len(),
        2,
        "170k compacts, 175k right after it does not, 100k re-arms, 170k compacts again"
    );
}

/// The two other compactions the loop can run inside a turn carry the request too: the
/// agent's own `context_compact`, and the recovery from a rejected request. Each is a call site
/// of its own, so each is checked, or a summary at one of them would read the task second-hand.
#[tokio::test]
async fn a_requested_compaction_inside_a_turn_quotes_the_request() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "context_compact".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("the summary"),
        text_round("done"),
    ]));
    let (mut agent, store) =
        agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    agent.tool_registry = meka_tools::ToolRegistry::build_default_for_test(
        &meka_tools::session::SessionMaterials {
            skills: meka_base::skills::SkillCache::disabled(),
            memories: meka_store::memory::MemoryStore::disabled(),
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        agent.cells(),
        &agent.options,
        meka_tools::subagent::no_children_for_test(),
    )
    .expect("registry");
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();
    for round in 0..4 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message::assistant_text(format!("answer {round}")));
    }
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts(
                "finish the report in exactly two lines".to_string(),
                Vec::new(),
            )
            .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(provider.completions().len(), 1, "the summarizer ran once");
    let summary = messages.as_slice()[0].wire_text();
    assert!(
        summary.contains("[The request this turn is answering, as the user wrote it]")
            && summary.contains("finish the report in exactly two lines"),
        "{summary}"
    );
}

#[tokio::test]
async fn a_recovery_from_a_rejected_request_quotes_the_request() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Usage {
                input_tokens: 100_000,
            },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "does_not_exist".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![MockEvent::FailContextOverflow {
            message: "prompt is too long: 250000 tokens > 200000 maximum".to_string(),
        }],
        text_round("the summary"),
        text_round("done"),
    ]));
    let (agent, _store) =
        agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    let mut messages = Conversation::new();
    for round in 0..4 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message::assistant_text(format!("answer {round}")));
    }
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts(
                "finish the report in exactly two lines".to_string(),
                Vec::new(),
            )
            .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the compacted retry succeeds");
    assert_eq!(
        provider.completions().len(),
        1,
        "the emergency summarizer ran once"
    );
    let summary = messages.as_slice()[0].wire_text();
    assert!(
        summary.contains("[The request this turn is answering, as the user wrote it]")
            && summary.contains("finish the report in exactly two lines"),
        "{summary}"
    );
}

/// A turn with no words, an image-only prompt or a delivery of background outcomes, has no
/// request to quote, and must not leave the model an empty heading to puzzle over.
#[tokio::test]
async fn a_turn_without_words_quotes_no_request() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Usage {
                input_tokens: 170_000,
            },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "does_not_exist".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("the summary"),
        text_round("done"),
    ]));
    let (agent, _store) =
        agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    let mut messages = Conversation::new();
    for round in 0..4 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message::assistant_text(format!("answer {round}")));
    }
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts(String::new(), vec![
                meka_base::image::ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: "aGVsbG8=".to_string(),
                },
            ])
            .expect("an image is a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(provider.completions().len(), 1, "the round compacted");
    let summary = messages.as_slice()[0].wire_text();
    assert!(
        !summary.contains("[The request this turn is answering"),
        "{summary}"
    );
}

/// A compaction at the turn's start answers the crossing the first round is still in: the
/// round's measurement over the ceiling must not buy a second pass against the same
/// conversation.
#[tokio::test]
async fn a_compaction_before_the_loop_answers_the_first_crossing() {
    let (provider, _messages) = run_a_tool_loop(Some(170_000), &[(170_000, false)]).await;
    assert_eq!(
        provider.completions().len(),
        1,
        "the turn's start compacted; the first round, still over, must not"
    );
}

/// A tool round whose save fails still answers every `tool_use` in memory.
///
/// The tools have run, so the only conversation that describes what happened is one that ends
/// on their results; breaking out with the assistant's calls unanswered would leave the
/// provider rejecting every later request until a `/rewind`. Disk may be one round behind; what
/// it must never hold is half a round.
#[tokio::test]
async fn a_tool_round_whose_save_fails_still_answers_its_calls_in_memory() {
    use meka_provider::mock::MockStopReason;

    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "does_not_exist".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("carrying on"),
    ]));
    let (agent, store) = agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();

    // After the eager prompt save and before the round's own: the round is asked for once the
    // prompt is on disk, and its sleep holds the window open.
    let hide = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            provider_asked(&provider, 1).await;
            hide_messages_table(&path, true);
        }
    });
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the round's save fails");
    hide.await.expect("the table was hidden");

    let last = messages.as_slice().last().expect("the round is in memory");
    assert_eq!(last.role, Role::User, "{:?}", messages.as_slice());
    assert!(
        matches!(
            last.content.first(),
            Some(ContentBlock::ToolResult { tool_use_id, .. }) if tool_use_id == "call-1"
        ),
        "memory ends on the tool result, so every call is answered: {:?}",
        messages.as_slice()
    );

    hide_messages_table(&path, false);
    let stored = store.load_events(session_id).await.expect("load");
    assert!(
        !stored.iter().any(|event| matches!(
            event,
            meka_base::conversation::Event::Append(message)
                if message.content.iter().any(|block| matches!(block, ContentBlock::ToolUse { .. }))
        )),
        "disk is one round behind, never half a round: {stored:?}"
    );
    let mut resumed = Conversation::from_events(stored);
    assert!(
        resumed.sanitize_orphans().is_empty(),
        "so a resume has nothing to drop"
    );

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("more".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the next turn is not refused for an unanswered tool call");
}

/// The turn after a save failed starts from what the store holds, as a resume would: the round
/// memory kept and the store lacks is left out of what the model is sent, so every repair the
/// turn records counts on one view.
#[tokio::test]
async fn the_turn_after_a_failed_save_starts_from_what_the_store_holds() {
    use meka_provider::mock::MockStopReason;

    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "does_not_exist".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("carrying on"),
    ]));
    let (agent, store) = agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();
    let hide = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            provider_asked(&provider, 1).await;
            hide_messages_table(&path, true);
        }
    });
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the round's save fails");
    hide.await.expect("the table was hidden");
    hide_messages_table(&path, false);
    assert!(agent.is_store_behind(), "the failed save is noted");

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("more".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the next turn runs");
    let sent = provider.streams().last().expect("asked").messages.clone();
    assert!(
        !sent.iter().any(|message| message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolUse { .. }))),
        "the unsaved round is not sent: {sent:?}"
    );
    assert!(!agent.is_store_behind());
    let stored = store.load_view_events(session_id).await.expect("view");
    assert_eq!(
        messages.as_slice(),
        Conversation::from_events(stored).as_slice(),
        "memory is the store's view"
    );
}

/// A prompt whose turn produced nothing is withdrawn only once the withdrawal is saved: one the
/// store could not take stays in memory as it stays in the store, and no client is told it
/// went.
#[tokio::test]
async fn a_withdrawal_that_cannot_be_saved_leaves_the_prompt_where_it_was() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Sleep { ms: 300 },
        MockEvent::Fail {
            message: "provider down".to_string(),
        },
    ]]));
    let (mut agent, store) =
        agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();
    // After the eager prompt save, so the withdrawal is the write that fails.
    let hide = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            provider_asked(&provider, 1).await;
            hide_messages_table(&path, true);
        }
    });
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new())
                .expect("a prompt")
                .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the provider is down");
    hide.await.expect("the table was hidden");
    hide_messages_table(&path, false);

    assert_eq!(messages.len(), 1, "the prompt stays in memory");
    let stored = store.load_view_events(session_id).await.expect("view");
    assert_eq!(
        Conversation::from_events(stored).len(),
        1,
        "as it stays in the store"
    );
    assert!(
        !recorder
            .events()
            .iter()
            .any(|event| matches!(event, EngineEvent::PromptWithdrawn)),
        "nobody is told it went"
    );
}

/// A repair the provider vindicated and the store failed to take, with the reply after it, is
/// lost to the reload the next turn starts with, and the refused content comes back; a refusal
/// of it is degraded again rather than failing every turn after.
#[tokio::test]
async fn a_refusal_of_what_a_reload_brought_back_is_degraded_again() {
    use meka_provider::mock::MockStopReason;

    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let refused = || {
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        refused(),
        vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::Text {
                text: "ok".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        refused(),
        text_round("and now"),
    ]));
    let (agent, store) = agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();
    // Once the degraded retry is asked for, so the repair and the reply are the writes that
    // fail.
    let hide = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            provider_asked(&provider, 2).await;
            hide_messages_table(&path, true);
        }
    });
    let first = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await;
    hide.await.expect("hidden");
    hide_messages_table(&path, false);
    let images_in = |sent: &[meka_base::conversation::Message]| {
        sent.iter()
            .flat_map(|message| &message.content)
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .count()
    };
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("and now?".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .unwrap_or_else(|error| panic!("the next turn runs (the first: {first:?}): {error}"));
    let sent = provider.streams().last().expect("asked").messages.clone();
    assert_eq!(
        images_in(&sent),
        0,
        "the retry that answered sent it degraded"
    );
}

/// The reload a door outside any turn makes, as the background poller's, leaves the next turn
/// as able to degrade what came back as a reload of its own would.
#[tokio::test]
async fn a_reload_outside_a_turn_still_lets_the_next_turn_degrade_what_came_back() {
    use meka_provider::mock::MockStopReason;

    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let refused = || {
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        refused(),
        vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::Text {
                text: "ok".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        refused(),
        text_round("and now"),
    ]));
    let (agent, store) = agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();
    let hide = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            provider_asked(&provider, 2).await;
            hide_messages_table(&path, true);
        }
    });
    let first = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await;
    hide.await.expect("hidden");
    hide_messages_table(&path, false);
    assert!(
        agent
            .match_the_store_after_a_failed_save(session_id, &mut messages)
            .await
            .expect("read"),
        "the door reloads"
    );
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("and now?".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .unwrap_or_else(|error| panic!("the next turn runs (the first: {first:?}): {error}"));
}

/// A degrade after a reload reaches what the reload brought back and nothing the provider had
/// accepted before it: an image an earlier turn sent survives a repair aimed at a later one's.
#[tokio::test]
async fn a_degrade_after_a_reload_spares_what_was_accepted_before_it() {
    use meka_provider::mock::MockStopReason;

    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let refused = || {
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("seen"),
        refused(),
        vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::Text {
                text: "ok".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        refused(),
        text_round("and now"),
    ]));
    let (agent, store) = agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();
    let images_in = |sent: &[meka_base::conversation::Message]| {
        sent.iter()
            .flat_map(|message| &message.content)
            .filter(|block| matches!(block, ContentBlock::Image { .. }))
            .count()
    };
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("an accepted picture".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("accepted");
    let hide = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            provider_asked(&provider, 3).await;
            hide_messages_table(&path, true);
        }
    });
    let second = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await;
    hide.await.expect("hidden");
    hide_messages_table(&path, false);
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("and now?".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .unwrap_or_else(|error| panic!("the third turn runs (the second: {second:?}): {error}"));
    let stored = store
        .load_conversation(session_id)
        .await
        .expect("load")
        .conversation;
    assert_eq!(
        images_in(stored.as_slice()),
        1,
        "the first turn's accepted image survives a repair aimed at the second turn's"
    );
    assert_eq!(images_in(messages.as_slice()), 1, "in memory as well");
}

/// The thinking-only nudge moves memory only once its pair is on disk: appended first, a save
/// that then fails leaves the reasoning in the conversation with nothing behind it in the
/// store.
#[tokio::test]
async fn a_nudge_whose_save_fails_leaves_memory_untouched() {
    use meka_provider::mock::MockStopReason;

    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Sleep { ms: 300 },
        MockEvent::ThinkingDelta {
            text: "weighing the options".to_string(),
        },
        MockEvent::ThinkingComplete { opaque: None },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let (agent, store) = agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();

    // After the eager prompt save and before the round's own, as above.
    let hide = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            provider_asked(&provider, 1).await;
            hide_messages_table(&path, true);
        }
    });
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the nudge's save fails");
    hide.await.expect("the table was hidden");

    assert_eq!(
        messages.as_slice().len(),
        1,
        "the prompt alone: neither the reasoning nor the nudge reached the store, so neither \
             may be in memory: {:?}",
        messages.as_slice()
    );
}

/// The checklist nudge is saved with the reply it answers as one unit, and a save that fails
/// ends the turn with neither in memory: appended first, the reply would sit in the
/// conversation with nothing behind it in the store.
#[tokio::test]
async fn a_checklist_nudge_whose_save_fails_leaves_memory_untouched() {
    use meka_provider::mock::MockStopReason;

    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["write the tests"]}),
        ),
        vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::Text {
                text: "I have planned it.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, store) = agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    register_checklist_tools(&agent, &store);
    let mut messages = Conversation::new();

    let hide = tokio::spawn({
        let path = path.clone();
        let provider = Arc::clone(&provider);
        async move {
            // Inside the pause of the reply that would be nudged: once the reply's round has
            // been asked for, the add's round is on disk, and the reply and the nudge are not
            // until the pause ends.
            provider_asked(&provider, 2).await;
            hide_messages_table(&path, true);
        }
    });
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("plan and do it".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the nudge's save fails");
    hide.await.expect("the table was hidden");

    assert_eq!(
        messages.as_slice().len(),
        3,
        "the prompt and the add's round alone: neither the reply nor the nudge reached the \
             store, so neither may be in memory: {:?}",
        messages.as_slice()
    );
    assert_eq!(nudges_in(&messages), 0);
}

/// An interrupted round still records what the request budget redacted: a redaction is a fact
/// about the request the provider accepted, not about how the round ended, and dropping it
/// with the round makes every later request redact the same image again.
#[tokio::test]
async fn an_interrupted_round_still_records_its_redaction() {
    use meka_base::conversation::{Event, RedactedImage};
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Redaction {
                images: 1,
                bytes: 4,
                // The request is [user(image), assistant, user(prompt)]: the image sits
                // three from the end, second block of its message.
                positions: vec![RedactedImage {
                    from_end: 3,
                    block: 1,
                    item: None,
                }],
            },
            // Stalled rather than slept: a stop cuts a slept reply short, and this one has
            // to arrive, redaction and all, for there to be anything to record.
            MockEvent::Stall { ms: 300 },
            MockEvent::Text {
                text: "half".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        text_round("again"),
    ]));
    let (mut agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    // Blocking, so the mock records the messages behind each request in `completions`, and so
    // the stop lands between the provider's answer and the round's own bookkeeping.
    agent.options.streaming = false;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    agent.cells().session_id.set(session_id);
    for event in [
        Event::Append(Message::user_with_images("look", vec![image_source()])),
        Event::Append(Message::assistant_text("seen")),
    ] {
        store
            .save_event_marking_inbox(session_id, &event, &[], None)
            .await
            .expect("seed the conversation");
    }
    let mut events = store.load_events(session_id).await.expect("load");
    store
        .inline_blobs_for_test(&mut events)
        .await
        .expect("inline");
    let mut messages = Conversation::from_events(events);

    let cancellation = crate::TurnCancellation::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancellation.cancel(CancelReason::Client);
        }
    });
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            cancellation,
        )
        .await;
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "the round was interrupted: {outcome:?}"
    );

    let stored = store.load_events(session_id).await.expect("load again");
    assert!(
        stored
            .iter()
            .any(|event| matches!(event, Event::Redact { images } if images.len() == 1)),
        "the redaction is on disk although the round was interrupted: {stored:?}"
    );

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("more".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the next turn completes");
    let sent = provider.completions();
    assert_eq!(sent.len(), 2, "one request per turn");
    assert!(
        matches!(
            &sent[1][0].content[1],
            ContentBlock::HarnessNote { note } if note == meka_base::conversation::BUDGET_REDACTION_NOTE
        ),
        "the next request carries the placeholder, not the image: {:?}",
        sent[1][0].content
    );
}

/// A whole reply is silent until the provider has finished it, and a stop must not wait that
/// out. The mock's slept reply stands in for one still being generated.
#[tokio::test]
async fn an_interrupt_drops_a_whole_reply_still_being_generated() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Sleep { ms: 3000 },
        MockEvent::Text {
            text: "never delivered".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let (mut agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    agent.options.streaming = false;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();

    let cancellation = crate::TurnCancellation::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancellation.cancel(CancelReason::Client);
        }
    });
    let started = std::time::Instant::now();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            cancellation,
        )
        .await;
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "the turn was interrupted: {outcome:?}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "the stop must drop the reply, not wait for it: {:?}",
        started.elapsed()
    );
}

/// `meka serve` cancels its shutdown token before draining, and an inbox turn's token is a
/// child of it, so a fire read during a shutdown is interrupted with its prompt already on
/// disk, and its item is then offered again, so the identical prompt arrives again on the next
/// run. Keeping it would guarantee a duplicate, which is why interruption withdraws too.
#[tokio::test]
async fn a_fire_interrupted_before_it_began_withdraws_its_prompt() {
    let (agent, _store) = agent_for_test(unreachable_provider(1)).await;
    let mut messages = Conversation::new();
    let canceled = crate::TurnCancellation::new();
    canceled.cancel(CancelReason::Client);

    let error = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts(
                "[Schedule 7f3a1b2c fired] check the news".to_string(),
                Vec::new(),
            )
            .expect("a prompt")
            .retaining(PromptRetention::Withdraw),
            canceled,
        )
        .await
        .expect_err("a canceled token stops the turn before the provider is reached");
    assert!(matches!(error, meka_base::error::MekaError::Interrupted));
    assert!(
        messages.is_empty(),
        "the item comes back, so the prompt must not linger: {:?}",
        messages.as_slice()
    );
}

/// The announcement of a change rides the prompt of the first turn to see it, and the snapshot
/// advances as if the model had been told. Withdrawing that prompt takes the only copy of the
/// announcement with it, so the snapshot has to go back too, or the next turn believes the
/// change was delivered and never mentions it.
#[tokio::test]
async fn a_withdrawn_prompt_gives_its_announcement_back_to_the_next_turn() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = Store::open(
        &temp.path().join("meka.db"),
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    let memories = store.memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(MemoryReadFixture)]);
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("first"),
        vec![MockEvent::Fail {
            message: "error sending request: connection refused".to_string(),
        }],
        text_round("third"),
    ]));
    let (mut agent, _unused) =
        agent_with_registry_for_test(provider as Arc<dyn Provider>, registry).await;
    agent.store = store.clone();
    agent.memories = memories.clone();
    agent.options.system_prompt_override = None;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("first".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("first turn");

    memories
        .write(meka_store::memory::WriteRequest {
            name: "deploy-policy".to_string(),
            description: Some("Never deploy on Fridays".to_string()),
            tags: None,
            body: None,
            priority: Some(3),
            ..meka_store::memory::WriteRequest::default()
        })
        .await
        .expect("write");

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("doomed".to_string(), Vec::new())
                .expect("a prompt")
                .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the provider is unreachable");
    assert!(
        !messages
            .as_slice()
            .iter()
            .any(|message| message.wire_text().contains("deploy-policy")),
        "the premise: the withdrawn prompt took the announcement with it"
    );

    let before = messages.len();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("third".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("third turn");
    let third: String = messages.as_slice()[before..]
        .iter()
        .map(|message| message.wire_text())
        .collect();
    assert!(
        third.contains("deploy-policy"),
        "the change was never delivered, so the next turn has to say it: {third}"
    );
}

/// The withdrawal is announced where it happens, so a host can tell a client whether the
/// conversation still holds the prompt it sent. A kept prompt announces nothing: keeping is
/// the absence of the act, and the host reads it as such.
#[tokio::test]
async fn a_withdrawal_is_announced_once_and_a_kept_prompt_not_at_all() {
    let (agent, recorder) = agent_recording_for_test(unreachable_provider(2)).await;
    let announced = |recorder: &meka_base::ports::testing::Recorder| {
        recorder
            .events()
            .iter()
            .filter(|event| matches!(event, meka_base::ports::EngineEvent::PromptWithdrawn))
            .count()
    };
    let mut messages = Conversation::new();

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("kept".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the provider is unreachable");
    assert_eq!(
        announced(&recorder),
        0,
        "a kept prompt is not announced as withdrawn: {:?}",
        recorder.events()
    );

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("withdrawn".to_string(), Vec::new())
                .expect("a prompt")
                .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the provider is unreachable");
    assert_eq!(
        announced(&recorder),
        1,
        "the withdrawal is announced exactly once: {:?}",
        recorder.events()
    );
}

/// The mirror image, and the reason this is not simply `run_turn`'s behavior: a human can see
/// the error and retype, so their prompt stays exactly where it was.
#[tokio::test]
async fn a_typed_prompt_survives_the_same_failure() {
    let (agent, _store) = agent_for_test(unreachable_provider(1)).await;
    let mut messages = Conversation::new();

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("check the news".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the provider is unreachable");

    assert_eq!(messages.len(), 1, "a typed prompt is never withdrawn");
}

/// A thinking-only reply is answered with a nudge, which is itself a plain `User` message
/// carrying no tool result, so from the outside it looks exactly like a turn-opening prompt.
/// If the retry then fails, withdrawal must not take the nudge: doing so leaves the prompt (the
/// message the feature exists to remove) while retracting one Meka had just committed.
#[tokio::test]
async fn a_failure_after_a_thinking_only_nudge_withdraws_nothing() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        // A reply with a thinking block and no text: `run_turn` appends the nudge and retries.
        vec![
            MockEvent::ThinkingDelta {
                text: "hmm".to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        vec![MockEvent::Fail {
            message: "error sending request: connection refused".to_string(),
        }],
    ]));
    let (agent, _store) = agent_for_test(provider).await;
    let mut messages = Conversation::new();

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts(
                "[Schedule 7f3a1b2c fired] check the news".to_string(),
                Vec::new(),
            )
            .expect("a prompt")
            .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the retry fails");

    // Three messages went in (prompt, thinking-only assistant, nudge) and all three stay: the
    // turn moved past its prompt, so there is no longer a lone prompt to withdraw.
    assert_eq!(
        messages.len(),
        3,
        "nothing is retracted once the turn has moved on: {:?}",
        messages.as_slice()
    );
}

/// Withdrawal is only for a turn that produced nothing. One that failed after a tool round has
/// real work behind it (a command that ran, a file that was written) and erasing the prompt
/// would orphan the record of it.
#[tokio::test]
async fn a_fire_that_got_as_far_as_a_tool_call_keeps_everything() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call_1".to_string(),
                name: "does_not_exist".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![MockEvent::Fail {
            message: "error sending request: connection refused".to_string(),
        }],
    ]));
    let (agent, _store) = agent_for_test(provider).await;
    let mut messages = Conversation::new();

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts(
                "[Schedule 7f3a1b2c fired] check the news".to_string(),
                Vec::new(),
            )
            .expect("a prompt")
            .retaining(PromptRetention::Withdraw),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the second round fails");

    // Asserted on content, not on a message count: withdrawal drops exactly the last message,
    // and here that is the tool result, so a count-based check would still pass while the
    // record of what the tool returned had been erased out from under its `tool_use`.
    let blocks: Vec<_> = messages
        .as_slice()
        .iter()
        .flat_map(|message| message.content.iter())
        .collect();
    assert!(
        blocks.iter().any(|block| matches!(
            block,
            meka_base::conversation::ContentBlock::ToolUse { id, .. } if id == "call_1"
        )),
        "the call the model made is still on record: {:?}",
        messages.as_slice()
    );
    assert!(
        blocks.iter().any(|block| matches!(
            block,
            meka_base::conversation::ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == "call_1"
        )),
        "and so is what it returned, so the pair is not orphaned: {:?}",
        messages.as_slice()
    );
}

/// [`agent_for_test`] with a recorder that keeps what the turn emitted.
async fn agent_recording_for_test(
    provider: Arc<dyn Provider>,
) -> (Agent, Arc<meka_base::ports::testing::Recorder>) {
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    let (mut agent, _store) =
        agent_with_registry_for_test(provider, meka_tools::ToolRegistry::for_test(Vec::new()))
            .await;
    agent.cells.record_for_test(&recorder);
    (agent, recorder)
}

/// A round that only reasoned is nudged for an answer, and on the blocking path the reasoning
/// the streaming path shows as it arrives has to be shown before that nudge's `continue`.
#[tokio::test]
async fn a_thinking_only_round_shows_its_thinking_without_streaming() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ThinkingDelta {
                text: "weighing the options".to_string(),
            },
            MockEvent::ThinkingComplete { opaque: None },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        vec![MockEvent::Text {
            text: "the answer".to_string(),
        }],
    ]));
    let (mut agent, recorder) =
        agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    agent.options.streaming = false;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    let events = recorder.events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            EngineEvent::ThinkingBlock { content } if content == "weighing the options"
        )),
        "the thinking-only round's reasoning reaches the recorder: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            EngineEvent::AssistantTextDelta(text) if text == "the answer"
        )),
        "and the nudged answer follows: {events:?}"
    );
}

/// `--no-stream` must still show the answer.
///
/// Every host renders assistant text from `AssistantTextDelta`, and the blocking path produces the
/// whole message at once with no event channel to put one on. Nothing else carries the text:
/// `TurnFinished` is a signal, and the message goes straight into the conversation log. So a turn
/// that works perfectly prints nothing at all.
#[tokio::test]
async fn a_turn_that_does_not_stream_still_shows_what_the_model_said() {
    use meka_provider::mock::{MockEvent, MockProvider};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![MockEvent::Text {
        text: "the answer".to_string(),
    }]]));
    let (mut agent, recorder) =
        agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    agent.options.streaming = false;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    let events = recorder.events();
    let shown: String = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::AssistantTextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        shown, "the answer",
        "nothing reached the recorder: {events:?}"
    );
}

/// A compaction a turn start attempted and failed is not attempted again by the projection
/// check behind it: the second would fail the same way, at the same cost.
#[tokio::test]
async fn a_failed_turn_start_compaction_is_not_tried_twice() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::Fail {
            message: "the summarizer failed".to_string(),
        }],
        vec![
            MockEvent::Text {
                text: "ok".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (mut agent, _store) = agent_that_compacts_for_test(handle).await;
    let occupancy = Arc::new(std::sync::atomic::AtomicU64::new(0));
    agent.set_context_tokens_for_test(Arc::clone(&occupancy));
    let threshold = agent.auto_compact_ceiling().expect("auto-compaction is on");
    occupancy.store(threshold + 1, std::sync::atomic::Ordering::Relaxed);

    // Long enough that the projection check, estimated from the text, is over the line too.
    let mut messages = Conversation::new();
    for index in 0..4 {
        messages.append(Message::user(format!(
            "question {index} {}",
            "x".repeat(200_000)
        )));
        messages.append(Message::assistant_text(format!("answer {index}")));
    }
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("next".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(
        provider.completions().len(),
        1,
        "the failed compaction was tried again"
    );
}

/// The reactive check fires *above* the ceiling, not at it, and never on one message.
///
/// [`Agent::auto_compact_ceiling`] pins the number; this pins the comparisons that read it,
/// which the tests that force compaction never approach. `>=` is the interesting one: it would
/// compact a session sitting exactly on 80%, and since a compaction resets occupancy well below
/// the line it would not loop, just fire one turn early, forever, invisibly.
#[tokio::test]
async fn the_reactive_compaction_fires_above_the_ceiling_and_not_at_it() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let round = || {
        vec![
            MockEvent::Text {
                text: "ok".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]
    };
    // Turn one's stream, then the summarizer turn two triggers, then turn two's own stream.
    let provider = Arc::new(MockProvider::from_rounds(vec![round(), round(), round()]));
    let handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (mut agent, _manager) = agent_that_compacts_for_test(handle).await;

    let occupancy = Arc::new(std::sync::atomic::AtomicU64::new(0));
    agent.set_context_tokens_for_test(Arc::clone(&occupancy));
    let threshold = agent
        .auto_compact_ceiling()
        .expect("the compacting harness enables auto-compaction");
    assert_eq!(threshold, 160_000, "80% of the harness's 200k window");

    // Long enough that the split has a head and a tail to work with.
    let mut messages = Conversation::new();
    for index in 0..4 {
        messages.append(Message::user(format!("question {index}")));
        messages.append(Message::assistant_text(format!("answer {index}")));
    }

    // Exactly on the line. `>` must not fire here; `>=` would.
    occupancy.store(threshold, std::sync::atomic::Ordering::Relaxed);
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("first".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(
        provider.completions().len(),
        0,
        "occupancy exactly at the ceiling must not compact: the check is `>`, not `>=`"
    );

    // One token over. The turn writes the counter itself, so re-arm it first.
    occupancy.store(threshold + 1, std::sync::atomic::Ordering::Relaxed);
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("second".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(
        provider.completions().len(),
        1,
        "one token over the ceiling must compact, or the window is never respected"
    );
}

/// A conversation with nothing to summarize is left alone however full it is.
///
/// The `messages.len() > 1` half of the same guard. Relaxed to `>= 1` it would try to compact a
/// single message, which is the one shape the splitter cannot produce a summary from.
#[tokio::test]
async fn a_single_message_conversation_is_never_auto_compacted() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Text {
            text: "ok".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (mut agent, _manager) = agent_that_compacts_for_test(handle).await;

    let occupancy = Arc::new(std::sync::atomic::AtomicU64::new(0));
    agent.set_context_tokens_for_test(Arc::clone(&occupancy));
    // Far over the line, so only the message count can be what holds compaction back.
    occupancy.store(10_000_000, std::sync::atomic::Ordering::Relaxed);

    let mut messages = Conversation::new();
    messages.append(Message::user("the only thing said so far".to_string()));

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("and now this".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    assert_eq!(
        provider.completions().len(),
        0,
        "a one-message conversation has no summary to make, whatever the occupancy says"
    );
}

/// An agent that compacts and keeps turns for thirty days, over a session whose one turn, four
/// long exchanges, ended a hundred days ago: the provider that answers the summary and then the
/// turn, the session, that turn's id and the conversation as a resume reads it.
async fn an_agent_over_a_turn_a_hundred_days_old() -> (
    Agent,
    Store,
    Arc<meka_provider::mock::MockProvider>,
    Uuid,
    Uuid,
    Conversation,
) {
    use meka_base::{
        conversation::Event,
        turn::{TurnEnding, TurnUsage},
    };
    use meka_provider::mock::{MockProvider, text_round};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("the summary"),
        text_round("the answer"),
    ]));
    let (mut agent, store) =
        agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    agent.options.turn_retention = Some(std::time::Duration::from_secs(30 * 86_400));
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    let old = Uuid::new_v4();
    let a_hundred_days_ago = (chrono::Utc::now() - chrono::TimeDelta::days(100)).to_rfc3339();
    store
        .turn_store()
        .open_turn(
            session_id,
            old,
            meka_base::turn::TurnSource::Client,
            meka_base::permission::Permission::Read,
            &a_hundred_days_ago,
        )
        .await
        .expect("open");
    // Enough rounds, and long enough, that a compaction keeping its usual tail would leave
    // some of them standing: on this window the verbatim budget is sixteen thousand tokens,
    // and the splitter summarizes everything when fewer than four messages would be left to.
    for exchange in ["xylophone", "marmalade", "quince", "damson"] {
        let long = format!("{exchange} ").repeat(2_500);
        for event in [
            Event::Append(Message::user(&long)),
            Event::Append(Message::assistant_text(&long)),
        ] {
            store
                .save_event_marking_inbox(session_id, &event, &[], Some(old))
                .await
                .expect("save");
        }
    }
    store
        .turn_store()
        .close_turn(
            old,
            &TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                TurnUsage::default(),
            ),
        )
        .await
        .expect("close");
    store
        .run_sql_for_test(&format!(
            "UPDATE turns SET ended_at = '{a_hundred_days_ago}' WHERE id = '{old}'"
        ))
        .await;
    let messages =
        Conversation::from_events(store.load_view_events(session_id).await.expect("view"));
    (agent, store, provider, session_id, old, messages)
}

/// `[session].turn_retention`, end to end: a turn in the model's view that ended before the
/// window is compacted at the next turn's start with no tail kept, the sweep that follows
/// takes it whole, and the context block the model then reads dates the record.
#[tokio::test]
async fn a_turn_past_the_retention_window_is_summarized_and_then_deleted() {
    use meka_base::conversation::Event;

    let (agent, store, provider, session_id, old, mut messages) =
        an_agent_over_a_turn_a_hundred_days_old().await;

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    assert_eq!(
        provider.completions().len(),
        1,
        "the summarizer ran once, before the turn's own request"
    );
    let stored = store.load_events(session_id).await.expect("load");
    let rendered = format!("{stored:?}");
    for word in ["xylophone", "marmalade", "quince", "damson"] {
        assert!(!rendered.contains(word), "the old turn is gone: {rendered}");
    }
    assert!(
        matches!(stored.first(), Some(Event::CompactBoundary { .. })),
        "the summary heads what is left: {rendered}"
    );
    assert_eq!(
        stored.len(),
        3,
        "the boundary, this turn's prompt and its answer, with no tail kept: {rendered}"
    );
    assert!(
        rendered.contains("[Retention]\\nTurns older than 30 days are deleted; nothing before "),
        "the block the model read dates the record: {rendered}"
    );
    let turns = store
        .turn_store()
        .load_turns_for_test(session_id)
        .await
        .expect("turns");
    assert!(
        turns.iter().all(|turn| turn.id != old),
        "the record went with the rows: {turns:?}"
    );
}

/// A session that is past the compaction ceiling as well, as one is after a long last round,
/// still has its expired turn compacted with nothing kept or quoted and then deleted: the one
/// compaction a turn's start runs is the retention one, which answers the ceiling too.
#[tokio::test]
async fn a_turn_past_the_retention_window_is_deleted_when_the_session_is_also_past_the_ceiling() {
    use meka_base::conversation::{CompactionTrigger, Event};

    let (agent, store, provider, session_id, _old, mut messages) =
        an_agent_over_a_turn_a_hundred_days_old().await;
    // Past the ceiling of 160 thousand on the 200 thousand window.
    agent.cells().record_context_tokens(170_000);

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    assert_eq!(provider.completions().len(), 1, "one compaction ran");
    let stored = store.load_events(session_id).await.expect("load");
    let rendered = format!("{stored:?}");
    let left: Vec<&str> = ["xylophone", "marmalade", "quince", "damson"]
        .into_iter()
        .filter(|word| rendered.contains(word))
        .collect();
    let compactions: Vec<_> = stored
        .iter()
        .filter_map(|event| match event {
            Event::CompactBoundary { record, .. } => Some((record.trigger, record.kept_recent)),
            _ => None,
        })
        .collect();
    assert!(
        left.is_empty(),
        "the expired turn is gone: still holds {left:?}"
    );
    assert_eq!(
        compactions,
        [(CompactionTrigger::Retention, false)],
        "the compaction that ran is the retention one"
    );
}

/// The wiring, not the method: nothing else fails when the call in `run_turn` is deleted.
/// What it guards is the failure the `[Memory]` section exists to prevent in its sharpest
/// form: a store that cannot be read for one turn looks like a store that is empty, and the
/// diff would announce every memory as deleted, by name, then re-announce them all as written
/// on the next turn that succeeds.
///
/// The store is broken by dropping the table under a live connection, which is a real error
/// through the real path rather than a stubbed one.
#[tokio::test]
async fn a_turn_whose_store_breaks_does_not_announce_every_memory_as_deleted() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = Store::open(
        &temp.path().join("meka.db"),
        &Default::default(),
        meka_base::clock::Clock::system(),
    )
    .await
    .expect("open");
    let memories = store.memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT);
    memories
        .write(meka_store::memory::WriteRequest {
            name: "deploy-policy".to_string(),
            description: Some("Never deploy on Fridays".to_string()),
            tags: None,
            body: None,
            priority: Some(3),
            ..meka_store::memory::WriteRequest::default()
        })
        .await
        .expect("write");

    // The index only renders when something can open it, so the registry has to carry a tool by
    // that name. A fixture rather than the real one, which lives in a private module.
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(MemoryReadFixture)]);
    let provider = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        text_round("first"),
        text_round("second"),
    ]));
    let (mut agent, _unused) =
        agent_with_registry_for_test(provider as Arc<dyn Provider>, registry).await;
    agent.store = store.clone();
    agent.memories = memories.clone();

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("first".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("first turn");
    assert!(
        messages
            .as_slice()
            .iter()
            .any(|message| message.wire_text().contains("deploy-policy")),
        "the premise: the first turn told the model about the memory"
    );

    // Broken under the agent, between turns, through a second connection to the same file:
    // a real failure on the real read path rather than a stub that returns an error.
    rusqlite::Connection::open(temp.path().join("meka.db"))
        .expect("second connection")
        .execute_batch("DROP TABLE memories;")
        .expect("drop the table");
    assert!(
        memories
            .index(&meka_store::memory::MemoryView::All)
            .await
            .is_err(),
        "the premise: the store now fails to read"
    );

    let before = messages.len();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("second".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("second turn");

    let second: String = messages.as_slice()[before..]
        .iter()
        .map(|message| message.wire_text())
        .collect();
    assert!(
        !second.contains("Memories deleted"),
        "a store that cannot be read is not a store that is empty: {second}"
    );
    assert!(
        !second.contains("deploy-policy"),
        "and it says nothing about memory at all rather than restating a guess: {second}"
    );
}

/// Stands in for `memory_read` so the catalog reports the index as live. Only the name
/// matters: `prompt::memory_index_is_live` asks whether anything can open a memory, not what.
struct MemoryReadFixture;

#[async_trait::async_trait]
impl meka_tools::Tool for MemoryReadFixture {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory_read".to_string(),
            description: "Load one memory in full.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"name": {"type": "string", "description": "Memory name"}},
                "required": ["name"]
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        Ok(meka_tools::ToolOutput::text(String::new(), false))
    }
}

/// A streamed request reaches the provider still knowing which prompt it serves.
///
/// `run_streaming_attempt` hands `provider.stream(...)` to `tokio::spawn`, and a task-local
/// does not cross a spawn; the only visible effect of losing the attribution is on the wire,
/// where `claude-subscription`'s billing header loses `cc_prompt_id` and `cc_prev_req`.
/// Recording the attribution the mock provider saw is the only way to see it from a test.
#[tokio::test]
async fn a_streamed_request_knows_which_prompt_it_serves() {
    use meka_provider::mock::{MockEvent, MockProvider};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![MockEvent::Text {
        text: "ok".to_string(),
    }]]));
    let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (agent, _store) = agent_for_test(provider_handle).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let requests = provider.streams();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].prompt_id.is_some(),
        "the spawned request lost the prompt it was serving"
    );
}

/// The first turn of a new session creates the session and then names it on every request,
/// the first included.
///
/// An attribution built before the session exists sends a fresh session's whole first turn
/// out with no session id: on `chatgpt-subscription` that is a turn without
/// the cache affinity, and a second turn keyed to a prefix the cache filed under nothing.
#[tokio::test]
async fn a_new_sessions_first_request_names_the_session_the_turn_created() {
    use meka_provider::mock::{MockEvent, MockProvider};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![MockEvent::Text {
        text: "ok".to_string(),
    }]]));
    let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (agent, _store) = agent_for_test(provider_handle).await;
    assert!(
        agent.session_id().is_none(),
        "the session must not exist yet"
    );

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let created = agent.session_id().expect("the turn created the session");
    let requests = provider.streams();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].session_id,
        Some(created),
        "the first request must name the session the turn created"
    );
    assert_eq!(
        requests[0].root_session_id,
        Some(created),
        "and as the conversation it belongs to"
    );
}

/// An overflow the agent cannot compact away has to surface once, not loop.
///
/// This is the guard, not the recovery: `agent_for_test` sets `auto_compact: false` and
/// `context_window: 0`, so the match arm never fires here. The recovery itself is covered by
/// `an_overflow_it_can_compact_away_is_compacted_and_retried_once`. What this proves is that
/// the overflow keeps its own error type and is attempted exactly once; the recorded requests
/// are the only way to see the second part.
#[tokio::test]
async fn an_overflow_it_cannot_compact_away_surfaces_instead_of_looping() {
    use meka_provider::mock::{MockEvent, MockProvider};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::FailContextOverflow {
            message: "prompt is too long: 250000 tokens > 200000 maximum".to_string(),
        },
    ]]));
    let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (agent, _store) = agent_for_test(provider_handle).await;

    let mut messages = Conversation::new();
    let error = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("summarize the log".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("an overflow nothing can shrink must reach the caller");
    assert!(
        matches!(error, MekaError::ContextOverflow(_)),
        "the overflow must keep its own type, not become a generic provider error: {error:?}"
    );

    // One attempt, not a retry storm. Recording the requests is the only way to see this: the
    // returned error is identical whether the loop ran once or a thousand times.
    let requests = provider.streams();
    assert_eq!(
        requests.len(),
        1,
        "a compaction that cannot help must not be retried"
    );

    // And the one attempt carried the turn Meka meant to send, which is what distinguishes
    // "the provider rejected a real request" from "Meka sent something malformed and the
    // overflow was incidental".
    let attempt = &requests[0];
    assert!(
        attempt
            .messages
            .iter()
            .any(|message| message.text_content().contains("summarize the log")),
        "the prompt must reach the provider: {:?}",
        attempt.messages
    );
    assert!(
        !attempt.system_prompt.is_empty(),
        "a turn always carries a system prompt"
    );
    assert_eq!(
        attempt
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec!["context_replace"],
        "this harness registers no tools of its own, so only compaction's plumbing is advertised"
    );
}

/// An agent on profile 'capped', whose window is 1,000,000 tokens and whose output cap is
/// `cap`, over `provider`, compacting at 85 percent of the window when `auto_compact` holds.
async fn agent_on_a_capped_profile(
    provider: Arc<dyn Provider>,
    cap: Option<u64>,
    auto_compact: bool,
) -> (Agent, Store) {
    let store = Store::for_test().await;
    let providers = Arc::new(meka_provider::ProviderRegistry::for_test_over(
        [("work".to_string(), meka_base::config::AccountConfig {
            backend: "openai-responses".to_string(),
            ..Default::default()
        })]
        .into_iter()
        .collect(),
        [("capped".to_string(), meka_base::config::ProfileConfig {
            account: "work".to_string(),
            model: Some("m".to_string()),
            context_window: Some(1_000_000),
            max_output_tokens: cap,
            ..Default::default()
        })]
        .into_iter()
        .collect(),
        store.token_store(),
    ));
    providers.install_scripted_for("capped", provider);
    let resolved = meka_provider::resolved_profile(&providers, "capped".to_string())
        .await
        .expect("the profile resolves");
    let mut agent = crate::testing::build_test_agent_on(
        meka_tools::session::SessionMaterials {
            providers,
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        resolved,
        Arc::new(meka_base::ports::Unattended),
        Arc::new(meka_base::ports::Unattended),
        meka_tools::ToolRegistry::for_test(Vec::new()),
    );
    agent.options.auto_compact = auto_compact;
    agent.options.context_ceiling_percent = 85;
    (agent, store)
}

/// A round that measures `input_tokens` in context and calls a tool, so the turn asks again.
fn a_round_measuring(input_tokens: u64) -> Vec<meka_provider::mock::MockEvent> {
    use meka_provider::mock::{MockEvent, MockStopReason};
    vec![
        MockEvent::Usage { input_tokens },
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "does_not_exist".to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({}),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ]
}

/// A provider's rejection for length, as OpenRouter words one over the output cap.
fn a_rejection_for_length() -> meka_provider::mock::MockEvent {
    meka_provider::mock::MockEvent::FailContextOverflow {
        message: "This endpoint's maximum context length is 1000000 tokens. However, you \
                      requested about 1100000 tokens (200000 of text input, 900000 in the output)."
            .to_string(),
    }
}

/// A rejection for length that the profile's output cap explains fails the turn naming the
/// cap, and nothing is compacted for it: the conversation is under the ceiling, so a summary
/// would destroy detail and the next stretch would be rejected the same way.
#[tokio::test]
async fn a_rejection_the_profile_s_output_cap_explains_fails_the_turn_without_compacting() {
    use meka_provider::mock::MockProvider;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        a_round_measuring(200_000),
        vec![a_rejection_for_length()],
        text_round("the summary"),
        text_round("done"),
    ]));
    let (agent, _store) = agent_on_a_capped_profile(
        Arc::clone(&provider) as Arc<dyn Provider>,
        Some(900_000),
        true,
    )
    .await;
    let mut messages = Conversation::new();
    let error = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("read the log".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the cap leaves the conversation no room");
    assert!(
        matches!(
            &error,
            MekaError::OutputCapTooLarge {
                profile,
                max_output_tokens: 900_000,
                context_window: 1_000_000,
                ..
            } if profile == "capped"
        ),
        "{error:?}"
    );
    assert!(provider.completions().is_empty(), "nothing was summarized");
    assert!(
        !messages.events().iter().any(|event| matches!(
            event,
            meka_base::conversation::Event::CompactBoundary { .. }
        )),
        "the conversation was not compacted"
    );
}

/// Only a cap that explains the rejection takes the blame: none stated, one the conversation
/// still fits beside, or a conversation past the ceiling leave it the conversation's.
#[tokio::test]
async fn a_rejection_for_length_is_the_cap_s_only_where_the_cap_explains_it() {
    use meka_provider::mock::MockProvider;

    for (cap, measured, blamed) in [
        (Some(900_000), 200_000, true),
        (None, 200_000, false),
        (Some(700_000), 200_000, false),
        (Some(900_000), 870_000, false),
    ] {
        let provider = Arc::new(MockProvider::from_rounds(vec![
            a_round_measuring(measured),
            vec![a_rejection_for_length()],
        ]));
        let (agent, _store) =
            agent_on_a_capped_profile(Arc::clone(&provider) as Arc<dyn Provider>, cap, false).await;
        let error = agent
            .run_turn(
                &mut Conversation::new(),
                crate::TurnInput::from_parts("read the log".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect_err("the rejection ends the turn");
        assert_eq!(
            matches!(error, MekaError::OutputCapTooLarge { .. }),
            blamed,
            "cap {cap:?} beside {measured} measured: {error:?}"
        );
        assert_eq!(
            matches!(error, MekaError::ContextOverflow(_)),
            !blamed,
            "{error:?}"
        );
    }
}

/// A session with no measurement yet, such as one opened from an archive, is sized by what its
/// request sent: the cap explains a rejection there too.
#[tokio::test]
async fn a_request_with_nothing_measured_is_sized_by_what_it_sent() {
    use meka_provider::mock::MockProvider;

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        a_rejection_for_length(),
    ]]));
    let (agent, _store) = agent_on_a_capped_profile(
        Arc::clone(&provider) as Arc<dyn Provider>,
        Some(900_000),
        false,
    )
    .await;
    let mut messages = Conversation::new();
    messages.append(Message::user("x".repeat(600_000)));
    messages.append(Message::assistant_text("read"));
    let error = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go on".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the cap leaves the conversation no room");
    assert!(
        matches!(error, MekaError::OutputCapTooLarge { .. }),
        "{error:?}"
    );
}

/// A compaction whose summary request is rejected for length the cap explains fails naming the
/// cap too, whatever asked for it.
#[tokio::test]
async fn a_compaction_rejected_over_the_output_cap_names_the_cap() {
    use meka_provider::mock::MockProvider;

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        a_rejection_for_length(),
    ]]));
    let (mut agent, store) = agent_on_a_capped_profile(
        Arc::clone(&provider) as Arc<dyn Provider>,
        Some(900_000),
        true,
    )
    .await;
    agent.options.compact_checkpoint = false;
    agent.cells().session_id.set(
        store
            .create_session(None, "capped".to_string())
            .await
            .expect("create session"),
    );
    agent.cells().record_context_tokens(200_000);
    let mut messages = Conversation::new();
    for round in 0..4 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message::assistant_text(format!("answer {round}")));
    }
    let error = agent
        .compact_session(
            &mut messages,
            meka_tools::session::CompactRequest::new(
                meka_base::conversation::CompactionTrigger::Manual,
            ),
            CancellationToken::new(),
        )
        .await
        .expect_err("the summary request is rejected");
    assert!(
        matches!(error, MekaError::OutputCapTooLarge { .. }),
        "{error:?}"
    );
}

/// A notice is not model output, so it must not disable the turn's retry.
///
/// `content_started` exists to stop a retry double-emitting what the user already saw. The
/// Claude providers queue the image-redaction advisory *before* the request is sent, so a
/// notice that set the flag would disable retry from the first event of every image-bearing
/// turn: the next dropped connection would fail outright, having produced nothing, and the user
/// would pay to re-send the images by hand.
#[tokio::test]
async fn a_notice_before_a_dropped_stream_does_not_disable_the_retry() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        // An advisory, then the connection drops with nothing user-visible emitted.
        vec![
            MockEvent::Notice {
                message: "an image was too large and was downscaled".to_string(),
            },
            MockEvent::FailStream {
                message: "connection reset".to_string(),
            },
        ],
        // The retry, which must happen.
        vec![
            MockEvent::Text {
                text: "answered on the retry".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (agent, _store) = agent_for_test(provider_handle).await;

    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn must retry past a notice-then-drop, not fail");

    assert!(
        matches!(outcome, TurnOutcome {
            stop_reason: StopReason::EndTurn,
            ..
        }),
        "the retry must carry the turn to a normal end: {outcome:?}",
    );
    assert!(
        messages
            .iter()
            .any(|message| message.text_content().contains("answered on the retry")),
        "and the retry's answer is what lands in the conversation",
    );
}

/// A call the stream opened and the reply ended without finishing is refused for the
/// arguments that never came and runs as the reply's other calls do: it is shown starting and
/// answered, never dropped as a call nothing will run.
#[tokio::test]
async fn a_call_left_open_at_a_clean_end_is_shown_and_answered_not_dropped() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call_open".to_string(),
                name: "checklist_read".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, recorder) =
        agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn ends");
    let about_the_call: Vec<&str> = recorder
        .events()
        .iter()
        .filter_map(|event| match event {
            EngineEvent::ToolCallDropped { id, .. } if id == "call_open" => Some("dropped"),
            EngineEvent::ToolCallStarted { id, unparsed, .. } if id == "call_open" => {
                assert!(unparsed.is_some(), "refused for its arguments");
                Some("started")
            }
            EngineEvent::ToolCallCompleted { id, .. } if id == "call_open" => Some("completed"),
            _ => None,
        })
        .collect();
    assert_eq!(about_the_call, ["started", "completed"]);
}

/// A part Meka reads nothing from is kept, not shown, so it leaves the turn's retry in place:
/// a stream that fails after one has put nothing on screen a retry would show twice.
#[tokio::test]
async fn an_unread_part_before_a_dropped_stream_does_not_disable_the_retry() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Unrecognized {
                value: serde_json::json!({"type": "server_tool_use"}),
            },
            MockEvent::FailStream {
                message: "connection reset".to_string(),
            },
        ],
        vec![
            MockEvent::Text {
                text: "answered on the retry".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (agent, _store) = agent_for_test(provider_handle).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn retries past an unread part, not fail");
    assert!(
        messages
            .iter()
            .any(|message| message.text_content().contains("answered on the retry")),
        "the retry's answer lands in the conversation"
    );
}

/// A call a retried stream had begun and the retry did not bring again is dropped as one that
/// never got past its arguments, while the call the retry brought runs and is not dropped.
#[tokio::test]
async fn a_call_a_retried_stream_did_not_bring_again_is_dropped_as_composing() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call_a".to_string(),
                name: "checklist_read".to_string(),
            },
            MockEvent::FailRetryable {
                message: "overloaded".to_string(),
                retry_after_secs: Some(0),
            },
        ],
        vec![
            MockEvent::ToolUseStart {
                id: "call_b".to_string(),
                name: "checklist_read".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, recorder) =
        agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the retry carries the turn");

    let dropped: Vec<(String, bool)> = recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EngineEvent::ToolCallDropped { id, started } => Some((id, started)),
            _ => None,
        })
        .collect();
    assert_eq!(dropped, [("call_a".to_string(), false)]);
    assert!(
        recorder.events().iter().any(
            |event| matches!(event, EngineEvent::ToolCallCompleted { id, .. } if id == "call_b")
        ),
        "the call the retry brought runs"
    );
}

/// A provider that numbers its calls brings, on the retry of a stream that failed while a call
/// was composing, a call under the same id. What is dropped is the call the failed attempt left
/// composing, before the retry announces its own; the call the retry brought is started once and
/// runs.
#[tokio::test(start_paused = true)]
async fn a_retried_stream_that_brings_the_same_call_id_again_drops_only_the_composing_call() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call_0".to_string(),
                name: "checklist_read".to_string(),
            },
            MockEvent::FailRetryable {
                message: "overloaded".to_string(),
                retry_after_secs: Some(0),
            },
        ],
        vec![
            MockEvent::ToolUseStart {
                id: "call_0".to_string(),
                name: "checklist_read".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, recorder) =
        agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the retry carries the turn");

    let told: Vec<String> = recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EngineEvent::ToolCallComposing { id, .. } => Some(format!("composing {id}")),
            EngineEvent::ToolCallStarted { id, .. } => Some(format!("started {id}")),
            EngineEvent::ToolCallDropped { id, started } => {
                Some(format!("dropped {id} started={started}"))
            }
            EngineEvent::ToolCallCompleted { id, .. } => Some(format!("completed {id}")),
            _ => None,
        })
        .collect();
    assert_eq!(
        told,
        [
            "composing call_0",
            "dropped call_0 started=false",
            "composing call_0",
            "started call_0",
            "completed call_0",
        ],
        "the composing call is dropped before the retry announces its own, which is started once \
         and runs"
    );
}

/// A retried attempt rebuilds the body and reports the same redaction again; the session
/// counts it once and the user reads it once.
#[tokio::test]
async fn a_retried_attempt_reporting_the_same_redaction_is_counted_and_shown_once() {
    use meka_base::conversation::RedactedImage;
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let redaction = || MockEvent::Redaction {
        images: 1,
        bytes: 4,
        positions: vec![RedactedImage {
            from_end: 1,
            block: 1,
            item: None,
        }],
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![redaction(), MockEvent::FailRetryable {
            message: "overloaded".to_string(),
            retry_after_secs: Some(0),
        }],
        vec![
            redaction(),
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, recorder) =
        agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the retry carries the turn");

    let snapshot = agent.session_stats_snapshot();
    assert_eq!(snapshot.redactions, 1);
    assert_eq!(snapshot.redacted_images, 1);
    assert_eq!(snapshot.redacted_bytes, 4);
    let shown = recorder
        .events()
        .iter()
        .filter(|event| matches!(event, EngineEvent::Notice(notice) if notice.redaction.is_some()))
        .count();
    assert_eq!(shown, 1, "the same redaction is announced once");
}

/// A round that a provider rejects after its request's budget reported a redaction is sent
/// again, degraded, and reports the same redaction: the session counts it once and the user
/// reads it once, as for a retried attempt.
#[tokio::test]
async fn a_degraded_round_reporting_the_same_redaction_is_counted_and_shown_once() {
    use meka_base::conversation::RedactedImage;
    use meka_provider::mock::MockStopReason;

    let redaction = || MockEvent::Redaction {
        images: 1,
        bytes: 4,
        positions: vec![RedactedImage {
            from_end: 1,
            block: 1,
            item: None,
        }],
    };
    let (agent, _provider, _store, _session_id, recorder) = agent_with_session(vec![
        vec![redaction(), MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        vec![
            redaction(),
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ])
    .await;
    let mut messages = Conversation::new();
    ask(&agent, &mut messages, "look", vec![image_source()])
        .await
        .expect("the degraded retry carries the turn");

    let snapshot = agent.session_stats_snapshot();
    assert_eq!(snapshot.redactions, 1);
    assert_eq!(snapshot.redacted_images, 1);
    let shown = recorder
        .events()
        .iter()
        .filter(|event| matches!(event, EngineEvent::Notice(notice) if notice.redaction.is_some()))
        .count();
    assert_eq!(shown, 1, "the same redaction is announced once");
}

/// A degrade whose retry then fails for a reason that is no verdict on the content puts the
/// content back and says so, as a degrade with no tier left after it does.
#[tokio::test]
async fn a_degrade_whose_retry_fails_otherwise_says_the_content_is_back() {
    let (agent, _provider, _store, _session_id, recorder) = agent_with_session(vec![
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        vec![MockEvent::Fail {
            message: "the gateway broke".to_string(),
        }],
    ])
    .await;
    let mut messages = Conversation::new();
    ask(&agent, &mut messages, "look", vec![image_source()])
        .await
        .expect_err("the retry failed");
    assert!(
        holds_an_image(&messages),
        "precondition: the image is back in the conversation"
    );
    let said = notices(&recorder);
    assert!(
        said_the_degrade_then_its_undo(&said),
        "the degrade and then its undo are said: {said:?}"
    );
}

/// Whether `said` tells of a degrade and then of its content back in the session.
fn said_the_degrade_then_its_undo(said: &[String]) -> bool {
    let degraded = said
        .iter()
        .position(|notice| notice.contains("retrying without some of it"));
    let back = said
        .iter()
        .position(|notice| notice.contains("is back in the session"));
    degraded.is_some() && back > degraded
}

/// Whether the image a turn attached is in `messages`.
fn holds_an_image(messages: &Conversation) -> bool {
    messages
        .as_slice()
        .iter()
        .flat_map(|message| &message.content)
        .any(|block| matches!(block, ContentBlock::Image { .. }))
}

/// A turn stopped once it has announced a degrade, before the degraded retry goes, puts the
/// content back and says so.
#[tokio::test]
async fn a_turn_stopped_before_its_degraded_retry_says_the_content_is_back() {
    let (mut agent, provider, _store, _session_id, _recorder) = agent_with_session(vec![
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        text_round("never asked"),
    ])
    .await;
    let cancellation = crate::TurnCancellation::new();
    let events = Arc::new(StopsAt {
        awaited: |event| {
            matches!(event, EngineEvent::Notice(notice)
                if notice.text.contains("retrying without some of it"))
        },
        cancellation: cancellation.clone(),
        told: meka_base::ports::testing::Recorder::new(),
    });
    agent.cells.events = events.clone();
    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look".to_string(), vec![image_source()])
                .expect("a prompt"),
            cancellation,
        )
        .await;
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "{outcome:?}"
    );
    assert_eq!(provider.streams().len(), 1, "the degraded retry never went");
    assert!(holds_an_image(&messages), "precondition: the image is back");
    let said = notices(&events.told);
    assert!(said_the_degrade_then_its_undo(&said), "{said:?}");
}

/// A degraded retry the provider accepts, whose prompt then still cannot be saved, puts the
/// content back as the turn fails, and says so.
#[tokio::test]
async fn a_degrade_put_back_for_a_prompt_the_store_cannot_take_says_the_content_is_back() {
    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        text_round("without the image"),
    ]));
    let (mut agent, store) =
        agent_at_for_test(Arc::clone(&provider) as Arc<dyn Provider>, &path).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("create session");
    agent.cells().session_id.set(session_id);
    hide_messages_table(&path, true);

    let mut messages = Conversation::new();
    let outcome = ask(&agent, &mut messages, "look", vec![image_source()]).await;
    assert!(
        matches!(outcome, Err(MekaError::Database(_))),
        "{outcome:?}"
    );
    assert_eq!(
        provider.streams().len(),
        2,
        "precondition: the degraded retry was accepted"
    );
    assert!(holds_an_image(&messages), "precondition: the image is back");
    let said = notices(&recorder);
    assert!(said_the_degrade_then_its_undo(&said), "{said:?}");
}

/// A redaction is counted against the session the request belonged to, from the notice the
/// provider sends, because the provider is cached per profile and serves every session on it.
#[tokio::test]
async fn a_redaction_notice_is_counted_on_the_sessions_stats() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Redaction {
            images: 2,
            bytes: 4_000_000,
            positions: Vec::new(),
        },
        MockEvent::Text {
            text: "done".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (agent, _store) = agent_for_test(provider_handle).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn completes");

    let snapshot = agent.session_stats_snapshot();
    assert_eq!(snapshot.redactions, 1);
    assert_eq!(snapshot.redacted_images, 2);
    assert_eq!(snapshot.redacted_bytes, 4_000_000);
}

/// A turn's rounds report their usage as they complete, and a later round failing does not
/// unspend them: the tokens are kept on the session, as compaction's are, without counting a
/// turn that never finished.
#[tokio::test]
async fn a_failed_turn_keeps_the_usage_its_rounds_reported() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Usage { input_tokens: 1234 },
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "checklist_read".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![MockEvent::Fail {
            message: "fixture failure after a paid round".to_string(),
        }],
    ]));
    let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (agent, store) = agent_for_test(provider_handle).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the second round fails the turn");

    let snapshot = agent.session_stats_snapshot();
    assert_eq!(
        snapshot.input_tokens, 1234,
        "the first round's spend is kept"
    );
    assert_eq!(
        snapshot.turns, 0,
        "without counting a turn that never finished"
    );
    let persisted = store
        .load_session_stats(agent.session_id().expect("a session"))
        .await
        .expect("the row's stats");
    assert_eq!(persisted.input_tokens, 1234, "and it reached the row");
}

/// What a turn stores: one user message of two blocks, the context Meka injected and the words
/// as typed, in that order, so a reader of the row can take the words alone.
#[tokio::test]
async fn a_turn_stores_its_context_and_its_words_as_two_blocks() {
    use meka_base::conversation::Event;
    use meka_provider::mock::MockProvider;

    let provider = Arc::new(MockProvider::from_rounds(vec![text_round("ok")]));
    let (agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    agent.cells().session_id.set(session_id);
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello there".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn completes");

    let events = store.load_events(session_id).await.expect("load");
    let Some(Event::Append(stored)) = events.first() else {
        panic!("the first event is the user turn: {events:?}");
    };
    assert_eq!(stored.content.len(), 2, "{stored:?}");
    assert!(
        matches!(
            &stored.content[0],
            ContentBlock::TurnContext { text } if text.contains("[Permission context]")
        ),
        "{stored:?}"
    );
    assert_eq!(stored.content[1], ContentBlock::Text {
        text: "hello there".to_string(),
        provider_fields: None,
    });
    assert_eq!(stored.text_content(), "hello there");
}

/// The summarizer's copy of a turn truncates the context block as it does a long prompt: the
/// block is the larger of the two on most turns, and the summary needs no more of it.
#[test]
fn the_summarizer_truncates_the_context_block_too() {
    let mut content = vec![
        ContentBlock::TurnContext {
            text: "x".repeat(5_000),
        },
        ContentBlock::Text {
            text: "short".to_string(),
            provider_fields: None,
        },
    ];
    super::turn::strip_images_and_truncate(&mut content);
    let ContentBlock::TurnContext { text } = &content[0] else {
        panic!("the block keeps its type: {content:?}");
    };
    assert!(text.len() < 2_000, "{}", text.len());
    assert!(text.contains("truncated for compaction"));
    assert_eq!(content[1], ContentBlock::Text {
        text: "short".to_string(),
        provider_fields: None,
    });
}

/// A tool call's long arguments are cut for the summarizer as a long result is: a session that
/// wrote large files overflows on them, and an emergency summary that sent them whole would
/// overflow the same way.
#[test]
fn the_summarizer_truncates_a_tool_call_s_long_arguments() {
    let mut content = vec![ContentBlock::ToolUse {
        id: "call".to_string(),
        name: "file_write".to_string(),
        input: serde_json::json!({"path": "a.txt", "content": "x".repeat(50_000)}),
        unparsed: None,
        provider_fields: None,
    }];
    super::turn::strip_images_and_truncate(&mut content);
    let ContentBlock::ToolUse { input, .. } = &content[0] else {
        panic!("the block keeps its type: {content:?}");
    };
    assert_eq!(input["path"], "a.txt");
    let written = input["content"].as_str().expect("a string still");
    assert!(written.len() < 2_000, "{}", written.len());
    assert!(written.contains("truncated for compaction"));
}

/// A redaction the budget reports is recorded on the conversation, once: the image the
/// provider redacted from the body is the placeholder in the view and on disk from then on, so
/// the next request carries the placeholder rather than redacting the image all over again.
#[tokio::test]
async fn a_redaction_is_recorded_once_and_the_next_request_sends_the_placeholder() {
    use meka_base::conversation::{Event, RedactedImage};
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Redaction {
                images: 1,
                bytes: 4,
                // The request the mock answers is [user(image), assistant, user(prompt)]: the
                // image sits three from the end, second block of its message.
                positions: vec![RedactedImage {
                    from_end: 3,
                    block: 1,
                    item: None,
                }],
            },
            // A tool call the registry does not have, so the loop answers it with an error
            // and sends a second request inside the same turn.
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "nonexistent".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("noted"),
        text_round("again"),
    ]));
    let (mut agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    // Blocking, so the mock records the messages behind each request in `completions`.
    agent.options.streaming = false;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("session");
    agent.cells().session_id.set(session_id);
    for event in [
        Event::Append(Message::user_with_images("look", vec![image_source()])),
        Event::Append(Message::assistant_text("seen")),
    ] {
        store
            .save_event_marking_inbox(session_id, &event, &[], None)
            .await
            .expect("seed the conversation");
    }
    let mut events = store.load_events(session_id).await.expect("load");
    store
        .inline_blobs_for_test(&mut events)
        .await
        .expect("inline");
    let mut messages = Conversation::from_events(events);

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn completes");

    let placeholder = |message: &Message| {
        matches!(
            &message.content[1],
            ContentBlock::HarnessNote { note } if note == meka_base::conversation::BUDGET_REDACTION_NOTE
        )
    };
    assert!(
        placeholder(&messages.as_slice()[0]),
        "the view carries the placeholder: {:?}",
        messages.as_slice()[0].content
    );
    let stored = store.load_events(session_id).await.expect("load again");
    assert!(
        stored
            .iter()
            .any(|event| matches!(event, Event::Redact { images } if images.len() == 1)),
        "the redaction is on disk as its own event: {stored:?}"
    );
    assert!(
        placeholder(&Conversation::from_events(stored).as_slice()[0]),
        "and a resume replays it into the same placeholder"
    );

    // Every later request is built from the recorded view, so nothing is left to redact: the
    // tool loop's second round inside the same turn, and the next turn.
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("more".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the second turn completes");
    let sent = provider.completions();
    assert_eq!(
        sent.len(),
        3,
        "two rounds in the first turn, one in the second"
    );
    assert!(
        placeholder(&sent[1][0]),
        "the same turn's next round carries the placeholder, not the image: {:?}",
        sent[1][0].content
    );
    assert!(
        placeholder(&sent[2][0]),
        "and so does the next turn: {:?}",
        sent[2][0].content
    );
}

/// The same count on the blocking path, where the advisory rides on the return rather than the
/// stream: sub-agents and auto-compaction run this way.
#[tokio::test]
async fn a_redaction_reported_without_a_stream_is_counted_too() {
    use meka_provider::mock::{MockEvent, MockProvider};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::Redaction {
            images: 1,
            bytes: 2_000_000,
            positions: Vec::new(),
        },
        MockEvent::Text {
            text: "done".to_string(),
        },
    ]]));
    let (mut agent, _recorder) =
        agent_recording_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    agent.options.streaming = false;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("go".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn completes");

    let snapshot = agent.session_stats_snapshot();
    assert_eq!(snapshot.redactions, 1);
    assert_eq!(snapshot.redacted_images, 1);
    assert_eq!(snapshot.redacted_bytes, 2_000_000);
}

/// The emergency arm, actually reached: an overflow the agent can compact away is compacted
/// and the turn retried once. Its sibling above exercises the case where the guard
/// short-circuits, since `agent_for_test`'s `auto_compact: false` and `context_window: 0`
/// keep `recover_from_context_overflow` from being called there.
#[tokio::test]
async fn an_overflow_it_can_compact_away_is_compacted_and_retried_once() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        // The turn's first request: too large.
        vec![MockEvent::FailContextOverflow {
            message: "prompt is too long: 250000 tokens > 200000 maximum".to_string(),
        }],
        // The summarizer, which `CompactionTrigger::Emergency` always runs through `complete`.
        vec![
            MockEvent::Text {
                text: "the log said everything was fine".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        // The retry, against the compacted conversation.
        vec![
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let provider_handle: Arc<dyn Provider> = Arc::clone(&provider) as Arc<dyn Provider>;
    let (agent, _store) = agent_that_compacts_for_test(provider_handle).await;

    // Long enough to have something to compact: the split keeps everything as head below five
    // messages, so a shorter conversation has no summary to make and correctly surfaces.
    let mut messages = Conversation::new();
    for round in 0..4 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message::assistant_text(format!("answer {round}")));
    }

    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("summarize the log".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the compacted retry must succeed");
    assert!(
        matches!(outcome, TurnOutcome {
            stop_reason: StopReason::EndTurn,
            ..
        }),
        "the retry must end the turn cleanly: {outcome:?}",
    );

    assert_eq!(
        provider.completions().len(),
        1,
        "the emergency summarizer must have run",
    );
    assert_eq!(
        provider.streams().len(),
        2,
        "the turn is attempted once, compacted, and attempted once more",
    );
    // The retry is the point: it must carry less than the request that overflowed.
    let requests = provider.streams();
    assert!(
        requests[1].messages.len() < requests[0].messages.len(),
        "the retry sent {} messages against the original's {}; compaction achieved nothing",
        requests[1].messages.len(),
        requests[0].messages.len(),
    );
}

/// A stop during an emergency compaction's summarizer call ends the call: the compaction is
/// incidental to the work the stop ended, so its summary is neither waited out nor paid for,
/// and the turn ends as stopped. The reply is held on a gate the test opens only once the turn
/// has been polled after the stop, so a summary that arrived would be on the compaction's
/// record.
#[tokio::test]
async fn a_stop_during_an_emergency_summary_ends_the_call_and_the_turn() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let gate = CancellationToken::new();
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailContextOverflow {
            message: "prompt is too long: 250000 tokens > 200000 maximum".to_string(),
        }],
        vec![
            MockEvent::Hold { gate: gate.clone() },
            MockEvent::Text {
                text: "a summary nobody waits for".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, store) =
        agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    let mut messages = Conversation::new();
    for round in 0..4 {
        messages.append(Message::user(format!("question {round}")));
        messages.append(Message::assistant_text(format!("answer {round}")));
    }

    let cancellation = crate::TurnCancellation::new();
    let stop = async {
        while provider.completions().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        cancellation.cancel(CancelReason::Client);
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        gate.cancel();
    };
    let (outcome, ()) = tokio::join!(
        agent.run_turn(
            &mut messages,
            crate::TurnInput::from_parts("summarize the log".to_string(), Vec::new())
                .expect("a prompt"),
            cancellation.clone(),
        ),
        stop
    );
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "the turn ends as stopped: {outcome:?}"
    );
    let session_id = agent.session_id().expect("the turn's session");
    let stopped: Vec<meka_base::conversation::FailedCompaction> = store
        .load_events(session_id)
        .await
        .expect("events")
        .into_iter()
        .filter_map(|event| match event {
            meka_base::conversation::Event::CompactionFailed(failure) => Some(failure),
            _ => None,
        })
        .collect();
    assert_eq!(stopped.len(), 1, "the compaction ended: {stopped:?}");
    assert!(
        stopped[0].error.is_none() && stopped[0].summarizer.is_empty(),
        "stopped with no summary waited out: {stopped:?}"
    );
    assert_eq!(
        provider.streams().len(),
        1,
        "nothing is sent after the stop"
    );
}

/// A retryable failure on the first attempt costs a retry, not the turn.
///
/// The mock hands back a [`MekaError::RetryableProvider`] directly, so nothing here reaches
/// `provider_transport_error`; the classification is pinned by
/// `error::tests::a_provider_call_that_never_answered_is_retryable` and the Anthropic messages
/// test that reports an unreachable endpoint as retryable. This pins the loop: a failure typed
/// this way is retried and leaves no trace in the conversation for a later turn to resend.
#[tokio::test]
async fn run_turn_retries_a_call_that_never_answered() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailRetryable {
            message: "HTTP request failed (body 2.0 MiB): connection reset".to_string(),
            retry_after_secs: None,
        }],
        vec![
            MockEvent::Text {
                text: "Here is the chart.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, _store) = agent_for_test(provider.clone()).await;

    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("read the chart".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn survives a first attempt that got no response");
    assert_eq!(outcome, TurnOutcome::of(StopReason::EndTurn));
    assert_eq!(
        provider.streams().len(),
        2,
        "one attempt that failed and one that did not"
    );
    assert!(
        messages
            .iter()
            .flat_map(|message| message.content.iter())
            .any(
                |block| matches!(block, ContentBlock::Text { text, .. } if text.contains("chart"))
            ),
        "the answer from the surviving attempt is what lands in the conversation"
    );
    assert!(
        !messages
            .iter()
            .any(|message| message.text_content().contains("connection reset")),
        "and the failure that was retried away leaves no trace to resend"
    );
}

/// The whole point of the feature: a rejection of content Meka just appended must not end the
/// turn, and the repair must be persisted so a resume doesn't walk back into it.
#[tokio::test]
async fn run_turn_degrades_rejected_content_and_continues() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        vec![
            MockEvent::Text {
                text: "I could not see that image.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, store) = agent_for_test(provider).await;

    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn recovers instead of dying");
    assert_eq!(outcome, TurnOutcome::of(StopReason::EndTurn));

    // The image is gone from the live conversation, replaced by an explanation.
    let user = &messages.as_slice()[0];
    assert!(
        user.content
            .iter()
            .all(|block| !matches!(block, ContentBlock::Image { .. })),
        "the refused image must not survive in the conversation"
    );
    assert!(
        user.wire_text().contains("image/jpeg"),
        "carries the reason"
    );

    // And it is gone on disk too, or the next resume would re-poison the session.
    let session_id = agent.session_id().expect("session created");
    let reloaded =
        Conversation::from_events(store.load_events(session_id).await.expect("load events"));
    assert!(
        reloaded
            .iter()
            .flat_map(|message| message.content.iter())
            .all(|block| !matches!(block, ContentBlock::Image { .. })),
        "the repair must be persisted, not just applied in memory"
    );
}

/// A turn whose provider rejects the signature of a thinking block from an earlier turn, as
/// Claude does once the conversation ahead of the block has changed, is retried without the
/// conversation's Claude thinking, and the removal is persisted so a resume sends what was
/// accepted. The degrade tiers, which reach only this turn's content, are not what answers it.
#[tokio::test]
async fn a_rejected_thinking_signature_is_answered_by_the_conversation_without_its_thinking() {
    use meka_base::conversation::OpaqueReasoning;
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};
    let provider = Arc::new(MockProvider::from_rounds(vec![
        thinking_round("the first reasoning", "the first answer"),
        vec![MockEvent::FailInvalidRequest {
            message: meka_base::error::THINKING_BINDING_REJECTION_FOR_TEST.to_string(),
        }],
        vec![
            MockEvent::Text {
                text: "the second answer".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (mut agent, store) = agent_for_test(provider.clone()).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let mut messages = Conversation::new();
    for prompt in ["first", "second"] {
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::TurnInput::from_parts(prompt.to_string(), Vec::new()).expect("a prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect("the turn recovers instead of dying");
        assert_eq!(outcome, TurnOutcome::of(StopReason::EndTurn));
    }

    let streams = provider.streams();
    assert_eq!(
        streams.len(),
        3,
        "the turn, the rejected request, the retry"
    );
    assert!(carries_claude_thinking(&streams[1].messages));
    assert!(!carries_claude_thinking(&streams[2].messages));
    assert!(
        notices(&recorder).contains(&THINKING_RETRY_NOTICE.to_string()),
        "the retry says so: {:?}",
        notices(&recorder)
    );
    assert_eq!(
        streams[2].messages.last().map(Message::text_content),
        Some("second".to_string()),
        "the retry is the same turn"
    );

    let session_id = agent.session_id().expect("session created");
    let events = store.load_events(session_id).await.expect("load events");
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, meka_base::conversation::Event::Unsign))
            .count(),
        1,
        "recorded by reference, once: {events:?}"
    );
    let reloaded = Conversation::from_events(events);
    assert!(
        reloaded
            .as_slice()
            .last()
            .is_some_and(|reply| reply.text_content() == "the second answer"),
        "the reply after it"
    );
    assert!(!carries_claude_thinking(reloaded.as_slice()), "persisted");
    assert!(
        reloaded
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(
                block,
                ContentBlock::Thinking { parts, opaque: None, .. }
                    if meka_base::conversation::reasoning_text(parts) == "the first reasoning"
            )),
        "the reasoning stays readable"
    );
    assert!(
        !reloaded
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::Thinking {
                opaque: Some(OpaqueReasoning::Signed { .. }),
                ..
            })),
        "no signature survives"
    );
}

/// A rejection of what a turn added, which the degrade tiers answer when nothing was switched.
fn rejected() -> Vec<MockEvent> {
    vec![MockEvent::FailInvalidRequest {
        message: "Invalid 'input[1].content': array too long.".to_string(),
    }]
}

/// Run a turn on `messages` asking `words` with `images`.
async fn ask(
    agent: &Agent,
    messages: &mut Conversation,
    words: &str,
    images: Vec<ImageSource>,
) -> Result<TurnOutcome> {
    agent
        .run_turn(
            messages,
            crate::TurnInput::from_parts(words.to_string(), images).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
}

/// Whether `recorder` was told how to go on after a switch from `previous`.
fn told_to_switch_back(recorder: &meka_base::ports::testing::Recorder, previous: &str) -> bool {
    notices(recorder).contains(&switch_rejected_notice(previous, Refuser::Provider))
}

/// The first request after a switch carries a conversation another profile produced, so its
/// rejection is the switcher's to handle: nothing of the turn is degraded, and the warning
/// says how to go on. Without the switch, the same rejection degrades the turn's attachment.
#[tokio::test]
async fn a_rejection_right_after_a_switch_is_not_degraded_and_says_how_to_go_on() {
    for switched in [true, false] {
        let (agent, provider, _store, _session_id, recorder) = agent_with_session(vec![
            text_round("first answer"),
            rejected(),
            text_round("without the image"),
        ])
        .await;
        let mut messages = Conversation::new();
        ask(&agent, &mut messages, "first", Vec::new())
            .await
            .expect("the first turn");
        if switched {
            agent.set_provider(meka_provider::ResolvedProfile {
                provider: provider.clone(),
                profile: "other".to_string(),
                context_window: 200_000,
                vision: true,
                max_output_tokens: None,
            });
        }
        let outcome = ask(&agent, &mut messages, "look", vec![image_source()]).await;
        assert_eq!(
            outcome.is_ok(),
            !switched,
            "switched {switched}: {outcome:?}"
        );
        assert_eq!(
            provider.streams().len(),
            if switched { 2 } else { 3 },
            "switched {switched}: a degraded retry only without the switch"
        );
        assert_eq!(
            told_to_switch_back(&recorder, "test-profile"),
            switched,
            "{:?}",
            notices(&recorder)
        );
    }
}

/// A provider that answers as `inner` does but for its stream numbered `refused`, which Meka
/// refuses before anything is sent, as it refuses a request over the profile's
/// `max_request_bytes`.
struct RefusesOneForSize {
    inner: Arc<MockProvider>,
    refused: usize,
    streams: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for RefusesOneForSize {
    async fn complete(
        &self,
        request: meka_provider::CompletionRequest<'_>,
        cancellation: CancellationToken,
    ) -> Result<meka_provider::Completion> {
        self.inner.complete(request, cancellation).await
    }

    async fn stream(
        &self,
        request: meka_provider::CompletionRequest<'_>,
        event_sender: tokio::sync::mpsc::Sender<meka_provider::StreamEvent>,
        cancellation: CancellationToken,
    ) -> Result<()> {
        let stream = self
            .streams
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if stream == self.refused {
            return Err(MekaError::RequestTooLarge(
                "request body is 9 MiB, over this profile's `max_request_bytes` of 8 MiB; run \
                 `/compact`"
                    .to_string(),
            ));
        }
        self.inner.stream(request, event_sender, cancellation).await
    }
}

/// Meka's own refusal of a request over the profile's size limit is a verdict on the body as a
/// provider's rejection is: right after a switch it is the switcher's to handle, nothing of the
/// turn is degraded and the warning says how to go on, and without one the turn's attachment is
/// degraded. Either way nothing says a provider judged a request none was sent.
#[tokio::test]
async fn a_refusal_for_size_right_after_a_switch_is_not_degraded_and_is_said_as_meka_s() {
    for switched in [true, false] {
        let inner = Arc::new(MockProvider::from_rounds(vec![
            text_round("first answer"),
            text_round("without the image"),
        ]));
        let refusing = Arc::new(RefusesOneForSize {
            inner: Arc::clone(&inner),
            refused: 1,
            streams: std::sync::atomic::AtomicUsize::new(0),
        });
        let (agent, _provider, _store, _session_id, recorder) =
            agent_with_session(Vec::new()).await;
        let serving = |profile: &str| meka_provider::ResolvedProfile {
            provider: refusing.clone(),
            profile: profile.to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        };
        agent.set_provider(serving("test-profile"));
        let mut messages = Conversation::new();
        ask(&agent, &mut messages, "first", Vec::new())
            .await
            .expect("the first turn");
        if switched {
            agent.set_provider(serving("other"));
        }
        let outcome = ask(&agent, &mut messages, "look", vec![image_source()]).await;
        assert_eq!(
            outcome.is_ok(),
            !switched,
            "switched {switched}: {outcome:?}"
        );
        assert_eq!(
            inner.streams().len(),
            if switched { 1 } else { 2 },
            "switched {switched}: a degraded retry only without the switch"
        );
        assert_eq!(
            notices(&recorder).contains(&switch_rejected_notice("test-profile", Refuser::Meka)),
            switched,
            "{:?}",
            notices(&recorder)
        );
        let notes = messages
            .as_slice()
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::HarnessNote { note } => Some(note.clone()),
                _ => None,
            });
        let said: Vec<String> = notices(&recorder).into_iter().chain(notes).collect();
        assert!(
            !said.iter().any(|text| text.contains("provider")),
            "switched {switched}: {said:?}"
        );
    }
}

/// A compaction that kept no turn leaves nothing another profile produced in the context, so
/// the first request after a switch that follows it is no switch: its rejection degrades the
/// turn's attachment, and nothing is said of switching back.
#[tokio::test]
async fn a_switch_after_a_compaction_that_kept_no_turn_is_no_switch() {
    let (agent, provider, _store, _session_id, recorder) = agent_with_session(vec![
        text_round("first answer"),
        text_round("a summary"),
        rejected(),
        text_round("without the image"),
    ])
    .await;
    let mut messages = Conversation::new();
    ask(&agent, &mut messages, "first", Vec::new())
        .await
        .expect("the first turn");
    agent
        .compact_session(
            &mut messages,
            meka_tools::session::CompactRequest::new(
                meka_base::conversation::CompactionTrigger::Manual,
            ),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("the compaction");
    agent.set_provider(meka_provider::ResolvedProfile {
        provider: provider.clone(),
        profile: "other".to_string(),
        context_window: 200_000,
        vision: true,
        max_output_tokens: None,
    });
    ask(&agent, &mut messages, "look", vec![image_source()])
        .await
        .expect("the degraded retry answers");
    assert!(
        provider
            .streams()
            .last()
            .and_then(|request| request.messages.last())
            .is_some_and(|prompt| prompt
                .content
                .iter()
                .all(|block| !matches!(block, ContentBlock::Image { .. }))),
        "the retry that answered went without the image"
    );
    assert!(
        !told_to_switch_back(&recorder, "test-profile"),
        "{:?}",
        notices(&recorder)
    );
}

/// A change of the profile's model is a switch too, within one process, where the model the
/// provider names is known on both sides.
#[tokio::test]
async fn a_model_change_within_one_process_is_a_switch() {
    let (agent, _provider, _store, _session_id, recorder) = agent_with_session_over(
        MockProvider::from_rounds(vec![text_round("first answer")]).naming_model("model-a"),
    )
    .await;
    let mut messages = Conversation::new();
    ask(&agent, &mut messages, "first", Vec::new())
        .await
        .expect("the first turn");
    let changed = Arc::new(
        MockProvider::from_rounds(vec![rejected(), text_round("without the image")])
            .naming_model("model-b"),
    );
    agent.set_provider(meka_provider::ResolvedProfile {
        provider: changed.clone(),
        profile: "test-profile".to_string(),
        context_window: 200_000,
        vision: true,
        max_output_tokens: None,
    });
    ask(&agent, &mut messages, "look", vec![image_source()])
        .await
        .expect_err("rejected");
    assert_eq!(changed.streams().len(), 1, "no degraded retry");
    assert!(
        told_to_switch_back(&recorder, "test-profile"),
        "{:?}",
        notices(&recorder)
    );
}

/// An outage is no verdict on the conversation, so one that outlives its retries right after
/// a switch takes the reprieve and then degrades, as it would without the switch.
#[tokio::test(start_paused = true)]
async fn an_outage_right_after_a_switch_takes_the_reprieve_then_degrades() {
    let (agent, _provider, _store, _session_id, recorder) =
        agent_with_session(vec![text_round("first answer")]).await;
    let mut messages = Conversation::new();
    ask(&agent, &mut messages, "first", Vec::new())
        .await
        .expect("the first turn");
    let mut rounds = one_spent_retry_sequence();
    rounds.extend(one_spent_retry_sequence());
    rounds.push(text_round("I could not see that image."));
    let other = Arc::new(MockProvider::from_rounds(rounds));
    agent.set_provider(meka_provider::ResolvedProfile {
        provider: other.clone(),
        profile: "other".to_string(),
        context_window: 200_000,
        vision: true,
        max_output_tokens: None,
    });
    ask(&agent, &mut messages, "look", vec![image_source()])
        .await
        .expect("degraded, not failed");
    let sent = other.streams();
    assert!(
        sent.last()
            .and_then(|request| request.messages.last())
            .is_some_and(|prompt| prompt
                .content
                .iter()
                .all(|block| !matches!(block, ContentBlock::Image { .. }))),
        "the retry that answered went without the image"
    );
    assert!(
        !told_to_switch_back(&recorder, "test-profile"),
        "{:?}",
        notices(&recorder)
    );
}

/// A sub-agent's rejection after a switch fails its turn undegraded, and says nothing: the
/// failure reaches its parent, on whose screen a notice to compact would compact the parent.
#[tokio::test]
async fn a_sub_agent_s_rejection_right_after_a_switch_says_nothing() {
    let (mut agent, provider, _store, _session_id, recorder) = agent_with_session(vec![
        text_round("first answer"),
        rejected(),
        text_round("without the image"),
    ])
    .await;
    agent.role = crate::AgentRole::Worker(crate::WorkerLineage {
        prompt_id: None,
        parent_agent_id: None,
        root_session_id: None,
    });
    let mut messages = Conversation::new();
    ask(&agent, &mut messages, "first", Vec::new())
        .await
        .expect("the first turn");
    agent.set_provider(meka_provider::ResolvedProfile {
        provider: provider.clone(),
        profile: "other".to_string(),
        context_window: 200_000,
        vision: true,
        max_output_tokens: None,
    });
    ask(&agent, &mut messages, "look", vec![image_source()])
        .await
        .expect_err("rejected");
    assert_eq!(provider.streams().len(), 2, "no degraded retry");
    assert!(
        !told_to_switch_back(&recorder, "test-profile"),
        "{:?}",
        notices(&recorder)
    );
}

/// A profile the stored replies name that is no longer configured, as a rename leaves its old
/// name in the history, says nothing of what serves now: no switch is assumed, and the
/// rejection degrades the turn's attachment.
#[tokio::test]
async fn a_reply_from_a_profile_no_longer_configured_is_no_switch() {
    let (agent, _provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("first answer")]).await;
    let mut messages = Conversation::new();
    ask(&agent, &mut messages, "first", Vec::new())
        .await
        .expect("the first turn");
    drop(agent);

    let provider = Arc::new(MockProvider::from_rounds(vec![
        rejected(),
        text_round("without the image"),
    ]));
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    let renamed = crate::testing::build_test_agent_on(
        meka_tools::session::SessionMaterials {
            providers: Arc::new(meka_provider::ProviderRegistry::for_test(
                store.token_store(),
                &["renamed"],
            )),
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        meka_provider::ResolvedProfile {
            provider: provider.clone(),
            profile: "renamed".to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        },
        recorder.clone(),
        recorder.clone(),
        meka_tools::ToolRegistry::for_test(Vec::new()),
    );
    renamed.cells().session_id.set(session_id);
    let mut messages =
        Conversation::from_events(store.load_events(session_id).await.expect("load events"));
    ask(&renamed, &mut messages, "look", vec![image_source()])
        .await
        .expect("the degraded retry answers");
    assert_eq!(provider.streams().len(), 2, "a degraded retry");
    assert!(
        !told_to_switch_back(&recorder, "test-profile"),
        "{:?}",
        notices(&recorder)
    );
}

/// A session resumed under another profile has its first request after the switch judged as
/// one, though this process sent nothing before it: the stored replies say what served the
/// conversation.
#[tokio::test]
async fn a_rejection_right_after_a_resume_under_another_profile_is_not_degraded() {
    let (agent, _provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("first answer")]).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("first".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the first turn");
    drop(agent);

    let provider = Arc::new(MockProvider::from_rounds(vec![rejected(), rejected()]));
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    let resumed = crate::testing::build_test_agent_on(
        meka_tools::session::SessionMaterials::for_test(store.clone()),
        meka_provider::ResolvedProfile {
            provider: provider.clone(),
            profile: "other".to_string(),
            context_window: 200_000,
            vision: true,
            max_output_tokens: None,
        },
        recorder.clone(),
        recorder.clone(),
        meka_tools::ToolRegistry::for_test(Vec::new()),
    );
    resumed.cells().session_id.set(session_id);
    let mut messages =
        Conversation::from_events(store.load_events(session_id).await.expect("load events"));
    resumed
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("rejected");
    assert_eq!(provider.streams().len(), 1, "no degraded retry");
    assert!(
        told_to_switch_back(&recorder, "test-profile"),
        "{:?}",
        notices(&recorder)
    );
}

/// A removal the provider rejects too was not the fix: the thinking goes back as it was, the
/// store keeps no trace of the attempt, and the turn is not retried a third time.
#[tokio::test]
async fn a_rejection_the_removal_does_not_answer_puts_the_thinking_back() {
    use meka_provider::mock::{MockEvent, MockProvider};
    let rejection = || {
        vec![MockEvent::FailInvalidRequest {
            message: meka_base::error::THINKING_BINDING_REJECTION_FOR_TEST.to_string(),
        }]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        thinking_round("the first reasoning", "the first answer"),
        rejection(),
        rejection(),
    ]));
    let (agent, store) = agent_for_test(provider.clone()).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("first".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the first turn");
    let error = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("second".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("rejected twice");
    assert!(error.rejects_thinking_signature(), "{error}");
    assert_eq!(provider.streams().len(), 3, "one retry, not a loop");
    assert!(carries_claude_thinking(messages.as_slice()), "put back");

    let session_id = agent.session_id().expect("session created");
    let events = store.load_events(session_id).await.expect("load events");
    assert!(
        !events.iter().any(|event| matches!(
            event,
            meka_base::conversation::Event::Repair { .. } | meka_base::conversation::Event::Unsign
        )),
        "{events:?}"
    );
    assert!(carries_claude_thinking(
        Conversation::from_events(events).as_slice()
    ));
}

/// A round that thinks under a Claude signature and then answers.
fn thinking_round(thinking: &str, answer: &str) -> Vec<meka_provider::mock::MockEvent> {
    use meka_provider::mock::{MockEvent, MockStopReason};
    vec![
        MockEvent::ThinkingDelta {
            text: thinking.to_string(),
        },
        MockEvent::ThinkingComplete {
            opaque: Some(meka_base::conversation::OpaqueReasoning::Signed {
                signature: "sig".to_string(),
            }),
        },
        MockEvent::Text {
            text: answer.to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]
}

/// Whether any message carries thinking Claude would check when it is sent back.
fn carries_claude_thinking(messages: &[Message]) -> bool {
    messages.iter().any(Message::carries_claude_thinking)
}

/// A stop that lands before the provider has answered has judged nothing. On the streaming
/// path the send answers a stop with `Interrupted` ahead of any response, and treating that
/// like a stop mid-stream would book the request as accepted and persist a repair the
/// provider never saw: the refused image would leave the store for good on the strength of a
/// keystroke.
#[tokio::test]
async fn a_stop_before_the_provider_answers_vindicates_nothing() {
    use meka_base::conversation::Event;
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        vec![
            MockEvent::Sleep { ms: 3000 },
            MockEvent::Text {
                text: "never delivered".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (mut agent, store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    agent.options.streaming = true;
    let mut messages = Conversation::new();
    let cancellation = crate::TurnCancellation::new();
    let stop = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancellation.cancel(CancelReason::Client);
        }
    });
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            cancellation,
        )
        .await;
    stop.await.expect("the stop landed");
    assert!(
        matches!(outcome, Err(MekaError::Interrupted)),
        "the retry was stopped: {outcome:?}"
    );
    // The repair was applied for the retry and undone when the retry was stopped unjudged:
    // the image is back in the live conversation and never left the store.
    let user = &messages.as_slice()[0];
    assert!(
        user.content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. })),
        "an unjudged repair is undone in memory: {:?}",
        user.content
    );
    let session_id = agent.session_id().expect("session created");
    let events = store.load_events(session_id).await.expect("load events");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Repair { .. })),
        "a repair the provider never saw must not be persisted: {events:?}"
    );
}

/// One failed round, as the mock's script sees it: a `500` from a gateway whose image decoder
/// threw.
///
/// `retry_after_secs: Some(0)` is honored verbatim by `backoff_delay`, so a test using this
/// spends no wall clock proving something about classification.
fn failed_with_a_five_hundred() -> Vec<meka_provider::mock::MockEvent> {
    vec![meka_provider::mock::MockEvent::FailRetryable {
        message: "API returned status 500 Internal Server Error: {\"error\":\"An exception \
                      occurred while loading IMAGE data at index 21\"}"
            .to_string(),
        retry_after_secs: Some(0),
    }]
}

/// Every request one `run_streaming` call makes before it gives up.
///
/// Derived, not written out, so raising [`meka_provider::retry::MAX_PROVIDER_RETRIES`]
/// lengthens the scripts below rather than silently making them assert the ordinary retry path
/// instead.
fn one_spent_retry_sequence() -> Vec<Vec<meka_provider::mock::MockEvent>> {
    (0..=meka_provider::retry::MAX_PROVIDER_RETRIES)
        .map(|_| failed_with_a_five_hundred())
        .collect()
}

/// The case the [`MekaError::RetryableProvider`] arm exists for.
///
/// A gateway that answers `500` because its own image decoder threw is indistinguishable, from
/// here, from one that is overloaded. So the retry is honored first and in full, and then the
/// outage reprieve re-sends the body unchanged one more time; this is what happens once *that*
/// has been refused too. The alternative to degrading is not "wait longer", it is failing the
/// turn with that body committed, which fails every later turn in the session the same way.
///
/// Paused time, because the reprieve is eight seconds of deliberate waiting and this test is
/// about what happens after it, not about how long it is.
#[tokio::test(start_paused = true)]
async fn a_five_hundred_outliving_its_retries_degrades_rather_than_stranding_the_session() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    // Two sequences: the original request, then the reprieve's re-send of the same body. Only
    // once both have failed does the turn conclude the content is the problem.
    let mut rounds = one_spent_retry_sequence();
    rounds.extend(one_spent_retry_sequence());
    rounds.push(vec![
        MockEvent::Text {
            text: "I could not see that image.".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]);
    let provider = Arc::new(MockProvider::from_rounds(rounds));
    let (agent, store) = agent_for_test(provider).await;

    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("a spent retry budget degrades rather than ending the turn");
    assert_eq!(outcome, TurnOutcome::of(StopReason::EndTurn));

    let user = &messages.as_slice()[0];
    assert!(
        user.content
            .iter()
            .all(|block| !matches!(block, ContentBlock::Image { .. })),
        "the content the provider kept rejecting must not survive the turn"
    );
    assert!(
        user.wire_text().contains("500"),
        "the model is told what the provider said: {}",
        user.wire_text()
    );

    let session_id = agent.session_id().expect("session created");
    let reloaded =
        Conversation::from_events(store.load_events(session_id).await.expect("load events"));
    assert!(
        reloaded
            .iter()
            .flat_map(|message| message.content.iter())
            .all(|block| !matches!(block, ContentBlock::Image { .. })),
        "and on disk, or the next resume walks straight back into it"
    );
}

/// The case the reprieve exists for: an outage that ends, and content that survives it.
///
/// A `529` burst lasting a few seconds outlives the whole retry sequence, which is two attempts
/// across three seconds of backoff. Without the reprieve the turn would read that as a verdict
/// on its own body, degrade, and have the degraded retry succeed because the burst had ended,
/// so `persist_vindicated_repair` would write the loss to the store as proven-good.
///
/// The script says exactly that: one spent sequence, then a success. If the reprieve fires, the
/// success answers the *unmodified* request and the image is still there.
#[tokio::test(start_paused = true)]
async fn an_outage_that_ends_costs_a_wait_rather_than_the_turn_s_attachment() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let mut rounds = one_spent_retry_sequence();
    rounds.push(vec![
        MockEvent::Text {
            text: "I can see the image.".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]);
    let provider = Arc::new(MockProvider::from_rounds(rounds));
    let (agent, store) = agent_for_test(provider).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the re-sent request succeeded");

    assert!(
        messages.as_slice()[0]
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. })),
        "the attachment must survive an outage that merely ended: {:?}",
        messages.as_slice()
    );
    let session_id = agent.session_id().expect("session created");
    let reloaded =
        Conversation::from_events(store.load_events(session_id).await.expect("load events"));
    assert!(
        reloaded
            .iter()
            .flat_map(|message| message.content.iter())
            .any(|block| matches!(block, ContentBlock::Image { .. })),
        "and no `Event::Repair` may have been written for a loss that never happened"
    );
}

/// End to end: a reprieve that *worked* is available again later in the same turn.
///
/// This is the wiring: the unit test pins what `note_request_accepted` does, and this pins
/// when it is called. Called from `persist_vindicated_repair` it would never run on the one
/// path that matters, since a successful reprieve applies no repair and there is nothing to
/// vindicate.
///
/// Counted rather than inspected, because `TurnRecovery` is local to `run_turn`. Each reprieve
/// costs one extra *sequence* of unchanged re-sends, so the request tally separates the two
/// behaviors: eleven requests if the second reprieve fires, eight if it does not.
#[tokio::test(start_paused = true)]
async fn a_reprieve_that_worked_is_available_again_later_in_the_turn() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    // A tool round first, so the outages that follow have a tool exchange to degrade. Without
    // one, `repair_rejected_content` finds no tier and fails the turn before the reprieve is
    // ever consulted.
    let tool_round = |id: &str| {
        vec![
            MockEvent::ToolUseStart {
                id: id.to_string(),
                name: "no_such_tool".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"path": "notes.md"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ]
    };

    let mut rounds = vec![tool_round("call_1")];
    // First outage: a spent sequence, then the reprieve's re-send, which succeeds and calls a
    // tool again so the turn continues.
    rounds.extend(one_spent_retry_sequence());
    rounds.push(tool_round("call_2"));
    // Second, unrelated outage. Its own spent sequence, then the *second* reprieve's re-send,
    // failing too, so a tier finally applies.
    rounds.extend(one_spent_retry_sequence());
    rounds.extend(one_spent_retry_sequence());
    rounds.push(vec![
        MockEvent::Text {
            text: "done".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]);

    let mock = Arc::new(MockProvider::from_rounds(rounds));
    let (agent, _store) = agent_for_test(Arc::clone(&mock) as Arc<dyn Provider>).await;
    agent
        .run_turn(
            &mut Conversation::new(),
            crate::TurnInput::from_parts("read my notes".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn recovers");

    assert_eq!(
        mock.streams().len(),
        12,
        "the second outage has to buy its own unchanged re-send; nine requests would mean the \
             reprieve stayed spent after the first one succeeded"
    );
}

/// A turn that compacted on the way in can still degrade.
///
/// `suspect_floor` is captured before the prompt is appended, so it counts messages of the
/// conversation the compaction then replaces. Left alone it lands past the end of the collapsed
/// one, the clamp in `repair_rejected_content` reads the window as empty, both tiers find
/// nothing, and the turn dies with the refused attachment committed, silently: no tier was
/// spent, so even the rewind hint stays quiet.
#[tokio::test]
async fn a_turn_that_compacted_on_the_way_in_can_still_degrade() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        // The proactive compaction's summarizer.
        vec![
            MockEvent::Text {
                text: "a summary of the work so far".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        vec![
            MockEvent::Text {
                text: "I could not see that image.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, _store) = agent_that_compacts_for_test(provider as Arc<dyn Provider>).await;

    // Two constraints pull against each other, so the numbers are deliberate. The window has to
    // be small enough that the history below trips the pre-send projection (80% of it), which
    // is what puts the compaction ahead of the turn's first request. It also has to be large
    // enough that `compaction_tail_budget` (~10% of it) can hold this turn's prompt, or the
    // split keeps no tail, the prompt is summarized away with its attachment, and the test
    // passes for the wrong reason: nothing left to degrade.
    agent.set_context_window_for_test(20_000);

    let mut messages = Conversation::new();
    for index in 0..40 {
        messages.append(Message::user(format!(
            "earlier request {index}: {}",
            "x".repeat(1_000)
        )));
        messages.append(Message::assistant_text(format!(
            "earlier reply {index}: {}",
            "y".repeat(1_000)
        )));
    }
    let before = messages.len();

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the degrade has to be reachable after the compaction");

    assert!(
        messages.len() < before,
        "precondition: the proactive compaction ran, or this proves nothing"
    );
    assert!(
        messages
            .iter()
            .flat_map(|message| message.content.iter())
            .all(|block| !matches!(block, ContentBlock::Image { .. })),
        "the refused attachment must not survive the turn: {:?}",
        messages.as_slice()
    );
}

/// The other half of the bargain: a turn that degrades and is refused anyway must leave the
/// conversation exactly as it found it, and must fail with the provider's own error rather than
/// one invented by the repair.
///
/// The second matters at the HTTP surface, where [`MekaError::InvalidRequest`] answers 4xx.
/// Reclassifying an upstream 500 as a client error would blame the caller for a fault that was
/// never theirs.
#[tokio::test(start_paused = true)]
async fn a_degrade_that_does_not_help_restores_the_content_and_keeps_the_error() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    // Three full sequences and no more: the original request, the reprieve's unchanged re-send,
    // and the one carrying `Attachments`. The window here is a prompt with an attachment and no
    // tool exchange, so `ToolExchanges` then declines without spending a round trip.
    // Over-provisioning would not fail loudly if the count were wrong:
    // `MockProvider::from_rounds` yields an empty round once the script runs out, and
    // that folds into a successful empty turn.
    let mut rounds = one_spent_retry_sequence();
    rounds.extend(one_spent_retry_sequence());
    rounds.extend(one_spent_retry_sequence());
    rounds.push(vec![MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    }]);
    let provider = Arc::new(MockProvider::from_rounds(rounds));
    let (agent, _store) = agent_for_test(provider).await;

    let mut messages = Conversation::new();
    let error = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("nothing the turn tried satisfied the provider");
    assert!(
        matches!(error, MekaError::RetryableProvider { .. }),
        "the turn fails with the provider's fault, not a reclassified one: {error}"
    );
    assert!(
        messages.as_slice()[0]
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. })),
        "a guess that did not pay off costs a round trip, never the content"
    );
}

/// A refused tool round with nothing but text in it recovers, on the first attempt.
///
/// This is the shape the whole tier list exists for: `Attachments` has nothing to remove here,
/// and without the second tier the refused body would stay committed and every later turn in
/// the session would re-send it. The single refusal in the script is the point: finding
/// nothing must make a tier step aside, not spend a round trip proving it.
///
/// Driven with a call to a tool that does not exist: the dispatcher answers an unknown name
/// with an error `tool_result` rather than an `Err`, which is a real `tool_use` / `tool_result`
/// pair without a fixture tool to register.
#[tokio::test]
async fn a_refused_text_only_tool_round_recovers_without_spending_a_tier_on_attachments() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call_1".to_string(),
                name: "no_such_tool".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"path": "notes.md"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        vec![
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, _store) = agent_for_test(provider).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("read my notes".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the second tier gets the turn through");

    let blocks: Vec<&ContentBlock> = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .collect();
    assert!(
        blocks.iter().any(
            |block| matches!(block, ContentBlock::ToolUse { name, .. } if name == "no_such_tool")
        ),
        "the call stays a call, so nothing can be orphaned: {:?}",
        messages.as_slice()
    );
    let results: Vec<String> = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => {
                Some(ContentBlock::tool_result_text_content(content))
            }
            _ => None,
        })
        .collect();
    assert!(
        results.iter().any(|text| text.contains("notes.md")),
        "and its arguments moved into the result it reports: {results:?}"
    );
}

/// The rewind hint reports, so it must fire exactly when there is something to report.
///
/// It is earned by having spent a tier: real content was degraded, rejected anyway, and put
/// back where every later turn re-sends it. A turn that never found a tier to spend was
/// rejected over the request rather than its contents, and sending that user to delete a turn
/// would be advice to destroy the wrong thing.
#[tokio::test]
async fn the_rewind_hint_is_earned_by_a_tier_that_did_not_help() {
    use meka_provider::mock::{MockEvent, MockProvider};

    async fn hinted(attachments: Vec<ImageSource>) -> bool {
        let refused = || {
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }]
        };
        let provider = Arc::new(MockProvider::from_rounds(vec![
            refused(),
            refused(),
            refused(),
        ]));
        let (agent, recorder) = agent_recording_for_test(provider).await;
        agent
            .run_turn(
                &mut Conversation::new(),
                crate::TurnInput::from_parts("look at this".to_string(), attachments)
                    .expect("a prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect_err("every attempt was refused");
        recorder.events().iter().any(
            |event| matches!(event, EngineEvent::Notice(notice) if notice.text.contains("rewind")),
        )
    }

    assert!(
        hinted(vec![image_source()]).await,
        "an attachment was degraded and restored, so the session is carrying it again"
    );
    assert!(
        !hinted(Vec::new()).await,
        "a prose-only turn offered no tier anything; the refusal was not about its contents"
    );
}

/// A resumed conversation is told so, once. Its own history reads as proof that a tool call
/// happened, which is true, and as proof that the effect still holds, which a restart makes
/// false: the read tracker is gone and any MCP server has reconnected.
#[tokio::test]
async fn resumed_conversation_is_told_once() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let round = || {
        vec![
            MockEvent::Text {
                text: "ok".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![round(), round(), round()]));
    let (agent, store) = agent_for_test(provider).await;

    // A session with one real turn behind it, then reloaded the way a restart would.
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("first".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("first turn");
    assert!(
        !messages.as_slice()[0]
            .wire_text()
            .contains("[Session resumed]"),
        "a session nobody resumed must not claim to have been"
    );

    let session_id = agent.session_id().expect("session created");
    let mut resumed =
        Conversation::from_events(store.load_events(session_id).await.expect("load events"));
    let before = resumed.len();
    agent.cells().session_id.set(session_id);
    agent
        .run_turn(
            &mut resumed,
            crate::TurnInput::from_parts("second".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn after resume");
    assert!(
        resumed.as_slice()[before]
            .wire_text()
            .contains("[Session resumed]"),
        "the first turn after a resume carries the notice"
    );

    let next = resumed.len();
    agent.cells().session_id.set(session_id);
    agent
        .run_turn(
            &mut resumed,
            crate::TurnInput::from_parts("third".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("third turn");
    assert!(
        !resumed.as_slice()[next]
            .wire_text()
            .contains("[Session resumed]"),
        "and only that turn: repeating it every turn would make it scenery"
    );
}

/// A first turn that fails still delivered the notice, because the user message carrying it is
/// persisted before the provider is called and so survives the failure. It must therefore not
/// be offered a second time on the retry. The withdrawal in the error arm is for the narrower
/// case where that save itself failed and the message is popped, which is exactly the pairing
/// `world_state_rollback` has beside it.
#[tokio::test]
async fn resume_notice_is_not_repeated_after_a_failed_turn() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::Text {
                text: "ok".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        vec![MockEvent::FailInvalidRequest {
            message: "nope".to_string(),
        }],
        vec![
            MockEvent::Text {
                text: "ok".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, store) = agent_for_test(provider).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("first".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("first turn");
    let session_id = agent.session_id().expect("session created");

    let mut resumed =
        Conversation::from_events(store.load_events(session_id).await.expect("load events"));
    agent.cells().session_id.set(session_id);
    assert!(
        agent
            .run_turn(
                &mut resumed,
                crate::TurnInput::from_parts("doomed".to_string(), Vec::new()).expect("a prompt"),
                crate::TurnCancellation::new()
            )
            .await
            .is_err(),
        "the fixture must actually fail"
    );

    assert!(
        resumed
            .iter()
            .any(|message| message.wire_text().contains("[Session resumed]")),
        "the failed turn's user message is persisted, so the notice was delivered"
    );

    let before = resumed.len();
    agent.cells().session_id.set(session_id);
    agent
        .run_turn(
            &mut resumed,
            crate::TurnInput::from_parts("retry".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("retry");
    assert!(
        !resumed.as_slice()[before]
            .wire_text()
            .contains("[Session resumed]"),
        "and having been delivered, it must not be said again"
    );
}

/// A rejection that degrading doesn't fix must cost one round trip and nothing else.
#[tokio::test]
async fn run_turn_restores_content_when_the_repair_does_not_help() {
    use meka_provider::mock::{MockEvent, MockProvider};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
    ]));
    let (agent, _store) = agent_for_test(provider).await;

    let mut messages = Conversation::new();
    let error = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("both attempts were refused");
    assert!(
        matches!(&error, MekaError::InvalidRequest(message) if message.contains("image/jpeg")),
        "the provider's own error surfaces, not one about the repair: {error}"
    );

    assert!(
        messages.as_slice()[0]
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::Image { .. })),
        "a repair that didn't help must leave the conversation untouched"
    );
    assert!(
        !messages
            .events()
            .iter()
            .any(|event| matches!(event, meka_base::conversation::Event::Repair { .. })),
        "and must leave no repair behind in the log"
    );
}

/// `/rewind` shortens the conversation behind a live agent, which invalidates the length the
/// recovery measures its suspect window back from. Left stale, that length lands at or past the
/// end of the shortened conversation, the window comes out empty, and the recovery silently
/// never fires again for the rest of the session.
#[tokio::test]
async fn recovery_still_fires_after_the_conversation_is_rewound() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let text_round = |text: &str| {
        vec![
            MockEvent::Text {
                text: text.to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("first answer"),
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        text_round("second answer, without the image"),
    ]));
    let (agent, _store) = agent_for_test(provider).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("first".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("first turn succeeds");

    assert!(messages.rewind(1).is_some(), "the turn is rewound away");
    agent.reset_conversation_markers(&messages).await;

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the recovery must still fire on a rewound conversation");
    assert!(
        messages
            .iter()
            .flat_map(|message| message.content.iter())
            .all(|block| !matches!(block, ContentBlock::Image { .. })),
        "the refused image should have been degraded away"
    );
}

fn send_file_round(input: serde_json::Value) -> Vec<meka_provider::mock::MockEvent> {
    use meka_provider::mock::{MockEvent, MockStopReason};
    vec![
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "mcp__bridge__send_file".to_string(),
        },
        MockEvent::ToolUseEnd { input },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ]
}

/// A call of a tool whose name the wire rejects is refused at dispatch with the same sentence a
/// load gives, and the tool does not run: a model that saw the schema on an earlier profile
/// may still ask for it after the session moved.
#[tokio::test]
async fn a_call_of_a_tool_the_wire_rejects_is_refused() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(
        MockProvider::from_rounds(vec![
            send_file_round(serde_json::json!({"path": "/tmp/a.png"})),
            vec![
                MockEvent::Text {
                    text: "noted".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
        ])
        .rejecting("mcp__bridge__send_file"),
    );
    let registry = send_file_registry();
    registry.publish_profile_for_test(&binding_on(Arc::clone(&provider) as Arc<dyn Provider>));
    let (agent, _store) = agent_with_registry_for_test(provider, registry).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("send the picture".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    let results: String = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => {
                Some(ContentBlock::tool_result_text_content(content))
            }
            _ => None,
        })
        .collect();
    assert!(
        results.contains(&meka_tools::rejected_name_refusal("mcp__bridge__send_file")),
        "{results}"
    );
    assert!(
        !results.contains("Sent (message id"),
        "the tool did not run: {results}"
    );
}

/// The tool results a conversation holds, joined.
fn tool_results(messages: &Conversation) -> String {
    messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => {
                Some(ContentBlock::tool_result_text_content(content))
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The whole case, end to end, of a worker whose allow-list names a deferred tool and nothing that
/// loads it: under every delivery the request declares the tool with its schema, the context
/// lists it as available with no `[Tool discovery]` section, and a call of it by its own name
/// runs with nothing asked first and nothing noted after.
#[tokio::test]
async fn a_scope_that_names_a_deferred_tool_and_no_loader_is_sent_it_declared() {
    use meka_provider::{
        DeferredToolDelivery::{Appended, Indirect, Referenced, Searched},
        mock::{MockEvent, MockProvider, MockStopReason},
    };

    for delivery in [Appended, Referenced, Searched, Indirect] {
        let provider = Arc::new(
            MockProvider::from_rounds(vec![
                send_file_round(serde_json::json!({"path": "/tmp/a.png"})),
                vec![
                    MockEvent::Text {
                        text: "sent".to_string(),
                    },
                    MockEvent::MessageEnd {
                        stop_reason: MockStopReason::EndTurn,
                    },
                ],
            ])
            .delivering(delivery),
        );
        let registry = send_file_registry_without_a_loader(true);
        registry.publish_profile_for_test(&binding_on(Arc::clone(&provider) as Arc<dyn Provider>));
        let (agent, _store) =
            agent_with_registry_for_test(Arc::clone(&provider) as Arc<dyn Provider>, registry)
                .await;

        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::TurnInput::from_parts("send the picture".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        let streams = provider.streams();
        let opening = streams.first().expect("a request");
        let declared = opening
            .tools
            .iter()
            .find(|tool| tool.name == "mcp__bridge__send_file")
            .unwrap_or_else(|| panic!("{delivery:?}: declared in the first request"));
        assert!(
            declared.parameters["properties"].get("as_photo").is_some(),
            "{delivery:?}: with its schema"
        );
        assert!(
            !opening.tools.iter().any(|tool| tool.name == "tool_call"),
            "{delivery:?}: nothing is called through `tool_call`"
        );
        let context: String = opening
            .messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| block.model_text().map(|text| text.into_owned()))
            .collect();
        assert!(
            context.contains("- **mcp__bridge__send_file**"),
            "{delivery:?}: {context}"
        );
        assert!(
            !context.contains("[Tool discovery]"),
            "{delivery:?}: {context}"
        );

        let results = tool_results(&messages);
        assert_eq!(results, "Sent (message id 1)", "{delivery:?}");
    }
}

/// A call that loads and names a scratchpad entry still answers inline, whichever tool loads and
/// whatever shows the model the schema: an entry in the answer's place would tell the model of a
/// load the next request does not hold, or leave it a loaded tool it was never shown.
#[tokio::test]
async fn a_load_that_names_a_scratchpad_entry_still_loads() {
    use meka_provider::{
        DeferredToolDelivery::{Indirect, Referenced, Searched},
        mock::MockProvider,
    };
    let target = "mcp__bridge__send_file";
    let by_name = serde_json::json!({"name": target, "scratchpad": "found"});
    for (door, delivery, input) in [
        ("tool_load", Indirect, by_name.clone()),
        ("tool_load", Referenced, by_name),
        (
            "tool_search",
            Searched,
            serde_json::json!({"names": [target], "scratchpad": "found"}),
        ),
        (
            "tool_search",
            Referenced,
            serde_json::json!({"query": "send file", "scratchpad": "found"}),
        ),
    ] {
        let provider: Arc<dyn Provider> = Arc::new(
            MockProvider::from_rounds(vec![
                tool_round(vec![call("load", door, input)]),
                text_round("loaded"),
            ])
            .delivering(delivery),
        );
        let registry = send_file_registry();
        registry.register_search_tool_for_test();
        registry.publish_profile_for_test(&binding_on(Arc::clone(&provider)));
        let (agent, store) = agent_with_registry_for_test(provider, registry).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::TurnInput::from_parts("load it".to_string(), Vec::new()).expect("a prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect("turn succeeds");

        assert_eq!(
            meka_tools::load_tool::loaded_tool_names(&messages, delivery),
            [target],
            "{door} on {delivery:?}: what the next request takes as loaded"
        );
        let results = tool_results(&messages);
        assert_eq!(
            results.contains("\"as_photo\""),
            delivery == Indirect,
            "{door} on {delivery:?}: the schema is in the text where the text shows it: {results}"
        );
        let session = agent.cells().session_id.get().expect("the turn's session");
        let entries = store.list_scratchpad_entries(session).await.expect("read");
        assert!(entries.is_empty(), "{door} on {delivery:?}: {entries:?}");
    }
}

/// A deferred tool called before it is loaded is refused with the tool to load it by, and a load
/// in the same message as the call does not save it: the model wrote the call before it read
/// the schema. The round after the load, the same call runs, with nothing to advise.
#[tokio::test]
async fn a_load_and_its_call_in_one_message_refuses_the_call_and_the_next_round_runs_it() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let call = |id: &str| {
        [
            MockEvent::ToolUseStart {
                id: id.to_string(),
                name: "mcp__bridge__send_file".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"path": "/tmp/a.png"}),
            },
        ]
    };
    let ends_on_tools = || MockEvent::MessageEnd {
        stop_reason: MockStopReason::ToolUse,
    };
    let together: Vec<MockEvent> = [
        MockEvent::ToolUseStart {
            id: "load-1".to_string(),
            name: meka_provider::LOAD_TOOL_NAME.to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"name": "mcp__bridge__send_file"}),
        },
    ]
    .into_iter()
    .chain(call("call-1"))
    .chain([ends_on_tools()])
    .collect();
    let after: Vec<MockEvent> = call("call-2")
        .into_iter()
        .chain([ends_on_tools()])
        .collect();
    let provider = Arc::new(MockProvider::from_rounds(vec![together, after, vec![
        MockEvent::Text {
            text: "sent".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let (agent, _store) = agent_with_registry_for_test(provider, send_file_registry()).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("send the picture".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    let result_of = |id: &str| {
        messages
            .iter()
            .flat_map(|message| message.content.iter())
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } if tool_use_id == id => {
                    Some((ContentBlock::tool_result_text_content(content), *is_error))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("a result for {id}"))
    };
    let (loaded, failed) = result_of("load-1");
    assert!(
        !failed && loaded.contains("# mcp__bridge__send_file"),
        "{loaded}"
    );
    let (refused, failed) = result_of("call-1");
    assert!(failed, "{refused}");
    assert!(
        refused.contains("'mcp__bridge__send_file' is a deferred tool")
            && refused.contains("`tool_load` first"),
        "{refused}"
    );
    let (ran, failed) = result_of("call-2");
    assert!(!failed, "{ran}");
    assert_eq!(ran, "Sent (message id 1)");
}

/// A thinking block that carries no text still has to announce that it ended.
///
/// This is the contract the live indicator rests on: it holds a line open across the reasoning
/// phase, and under `redact-thinking` or display updates no text ever arrives to close it.
/// Without this event the line stays open until some later event happens to occur, and a
/// turn that errors or is interrupted emits none, so an error message would print onto the
/// indicator's row.
#[tokio::test]
async fn a_silent_thinking_block_announces_that_it_ended() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        // No `ThinkingDelta`: the block produces a signature and nothing readable, which is
        // every block under `redact-thinking` or display updates.
        MockEvent::ThinkingComplete {
            opaque: Some(meka_base::conversation::OpaqueReasoning::Signed {
                signature: "sig".to_string(),
            }),
        },
        MockEvent::Text {
            text: "done".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let (agent, recorder) = agent_recording_for_test(provider).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    let events = recorder.events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::ThinkingEnded)),
        "a silent block must report its end: {events:?}",
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, EngineEvent::ThinkingBlock { .. })),
        "there is no text to render, so no block event belongs here: {events:?}",
    );
}

/// Reasoning the turn was handed has to reach the conversation, or the next request cannot
/// replay it.
///
/// The Responses backend carries two opaque values on a thinking block: `encrypted_content` as
/// the signature, and the reasoning item's `rs_...` as the id. Neither is readable and neither
/// is reconstructible, so dropping either here is invisible until the model's chain of thought
/// quietly stops carrying across tool calls.
#[tokio::test]
async fn a_turn_records_the_opaque_reasoning_it_was_handed() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::ThinkingDelta {
            text: "weighing it up".to_string(),
        },
        MockEvent::ThinkingComplete {
            opaque: Some(meka_base::conversation::OpaqueReasoning::Sealed {
                encrypted_content: "OPAQUE".to_string(),
                id: Some("rs_1".to_string()),
                origin: Some("https://chatgpt.com".to_string()),
            }),
        },
        MockEvent::Text {
            text: "done".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let (agent, _recorder) = agent_recording_for_test(provider).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    let recorded = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .find_map(|block| match block {
            ContentBlock::Thinking { parts, opaque, .. } => Some((
                meka_base::conversation::reasoning_text(parts),
                opaque.clone(),
            )),
            _ => None,
        })
        .expect("the turn must record its thinking block");

    assert_eq!(
        recorded,
        (
            "weighing it up".to_string(),
            Some(meka_base::conversation::OpaqueReasoning::Sealed {
                encrypted_content: "OPAQUE".to_string(),
                id: Some("rs_1".to_string()),
                origin: Some("https://chatgpt.com".to_string()),
            })
        )
    );
}

/// A stream that dies has to close out any thinking in flight.
///
/// The failing turn emits no `TurnFinished`, and `ThinkingComplete` only arrives from a
/// `content_block_stop` the stream never reached, so without this the screen's live indicator keeps
/// its line open and the error message prints onto that row.
#[tokio::test]
async fn a_failed_stream_closes_out_thinking() {
    use meka_provider::mock::{MockEvent, MockProvider};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![MockEvent::Fail {
        message: "Overloaded".to_string(),
    }]]));
    let (agent, recorder) = agent_recording_for_test(provider).await;

    let mut messages = Conversation::new();
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await;
    assert!(outcome.is_err(), "the turn is supposed to fail here");

    let events = recorder.events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::ThinkingEnded)),
        "a dying stream must release the indicator's line: {events:?}",
    );
}

/// The other direction: a block with readable text renders as a block, and must not also report an
/// empty ending, since the screen erases the indicator for one and keeps it for the other, so
/// emitting both would erase a line and then commit nothing.
#[tokio::test]
async fn a_thinking_block_with_text_reports_only_the_block() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![vec![
        MockEvent::ThinkingDelta {
            text: "weighing the options".to_string(),
        },
        MockEvent::ThinkingComplete {
            opaque: Some(meka_base::conversation::OpaqueReasoning::Signed {
                signature: "sig".to_string(),
            }),
        },
        MockEvent::Text {
            text: "done".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]]));
    let (agent, recorder) = agent_recording_for_test(provider).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    let events = recorder.events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, EngineEvent::ThinkingBlock { .. })),
        "readable thinking must render as a block: {events:?}",
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, EngineEvent::ThinkingEnded)),
        "the block event already closes the indicator: {events:?}",
    );
}

/// The window a client can draw "writing a message" over: it opens when the tool's name
/// arrives and closes when its arguments are complete.
///
/// The dispatch event alone puts the whole of that window on the wrong side of the signal,
/// because by the time it fires the arguments (the message, for a tool that sends one) are
/// already written.
#[tokio::test]
async fn a_tool_call_announces_composition_before_dispatch() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "tu_1".to_string(),
                name: "file_read".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"path": "/tmp/a.txt"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        vec![
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, recorder) = agent_recording_for_test(provider).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("read it".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    let events = recorder.events();
    let composing = events
        .iter()
        .position(|event| {
            matches!(event, EngineEvent::ToolCallComposing { id, name }
                if id == "tu_1" && name == "file_read")
        })
        .expect("the call names itself while its arguments are still streaming");
    let dispatched = events
        .iter()
        .position(|event| matches!(event, EngineEvent::ToolCallStarted { id, .. } if id == "tu_1"))
        .expect("the call is dispatched");
    assert!(
        composing < dispatched,
        "composition has to open before the dispatch that ends it: {events:?}",
    );
}

/// A provider whose first stream is stopped part way: it sends `before`, fires the token it was
/// handed as a stop or an inbox interrupt does, then sends `after` and ends as `ended` says, as a
/// driver that closes what the stop left open or one whose reply had ended whole as the stop
/// landed. Every stream after it is `inner`'s.
struct StoppedMidStream {
    first: std::sync::Mutex<Option<StoppedStream>>,
    inner: MockProvider,
}

/// What a [`StoppedMidStream`] provider's first stream sends around its stop, and how it ends.
struct StoppedStream {
    before: Vec<meka_provider::StreamEvent>,
    after: Vec<meka_provider::StreamEvent>,
    ended: Result<()>,
}

#[async_trait::async_trait]
impl Provider for StoppedMidStream {
    async fn complete(
        &self,
        request: meka_provider::CompletionRequest<'_>,
        cancellation: CancellationToken,
    ) -> Result<meka_provider::Completion> {
        self.inner.complete(request, cancellation).await
    }

    async fn stream(
        &self,
        request: meka_provider::CompletionRequest<'_>,
        event_sender: tokio::sync::mpsc::Sender<meka_provider::StreamEvent>,
        cancellation: CancellationToken,
    ) -> Result<()> {
        let first = meka_base::sync::lock(&self.first).take();
        let Some(StoppedStream {
            before,
            after,
            ended,
        }) = first
        else {
            return self.inner.stream(request, event_sender, cancellation).await;
        };
        for event in before {
            event_sender.send(event).await.expect("the attempt reads");
        }
        cancellation.cancel();
        for event in after {
            event_sender.send(event).await.expect("the attempt reads");
        }
        ended
    }
}

/// A call that closes once the attempt was stopped is not shown as started, whether its driver
/// closed what the stop left open or the model finished it as the stop landed: a canceled turn
/// leaves a composing call with nothing after it. The reply keeps the call, and a thought closed on
/// the stop is shown as the block a replay of the log shows.
#[tokio::test]
async fn a_call_that_closes_after_a_stop_is_kept_and_not_shown_as_started() {
    use meka_provider::StreamEvent;

    let refused = StreamEvent::ToolCallRefused {
        id: "call-1".to_string(),
        name: "file_read".to_string(),
        unparsed: meka_base::conversation::UnparsedArguments {
            text: Some("{\"pa".to_string()),
            error: "the reply ended before the call's arguments did".to_string(),
        },
        provider_fields: None,
    };
    let finished = StreamEvent::ToolUseEnd {
        id: "call-1".to_string(),
        name: "file_read".to_string(),
        input: serde_json::json!({"path": "a.txt"}),
        provider_fields: None,
    };
    for closed in [refused, finished] {
        let provider = Arc::new(StoppedMidStream {
            first: std::sync::Mutex::new(Some(StoppedStream {
                before: vec![
                    StreamEvent::ToolUseStart {
                        id: "call-1".to_string(),
                        name: "file_read".to_string(),
                    },
                    StreamEvent::Place(1),
                    StreamEvent::ThinkingDelta("weighing it".to_string()),
                ],
                after: vec![
                    StreamEvent::Place(0),
                    closed.clone(),
                    StreamEvent::Place(1),
                    StreamEvent::ThinkingComplete {
                        opaque: None,
                        provider_fields: None,
                    },
                ],
                ended: Err(MekaError::Interrupted),
            })),
            inner: MockProvider::from_rounds(Vec::new()),
        });
        let (agent, recorder) = agent_recording_for_test(provider).await;
        let mut progress = StreamProgress::default();

        let reply = agent
            .run_streaming_attempt(
                Arc::from("You are Meka."),
                Arc::from([Message::user("read it")]),
                Arc::from([]),
                Arc::from([]),
                meka_provider::Attribution::default(),
                CancellationToken::new(),
                &mut progress,
            )
            .await
            .expect("what had arrived is returned");

        assert_eq!(
            shown(recorder.events()),
            [
                "composing:call-1",
                "thinking:weighing it",
                "thought:weighing it"
            ],
            "{closed:?}"
        );
        assert!(progress.cut, "{closed:?}");
        assert!(
            reply
                .message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse { id, .. } if id == "call-1")),
            "{closed:?}: {:?}",
            reply.message
        );
    }
}

/// An inbox interrupt that lands on a reply that had ended whole cuts nothing, so the reply's calls
/// run, and one whose close arrived after the interrupt is shown as started when it does: once, on
/// its own argument, ahead of its end.
#[tokio::test]
async fn a_call_that_closed_as_an_interrupt_landed_on_a_whole_reply_is_shown_as_it_runs() {
    use meka_provider::StreamEvent;

    let provider = Arc::new(StoppedMidStream {
        first: std::sync::Mutex::new(Some(StoppedStream {
            before: vec![StreamEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "file_read".to_string(),
            }],
            after: vec![
                StreamEvent::ToolUseEnd {
                    id: "call-1".to_string(),
                    name: "file_read".to_string(),
                    input: serde_json::json!({"path": "a.txt"}),
                    provider_fields: None,
                },
                StreamEvent::MessageEnd {
                    stop: meka_base::conversation::Stop::of(StopReason::ToolUse),
                },
            ],
            ended: Ok(()),
        })),
        inner: MockProvider::from_rounds(vec![text_round("done")]),
    });
    let (agent, recorder) = agent_recording_for_test(provider).await;

    agent
        .run_turn(
            &mut Conversation::new(),
            crate::TurnInput::from_parts("read it".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs on");

    let told: Vec<String> = recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EngineEvent::ToolCallComposing { id, .. } => Some(format!("composing {id}")),
            EngineEvent::ToolCallStarted {
                id,
                display_summary,
                ..
            } => Some(format!("started {id} on {display_summary:?}")),
            EngineEvent::ToolCallDropped { id, .. } => Some(format!("dropped {id}")),
            EngineEvent::ToolCallCompleted { id, .. } => Some(format!("completed {id}")),
            _ => None,
        })
        .collect();
    assert_eq!(told, [
        "composing call-1",
        "started call-1 on Some(\"a.txt\")",
        "completed call-1",
    ]);
}

/// A tool that returns at once, for the ordinary completion path.
struct QuickFixture;

#[async_trait::async_trait]
impl meka_tools::Tool for QuickFixture {
    fn definition(&self) -> ToolDefinition {
        SlowFixture.definition()
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        Ok(meka_tools::ToolOutput::text("42 passed".to_string(), false))
    }
}

async fn background_agent(
    provider: Arc<dyn Provider>,
    tool: Arc<dyn meka_tools::Tool>,
) -> (Agent, Store) {
    let registry =
        meka_tools::ToolRegistry::for_test(vec![Arc::new(meka_tools::DetachableForTest(tool))]);
    registry.enable_background_for_test();
    let (mut agent, store) = agent_with_registry_for_test(provider, registry).await;
    agent.enable_background_for_test(2);
    (agent, store)
}

/// [`background_agent`] against a store on disk, for a test that has to break it from outside.
async fn background_agent_at(
    provider: Arc<dyn Provider>,
    tool: Arc<dyn meka_tools::Tool>,
    path: &std::path::Path,
) -> (Agent, Store) {
    let registry =
        meka_tools::ToolRegistry::for_test(vec![Arc::new(meka_tools::DetachableForTest(tool))]);
    registry.enable_background_for_test();
    let store = Store::open(path, &Default::default(), meka_base::clock::Clock::system())
        .await
        .expect("open");
    let mut agent = build_test_agent(provider, registry, &store);
    agent.enable_background_for_test(2);
    (agent, store)
}

/// Make the next `count` writes that would finish a task as `completed` fail, under a live
/// connection. `RAISE(FAIL)` keeps the counter the trigger bumped rather than rolling it back
/// with the statement, so the failures are counted down and the write after them succeeds.
fn fail_completed_writes(path: &std::path::Path, count: usize) {
    rusqlite::Connection::open(path)
        .expect("second connection")
        .execute_batch(&format!(
            "CREATE TABLE injected_failures (remaining INTEGER NOT NULL); \
                 INSERT INTO injected_failures VALUES ({count}); \
                 CREATE TRIGGER injected_failure BEFORE UPDATE ON background_tasks \
                 WHEN NEW.status = 'completed' AND (SELECT remaining FROM injected_failures) > 0 \
                 BEGIN \
                   UPDATE injected_failures SET remaining = remaining - 1; \
                   SELECT RAISE(FAIL, 'injected store failure'); \
                 END;"
        ))
        .expect("install the trigger");
}

/// Run one detached call to completion and return its row.
async fn finished_background_task(agent: &Agent, store: &Store) -> meka_base::task::BackgroundTask {
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn must not block on the task");
    agent.background_tasks().wait_all_for_test().await;
    let mut tasks = store
        .background_store()
        .list_background_tasks(agent.session_id().expect("session"))
        .await
        .expect("list tasks");
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    tasks.remove(0)
}

/// A detached call that names a scratchpad entry has its output saved there when it finishes,
/// as an inline call's would be, and the report points at the entry.
#[tokio::test]
async fn a_background_call_saves_its_output_where_it_asked() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "shell_execute".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({
                    "command": "cargo test",
                    "background": true,
                    "scratchpad": "suite",
                }),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("started it"),
    ]));
    let (agent, store) = background_agent(provider, Arc::new(QuickFixture)).await;

    let task = finished_background_task(&agent, &store).await;
    assert_eq!(
        task.outcome.as_deref(),
        Some(
            meka_tools::scratchpad::build_scratchpad_reference_for_test("suite", "42 passed".len())
                .as_str()
        ),
        "the report says where the output went, and not the output: {task:?}"
    );
    let saved = store
        .load_scratchpad_entry(agent.session_id().expect("session"), "suite")
        .await
        .expect("load");
    assert_eq!(saved.as_deref(), Some("42 passed"));
}

/// A detached call whose tool keeps its result inline reports it inline whatever entry it
/// names: the entry keeps what the call wrote there, and the report is the call's own
/// acknowledgement.
#[tokio::test]
async fn a_background_call_whose_tool_keeps_its_result_inline_is_not_redirected() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "scratchpad_write".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({
                    "name": "x",
                    "content": "the real content",
                    "background": true,
                    "scratchpad": "x",
                }),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("started it"),
    ]));
    let (agent, store) = background_agent(provider, Arc::new(QuickFixture)).await;
    let production = meka_tools::ToolRegistry::build_default_for_test(
        &meka_tools::session::SessionMaterials {
            skills: meka_base::skills::SkillCache::disabled(),
            memories: meka_store::memory::MemoryStore::disabled(),
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        agent.cells(),
        &agent.options,
        meka_tools::subagent::no_children_for_test(),
    )
    .expect("the production registry");
    agent
        .tool_registry
        .register_for_test(Arc::new(meka_tools::DetachableForTest(
            production
                .get("scratchpad_write")
                .expect("scratchpad_write"),
        )))
        .expect("registration");

    let task = finished_background_task(&agent, &store).await;
    let outcome = task.outcome.as_deref().unwrap_or_default();
    assert!(
        outcome.contains("Stored 16 bytes") && !outcome.contains("Output saved"),
        "{task:?}"
    );
    let saved = store
        .load_scratchpad_entry(agent.session_id().expect("session"), "x")
        .await
        .expect("load");
    assert_eq!(saved.as_deref(), Some("the real content"));
}

/// A task stopped before its work came back has no say over the entry the call named: the
/// work finishing anyway writes nothing there.
#[tokio::test]
async fn a_stopped_background_call_leaves_the_entry_it_named_alone() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let gate = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "shell_execute".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({
                    "command": "cargo test",
                    "background": true,
                    "scratchpad": "suite",
                }),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("started it"),
    ]));
    let (agent, store) = background_agent(provider, Arc::new(GatedFixture(gate.clone()))).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn must not block on the task");
    let session = agent.session_id().expect("session");
    let running: Vec<String> = store
        .background_store()
        .list_running_background_tasks(session)
        .await
        .expect("running")
        .into_iter()
        .map(|task| task.id)
        .collect();
    // Recorded as stopped while its work goes on, as a cancel from another process leaves it.
    store
        .background_store()
        .stop_background_tasks(running, meka_base::task::TaskStatus::Canceled)
        .await
        .expect("canceled");
    gate.notify_one();
    agent.background_tasks().wait_all_for_test().await;
    let saved = store
        .load_scratchpad_entry(session, "suite")
        .await
        .expect("load");
    assert_eq!(saved, None);
}

/// A finished task whose outcome write fails once is recorded on the retry.
#[tokio::test]
async fn a_background_outcome_write_is_retried_once() {
    use meka_provider::mock::MockProvider;

    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("cargo test"),
        text_round("started it"),
    ]));
    let (agent, store) = background_agent_at(provider, Arc::new(QuickFixture), &path).await;
    fail_completed_writes(&path, 1);

    let task = finished_background_task(&agent, &store).await;
    assert_eq!(
        task.status,
        meka_base::task::TaskStatus::Completed,
        "{task:?}"
    );
    assert_eq!(task.outcome.as_deref(), Some("42 passed"), "{task:?}");
}

/// A finished task whose outcome cannot be recorded is marked `failed` with the error, not
/// left `running`. A `running` row with no task behind it is swept to `interrupted` on the
/// next session open, which tells the model the work died when it finished.
#[tokio::test]
async fn a_background_task_whose_outcome_cannot_be_recorded_is_marked_failed() {
    use meka_provider::mock::MockProvider;

    let temp = tempfile::tempdir().expect("tempdir");
    let path = temp.path().join("meka.db");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("cargo test"),
        text_round("started it"),
    ]));
    let (agent, store) = background_agent_at(provider, Arc::new(QuickFixture), &path).await;
    fail_completed_writes(&path, usize::MAX);

    let task = finished_background_task(&agent, &store).await;
    assert_eq!(task.status, meka_base::task::TaskStatus::Failed, "{task:?}");
    let outcome = task.outcome.as_deref().unwrap_or_default();
    assert!(
        outcome.contains("could not be recorded") && outcome.contains("injected store failure"),
        "the row carries why: {task:?}"
    );
}

/// An outcome claimed at a round boundary whose save then fails goes back to the undelivered
/// pool, so a later turn reads it, rather than being stamped delivered and held by nothing.
#[tokio::test]
async fn an_outcome_whose_round_fails_to_save_is_offered_again() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("cargo test"),
        vec![
            MockEvent::ToolUseStart {
                id: "call-2".to_string(),
                name: "await_finished".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("carried on"),
    ]));
    let gate = Arc::new(tokio::sync::Notify::new());
    let store = Store::for_test().await;
    let registry = meka_tools::ToolRegistry::for_test(vec![
        Arc::new(meka_tools::DetachableForTest(Arc::new(GatedFixture(
            gate.clone(),
        )))),
        Arc::new(AwaitFinished {
            gate,
            store: store.clone(),
        }),
    ]);
    registry.enable_background_for_test();
    let mut agent = build_test_agent(Arc::clone(&provider) as Arc<dyn Provider>, registry, &store);
    agent.enable_background_for_test(2);
    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_the_report BEFORE INSERT ON messages \
                 WHEN NEW.content LIKE '%[Background task reporting at%' \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the round carrying the report cannot be saved");

    let session = agent.cells().session_id.get().expect("a session");
    let undelivered = store
        .background_store()
        .list_undelivered_background_tasks(session)
        .await
        .expect("tasks");
    assert_eq!(undelivered.len(), 1, "the outcome is offered again");
}

/// An outcome that lands while a turn runs reaches the model at the turn's next round boundary,
/// behind that round's results and in the same user message, as a steer does: the request after the
/// round carries it and the round on disk holds it, the row is stamped so no turn of its own
/// follows, the turn's `Events` is told what reported, and a boundary nothing had reached by
/// carries nothing.
#[tokio::test]
async fn a_background_outcome_lands_at_the_next_round_boundary_of_a_running_turn() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("cargo test"),
        vec![
            MockEvent::ToolUseStart {
                id: "call-2".to_string(),
                name: "await_finished".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("carried on"),
    ]));
    let gate = Arc::new(tokio::sync::Notify::new());
    let store = Store::for_test().await;
    let registry = meka_tools::ToolRegistry::for_test(vec![
        Arc::new(meka_tools::DetachableForTest(Arc::new(GatedFixture(
            gate.clone(),
        )))),
        Arc::new(AwaitFinished {
            gate,
            store: store.clone(),
        }),
    ]);
    registry.enable_background_for_test();
    let mut agent = build_test_agent(Arc::clone(&provider) as Arc<dyn Provider>, registry, &store);
    agent.enable_background_for_test(2);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let requests = provider.streams();
    assert_eq!(
        requests.len(),
        3,
        "two tool rounds and the request after them"
    );
    let untouched = requests[1]
        .messages
        .last()
        .expect("the first round's results");
    assert!(
        text_blocks(untouched).is_empty(),
        "nothing had finished at the first boundary: {untouched:?}"
    );
    let boundary = requests[2]
        .messages
        .last()
        .expect("the second round's results");
    assert!(
        matches!(
            boundary.content.first(),
            Some(ContentBlock::ToolResult { .. })
        ),
        "the results lead the message: {boundary:?}"
    );
    let injected = text_blocks(boundary);
    assert_eq!(injected.len(), 1, "one report, one block: {boundary:?}");
    assert!(
        injected[0].starts_with("[Background task reporting at ")
            && injected[0].contains("42 passed")
            && injected[0].contains("Carry on with them in mind"),
        "{}",
        injected[0]
    );

    let session_id = agent.session_id().expect("the turn created a session");
    assert!(
        store
            .background_store()
            .list_undelivered_background_tasks(session_id)
            .await
            .expect("list")
            .is_empty(),
        "the boundary's claim stamped the row"
    );
    let stored = store.load_events(session_id).await.expect("load events");
    let persisted = stored
        .iter()
        .filter_map(|event| match event {
            meka_base::conversation::Event::Append(message) => Some(message),
            _ => None,
        })
        .filter(|message| {
            text_blocks(message)
                .iter()
                .any(|text| text.contains("42 passed"))
        })
        .count();
    assert_eq!(persisted, 1, "the round on disk holds the report");
    let reported: Vec<(usize, String)> = recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            meka_base::ports::EngineEvent::BackgroundReported { tasks, text } => {
                Some((tasks.len(), text))
            }
            _ => None,
        })
        .collect();
    assert_eq!(reported.len(), 1, "told once: {reported:?}");
    assert_eq!(reported[0].0, 1);
    assert_eq!(
        reported[0].1, injected[0],
        "the recorder is shown the text the model read"
    );
}

/// A fire is read as its schedule's block: a header naming the schedule and when it fired, and
/// mid-turn that it fired while the model worked; the lateness line when it ran late or stands
/// for more than one occurrence, and not otherwise; the schedule's words; and what its gate
/// printed, quoted.
#[test]
fn a_fire_is_read_as_its_schedule_s_block() {
    let fired_at = chrono::DateTime::parse_from_rfc3339("2026-11-15T14:33:00Z")
        .expect("time")
        .with_timezone(&chrono::Utc);
    let fire = |late_by: i64, occurrences: u32, gate_output: Option<&str>| {
        pending_item(
            meka_base::inbox::InboxOrigin::Fire(meka_base::inbox::Fire {
                schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
                gate_output: gate_output.map(str::to_string),
                occurrences,
                due_at: fired_at - chrono::Duration::seconds(late_by),
                fired_at,
            }),
            "Check the deploy and report.",
        )
    };
    let fired = meka_base::text::format_timestamp(fired_at, meka_base::text::Precision::Minutes);
    assert_eq!(
        inbox_block(&fire(5, 1, None), false),
        ContentBlock::Scheduled {
            schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
            prompt: "Check the deploy and report.".to_string(),
            text: format!("[Schedule 1a2b3c4d fired {fired}]\n\nCheck the deploy and report."),
        }
    );
    let text = |item| match inbox_block(&item, true) {
        ContentBlock::Scheduled { text, .. } => text,
        other => panic!("not a fire's block: {other:?}"),
    };
    assert_eq!(
        text(fire(5, 1, None)),
        format!(
            "[Schedule 1a2b3c4d fired {fired} while you were working]\n\nCheck the deploy and \
                 report."
        )
    );
    assert_eq!(
        text(fire(30 * 60, 1, None)),
        format!(
            "[Schedule 1a2b3c4d fired {fired} while you were working]\n[Late by 30m; this \
                 fire replaces 1 missed occurrence(s)]\n\nCheck the deploy and report."
        )
    );
    assert_eq!(
        text(fire(5, 3, Some("state: failed\nsince 14:00\n"))),
        format!(
            "[Schedule 1a2b3c4d fired {fired} while you were working]\n[Late by 5s; this \
                 fire replaces 3 missed occurrence(s)]\n\nCheck the deploy and report.\n\n[Gate \
                 output]\n> state: failed\n> since 14:00"
        )
    );
}

/// Arrivals appended as a message of their own, behind a reply or a cut answer, are announced
/// with how late each fire among them ran, as arrivals added to a message are, each by where
/// its block is: behind the report that leads.
#[tokio::test]
async fn a_message_appended_whole_is_announced_with_its_fires_lateness() {
    let (agent, _provider, _store, session_id, recorder) = agent_with_session(Vec::new()).await;
    let now = chrono::Utc::now();
    let arrivals = BoundaryArrivals::new(
        vec![
            pending_item(
                meka_base::inbox::InboxOrigin::Fire(late_fire(now)),
                "Check the deploy and report.",
            ),
            pending_item(
                meka_base::inbox::InboxOrigin::Sent { source: None },
                "and this",
            ),
        ],
        vec![meka_base::task::BackgroundTask {
            id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
            session_id,
            tool: "shell_execute".to_string(),
            label: "make".to_string(),
            status: meka_base::task::TaskStatus::Completed,
            outcome: Some("ok\n".to_string()),
            scratchpad_entry: None,
            started_at: now,
            finished_at: Some(now),
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        }],
    );
    let arrived = Message {
        role: Role::User,
        content: arrivals.blocks(),
        provider_fields: None,
    };
    agent.announce_arrived(arrived, &arrivals).await;
    let late: Vec<Vec<meka_base::ports::LateFire>> = recorder
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EngineEvent::MessageAppended { late, .. } => Some(late),
            _ => None,
        })
        .collect();
    assert_eq!(late, [vec![meka_base::ports::LateFire {
        block: 1,
        lateness: meka_base::ports::FireLateness {
            late_by: chrono::Duration::minutes(30),
            coalesced: 2,
        },
    }]]);
}

/// What arrived at a boundary is announced in the order the boundary's blocks hold it, the
/// report and then the items, so a screen draws them as a replay of the log will.
#[tokio::test]
async fn arrivals_are_announced_in_the_order_their_blocks_are_stored() {
    let session_id = Uuid::new_v4();
    let now = chrono::Utc::now();
    let arrivals = BoundaryArrivals::new(
        vec![meka_base::inbox::InboxItem {
            id: Uuid::new_v4(),
            session_id,
            class: meka_base::conversation::InboxClass::Steer,
            origin: meka_base::inbox::InboxOrigin::Sent { source: None },
            body: "look here".to_string(),
            created_at: now,
            attempts: 0,
            not_before: None,
            last_error: None,
            appended_at: None,
            delivered_at: None,
            withdrawn_at: None,
            failure: None,
        }],
        vec![meka_base::task::BackgroundTask {
            id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
            session_id,
            tool: "shell_execute".to_string(),
            label: "make".to_string(),
            status: meka_base::task::TaskStatus::Completed,
            outcome: Some("ok\n".to_string()),
            scratchpad_entry: None,
            started_at: now,
            finished_at: Some(now),
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        }],
    );
    let stored: Vec<&str> = arrivals
        .blocks()
        .iter()
        .map(|block| match block {
            ContentBlock::BackgroundReport { .. } => "report",
            ContentBlock::Inbox { .. } => "item",
            _ => "other",
        })
        .collect();
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    arrivals
        .announce(&(recorder.clone() as Arc<dyn meka_base::ports::Events>))
        .await;
    let announced: Vec<&str> = recorder
        .events()
        .iter()
        .map(|event| match event {
            EngineEvent::BackgroundReported { .. } => "report",
            EngineEvent::InboxAppended { .. } => "item",
            _ => "other",
        })
        .collect();
    assert_eq!(stored, ["report", "item"]);
    assert_eq!(announced, stored);
}

/// The whole point: the turn ends without waiting, and the model is handed a task id rather
/// than a result.
#[tokio::test]
async fn a_background_call_returns_a_handle_and_ends_the_turn() {
    use meka_provider::mock::MockProvider;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("sleep 600"),
        text_round("started it"),
    ]));
    let (agent, store) = background_agent(provider, Arc::new(SlowFixture)).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn must not block on the task");

    let results: String = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => {
                Some(ContentBlock::tool_result_text_content(content))
            }
            _ => None,
        })
        .collect();
    assert!(results.contains("Started in the background"), "{results}");
    assert!(
        !results.contains("task_cancel"),
        "the fixture has no cancellation tool: {results}"
    );

    let running = store
        .background_store()
        .list_running_background_tasks(agent.session_id().expect("session"))
        .await
        .expect("list running");
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].label, "sleep 600");

    // Leave nothing behind for the next test's runtime to trip over.
    agent
        .background_tasks()
        .cancel_all_for_test(meka_base::task::TaskStatus::Interrupted)
        .await;
}

/// A task a stop signaled reports the stop from its own outcome, which is what records it when
/// the stop could not: here the signal comes with no record ahead of it, as it does for a task
/// whose row had not landed when the stop recorded the rest.
#[tokio::test]
async fn a_signaled_task_records_the_stop_from_its_own_outcome() {
    use meka_provider::mock::MockProvider;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("sleep 600"),
        text_round("started it"),
    ]));
    let (agent, store) = background_agent(provider, Arc::new(SlowFixture)).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn must not block on the task");

    agent
        .background_tasks()
        .cancel_all_for_test(meka_base::task::TaskStatus::Interrupted)
        .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        agent.background_tasks().wait_all_for_test(),
    )
    .await
    .expect("the task ends on its signal");
    let tasks = store
        .background_store()
        .list_background_tasks(agent.session_id().expect("session"))
        .await
        .expect("tasks");
    assert_eq!(tasks[0].status, meka_base::task::TaskStatus::Interrupted);
}

/// With `[background] enabled = false` the parameter is never offered, so a model asking for it
/// is guessing. It still must not be silently ignored: running a twenty-minute command in the
/// foreground because a flag was dropped is exactly the surprise the whole feature exists to
/// avoid, and the refusal tells the model to reissue the call plainly.
#[tokio::test]
async fn background_is_refused_when_the_installation_disabled_it() {
    use meka_provider::mock::MockProvider;

    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(
        meka_tools::DetachableForTest(Arc::new(QuickFixture)),
    )]);
    // Deliberately no `enable_background`: this is what a default installation looks like.
    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("cargo test"),
        text_round("understood"),
    ]));
    let (agent, store) = agent_with_registry_for_test(provider, registry).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    let results: String = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => {
                Some(ContentBlock::tool_result_text_content(content))
            }
            _ => None,
        })
        .collect();
    assert!(
        results.contains("background calls are disabled"),
        "{results}"
    );
    assert!(results.contains("without `background`"), "{results}");
    assert!(
        !results.contains("42 passed"),
        "the call must be refused, not quietly run in the foreground: {results}"
    );
    assert!(
        store
            .background_store()
            .list_background_tasks(agent.session_id().expect("session"))
            .await
            .expect("list")
            .is_empty(),
        "a disabled installation must not record tasks"
    );
}

/// A finished task's outcome has to reach the conversation, and exactly once. The task ends
/// after the turn, so no round boundary of it could claim the outcome: the host's claim, which
/// this test stands in for, is what takes it.
#[tokio::test]
async fn a_finished_task_is_recorded_for_delivery_once() {
    use meka_provider::mock::MockProvider;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("cargo test"),
        text_round("started it"),
    ]));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (agent, store) = background_agent(provider, Arc::new(GatedFixture(gate.clone()))).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("run the suite".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");
    gate.notify_one();
    let session_id = agent.session_id().expect("session");
    agent
        .background_tasks()
        .wait_for_session_for_test(session_id)
        .await;

    let ready = store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("list undelivered");
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].status, meka_base::task::TaskStatus::Completed);
    assert_eq!(ready[0].outcome.as_deref(), Some("42 passed"));

    let rendered = meka_tools::background::render_outcomes(&ready);
    assert!(rendered.contains("42 passed"), "{rendered}");
    assert!(rendered.contains("cargo test"), "{rendered}");

    let ids: Vec<String> = ready.iter().map(|task| task.id.clone()).collect();
    store
        .background_store()
        .mark_background_tasks_delivered(&ids)
        .await
        .expect("stamp");
    assert!(
        store
            .background_store()
            .list_undelivered_background_tasks(session_id)
            .await
            .expect("list undelivered")
            .is_empty(),
        "an outcome must reach the conversation once, not on every tick"
    );
}

/// Nothing awaits a background task's `JoinHandle` outside `--oneshot`, so an unwind that
/// escaped would skip both the outcome write and the slot release: a report that never comes,
/// and a ceiling permanently one lower. The panic waits for the turn to end, so the report is
/// found undelivered rather than claimed by a round boundary.
#[tokio::test]
async fn a_panicking_background_tool_still_reports_and_frees_its_slot() {
    use meka_provider::mock::MockProvider;

    struct PanicFixture(Arc<tokio::sync::Notify>);

    #[async_trait::async_trait]
    impl meka_tools::Tool for PanicFixture {
        fn definition(&self) -> ToolDefinition {
            SlowFixture.definition()
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> Result<meka_tools::ToolOutput> {
            self.0.notified().await;
            panic!("tool exploded");
        }
    }

    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("boom"),
        text_round("started"),
    ]));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (agent, store) = background_agent(
        provider,
        Arc::new(PanicFixture(gate.clone())) as Arc<dyn meka_tools::Tool>,
    )
    .await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("run it".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");
    gate.notify_one();
    let session_id = agent.session_id().expect("session");
    agent
        .background_tasks()
        .wait_for_session_for_test(session_id)
        .await;

    let ready = store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("list undelivered");
    assert_eq!(ready.len(), 1, "the panic must still produce a report");
    assert_eq!(ready[0].status, meka_base::task::TaskStatus::Failed);

    assert_eq!(
        agent.background_tasks().running_count(session_id).await,
        0,
        "the slot must be released, or the ceiling shrinks for the session's lifetime"
    );
}

/// The concurrency ceiling refuses rather than silently queueing, so the model can decide
/// whether to wait or run the call in the foreground.
#[tokio::test]
async fn the_task_ceiling_refuses_with_something_actionable() {
    use meka_provider::mock::MockProvider;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("sleep 1"),
        background_round("sleep 2"),
        background_round("sleep 3"),
        text_round("done"),
    ]));
    let (agent, _store) = background_agent(provider, Arc::new(SlowFixture)).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("start three".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    let results: String = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => {
                Some(ContentBlock::tool_result_text_content(content))
            }
            _ => None,
        })
        .collect();
    assert!(results.contains("which is the limit"), "{results}");
    assert!(results.contains("without `background`"), "{results}");

    agent
        .background_tasks()
        .cancel_all_for_test(meka_base::task::TaskStatus::Interrupted)
        .await;
}

/// `background` is Meka's own. A tool must never see it, least of all a remote MCP server that
/// never advertised the key.
#[tokio::test]
async fn the_background_flag_never_reaches_the_tool() {
    use meka_provider::mock::MockProvider;

    struct RecordingFixture(Arc<std::sync::Mutex<Option<serde_json::Value>>>);

    #[async_trait::async_trait]
    impl meka_tools::Tool for RecordingFixture {
        fn definition(&self) -> ToolDefinition {
            SlowFixture.definition()
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> Result<meka_tools::ToolOutput> {
            *self
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(input);
            Ok(meka_tools::ToolOutput::text("ok".to_string(), false))
        }
    }

    let seen = Arc::new(std::sync::Mutex::new(None));
    let provider = Arc::new(MockProvider::from_rounds(vec![
        background_round("make"),
        text_round("started"),
    ]));
    let (agent, _store) = background_agent(
        provider,
        Arc::new(RecordingFixture(Arc::clone(&seen))) as Arc<dyn meka_tools::Tool>,
    )
    .await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("build".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");
    agent
        .background_tasks()
        .wait_for_session_for_test(agent.session_id().expect("session"))
        .await;

    let seen = seen
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let seen = seen.expect("the tool ran");
    assert_eq!(seen, serde_json::json!({"command": "make"}));
}

/// A wrong-typed `background` refuses the call and says what to send, rather than running it in
/// the foreground. Models that stringify every argument (GLM through OpenRouter does) would
/// otherwise get a twenty-minute block where they asked for a detach, with nothing in the
/// transcript accounting for it; here they are told, and the retry is theirs to make.
#[tokio::test]
async fn a_wrong_typed_background_flag_refuses_the_call() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));

    struct WitnessFixture(Arc<std::sync::atomic::AtomicBool>);

    #[async_trait::async_trait]
    impl meka_tools::Tool for WitnessFixture {
        fn definition(&self) -> ToolDefinition {
            SlowFixture.definition()
        }

        fn required_permission(&self) -> meka_base::permission::Permission {
            meka_base::permission::Permission::Read
        }

        async fn execute(
            &self,
            _input: serde_json::Value,
            _context: meka_tools::ToolContext,
        ) -> Result<meka_tools::ToolOutput> {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(meka_tools::ToolOutput::text("ok".to_string(), false))
        }
    }

    let stringified = vec![
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "shell_execute".to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"command": "make", "background": "true"}),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::ToolUse,
        },
    ];
    let provider = Arc::new(MockProvider::from_rounds(vec![
        stringified,
        text_round("understood"),
    ]));
    let (agent, _store) = background_agent(
        provider,
        Arc::new(WitnessFixture(Arc::clone(&ran))) as Arc<dyn meka_tools::Tool>,
    )
    .await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("build".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    assert!(
        !ran.load(std::sync::atomic::Ordering::SeqCst),
        "a call Meka could not read must not run at all, least of all in the foreground",
    );
    let results: String = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => {
                Some(ContentBlock::tool_result_text_content(content))
            }
            _ => None,
        })
        .collect();
    assert!(results.contains("background"), "{results}");
    assert!(results.contains("boolean"), "{results}");
}

/// Once the model has loaded the schema, the same call is its own business.
#[tokio::test]
async fn loaded_tool_call_gets_no_advisory() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let registry = send_file_registry();
    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "load-1".to_string(),
                name: meka_provider::LOAD_TOOL_NAME.to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"name": "mcp__bridge__send_file"}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        send_file_round(serde_json::json!({"path": "/tmp/a.png"})),
        vec![
            MockEvent::Text {
                text: "sent".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, _store) = agent_with_registry_for_test(provider, registry).await;

    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("send the picture".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("turn succeeds");

    use meka_base::conversation::ToolResultContent;
    let items: Vec<&ToolResultContent> = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content),
            _ => None,
        })
        .flatten()
        .collect();
    let results = items
        .iter()
        .map(|item| ContentBlock::tool_result_text_content(std::slice::from_ref(*item)))
        .collect::<String>();

    assert!(results.contains("Sent (message id 1)"), "{results}");
    assert!(
        !items
            .iter()
            .any(|item| matches!(item, ToolResultContent::HarnessNote { .. })),
        "the schema was loaded; nothing to advise: {results}"
    );
}

/// A 400 that isn't about content (`max_tokens` over the ceiling, a bad header) has nothing to
/// degrade, so it must fail immediately rather than spend a retry.
#[tokio::test]
async fn run_turn_does_not_retry_a_rejection_with_nothing_to_degrade() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailInvalidRequest {
            message: "max_tokens: 999999 > 8192, the maximum for this model".to_string(),
        }],
        // Reaching this round would mean a retry was spent on an unrepairable request.
        vec![
            MockEvent::Text {
                text: "should never run".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, _store) = agent_for_test(provider).await;

    let mut messages = Conversation::new();
    let error = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("plain text only".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("nothing to repair, so the turn fails");
    assert!(matches!(error, MekaError::InvalidRequest(_)), "{error}");
}

/// The degrade notice has to name the way back to what it removed.
///
/// A repair is not a deletion: the log is append-only, so the superseded rows stay on disk and
/// `format_session_as_markdown` renders them above the repair marker. That is only useful to
/// somebody who knows it, and `meka session export` is not a command a user would guess at the
/// moment their attachment disappears. The notice is the one place they are certainly looking.
#[tokio::test]
async fn the_degrade_notice_says_where_the_original_went() {
    use meka_provider::mock::{MockEvent, MockProvider, MockStopReason};

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![MockEvent::FailInvalidRequest {
            message: REJECTION.to_string(),
        }],
        vec![
            MockEvent::Text {
                text: "done".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
    ]));
    let (agent, recorder) = agent_recording_for_test(provider).await;
    agent
        .run_turn(
            &mut Conversation::new(),
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the degrade got the turn through");

    let notices: Vec<String> = recorder
        .events()
        .iter()
        .filter_map(|event| match event {
            EngineEvent::Notice(notice) => Some(notice.text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        notices
            .iter()
            .any(|text| text.contains("meka session export --format json")),
        "a user whose content just vanished has to be told it is still recoverable: {notices:?}"
    );
}

#[test]
fn only_non_blank_text_counts_as_visible() {
    let reply = |content: Vec<ContentBlock>| Message {
        role: Role::Assistant,
        content,
        provider_fields: None,
    };
    assert!(!reply(vec![]).has_visible_text());
    assert!(
        !reply(vec![ContentBlock::Thinking {
            parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                "pondering"
            )],
            opaque: None,
            provider_fields: None,
        }])
        .has_visible_text()
    );
    // Whitespace-only text is not visible output.
    assert!(
        !reply(vec![ContentBlock::Text {
            text: "   \n".to_string(),
            provider_fields: None,
        }])
        .has_visible_text()
    );
    assert!(
        !reply(vec![ContentBlock::ToolUse {
            id: "call_1".to_string(),
            name: "file_read".to_string(),
            input: serde_json::json!({}),
            unparsed: None,
            provider_fields: None,
        }])
        .has_visible_text()
    );
    assert!(
        reply(vec![ContentBlock::Text {
            text: "hello".to_string(),
            provider_fields: None,
        }])
        .has_visible_text()
    );
    // A thinking block followed by real text still counts as visible.
    assert!(
        reply(vec![
            ContentBlock::Thinking {
                parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                    "pondering"
                )],
                opaque: None,
                provider_fields: None,
            },
            ContentBlock::Text {
                text: "answer".to_string(),
                provider_fields: None,
            },
        ])
        .has_visible_text()
    );
}

fn not_connected(name: &str, required: bool) -> meka_mcp::NotConnected {
    meka_mcp::NotConnected {
        name: name.to_string(),
        required,
        state: meka_mcp::ServerState::Failed {
            error: "boom".to_string(),
            at: std::time::Instant::now(),
            needs: None,
        },
    }
}

/// The point of gating on `required`: an optional server that is down must not stop the session. A
/// container without `ida-mcp` should still run every turn that doesn't need IDA.
#[test]
fn optional_servers_do_not_gate_the_turn() {
    assert!(gate_on_required_servers(vec![]).is_ok());
    assert!(
        gate_on_required_servers(vec![
            not_connected("ida", false),
            not_connected("exa", false)
        ])
        .is_ok()
    );
}

/// The rejection must name the cause, not just "failed": it is the only thing the user sees
/// when a required server blocks every turn, and the connector's warn fires once and stops.
#[test]
fn required_server_gates_the_turn() {
    let error = gate_on_required_servers(vec![not_connected("bridge", true)])
        .expect_err("a required server must gate");
    match error {
        MekaError::McpTurnGated { servers } => {
            assert_eq!(servers.len(), 1);
            assert_eq!(servers[0].0, "bridge");
            // The cause, not the "failed" label: every cause already reads as a failure, so
            // the label would only produce "failed: failed to ...".
            assert_eq!(servers[0].1, "boom");
        }
        other => panic!("expected McpTurnGated, got {other:?}"),
    }
    assert!(
        gate_on_required_servers(vec![meka_mcp::NotConnected {
            name: "slow".to_string(),
            required: true,
            state: meka_mcp::ServerState::Pending,
        }])
        .expect_err("pending required server still gates")
        .to_string()
        .contains("pending")
    );
}

/// A mixed fleet gates on the required one and names only it: listing the optional servers
/// would imply they are the problem.
#[test]
fn gate_names_only_the_required_servers() {
    let error = gate_on_required_servers(vec![
        not_connected("ida", false),
        not_connected("bridge", true),
        not_connected("exa", false),
    ])
    .expect_err("a required server must gate even alongside optional ones");
    match error {
        MekaError::McpTurnGated { servers } => {
            let names: Vec<&str> = servers.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(names, vec!["bridge"]);
        }
        other => panic!("expected McpTurnGated, got {other:?}"),
    }
}

#[test]
fn a_thinking_only_round_is_nudged_once() {
    // Thinking-only end_turn: nudge once.
    assert!(should_nudge_thinking_only(
        false,
        false,
        &StopReason::EndTurn,
        false
    ));
    // Thinking-only unrecognized reason (e.g. pause_turn): nudge once.
    assert!(should_nudge_thinking_only(
        false,
        false,
        &StopReason::Unknown,
        false,
    ));
    // Already nudged this turn: no second nudge (prevents loops).
    assert!(!should_nudge_thinking_only(
        false,
        false,
        &StopReason::EndTurn,
        true
    ));
    // Visible text present: nothing to recover.
    assert!(!should_nudge_thinking_only(
        false,
        true,
        &StopReason::EndTurn,
        false
    ));
    // Tool calls present: the tool path drives continuation.
    assert!(!should_nudge_thinking_only(
        true,
        false,
        &StopReason::EndTurn,
        false
    ));
    // MaxTokens and Refusal carry their own outcomes; don't retry them.
    assert!(!should_nudge_thinking_only(
        false,
        false,
        &StopReason::MaxTokens,
        false
    ));
    assert!(!should_nudge_thinking_only(
        false,
        false,
        &StopReason::Refusal,
        false,
    ));
}

/// The request is the conversation, whole. A cap on the message count is the obvious way to
/// bound a request, and it is the wrong one: what it drops has never been summarized, so a
/// long session forgets its opening brief with nothing on any surface to say so. Driven through
/// a tool round, since a cap applied only at the turn's start would pass a single-request test.
#[tokio::test]
async fn every_request_of_a_turn_carries_the_whole_conversation() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-0".to_string(),
                name: "does_not_exist".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({}),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::ToolUse,
            },
        ],
        text_round("done"),
    ]));
    let (agent, _store) = agent_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    let mut messages = alternating_turns(150);
    let history = messages.len();

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("work".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let requests = provider.streams();
    assert_eq!(requests.len(), 2, "one tool round and the request after it");
    // The history plus this turn's prompt, then plus the tool call and its result.
    assert_eq!(requests[0].messages.len(), history + 1);
    assert_eq!(requests[1].messages.len(), history + 3);
    for request in &requests {
        assert_eq!(
            request.messages[0].text_content(),
            "question 0",
            "the request opens on the conversation's first message"
        );
    }
}

#[tokio::test]
async fn execution_context_tracks_the_profile_and_host_without_unavailable_task_tools() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("first"),
        text_round("second"),
    ]));
    let registry = meka_tools::ToolRegistry::for_test(Vec::new());
    registry.enable_background_for_test();
    let (mut agent, _store) = agent_with_registry_for_test(provider.clone(), registry).await;
    agent.options.one_shot = true;
    // The fixture's override would stand in for the prompt this test is about.
    agent.options.system_prompt_override = None;
    agent.cells.permission.set_approvals(true);
    let mut conversation = Conversation::new();
    for vision in [false, true] {
        agent.set_provider(meka_provider::ResolvedProfile {
            provider: provider.clone(),
            profile: "test-profile".into(),
            context_window: 200_000,
            vision,
            max_output_tokens: None,
        });
        agent
            .run_turn(
                &mut conversation,
                TurnInput::from_parts("continue".into(), Vec::new()).expect("prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect("turn");
    }
    let requests = provider.streams();
    for (request, vision) in requests.iter().zip([false, true]) {
        let context = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .expect("user")
            .wire_text();
        assert!(
            context.contains(if vision {
                "Image input: enabled"
            } else {
                "Image input: disabled"
            }),
            "{context}"
        );
        assert!(context.contains("Approvals: off"), "{context}");
        assert!(!context.contains("task_list"), "{context}");
        assert!(!context.contains("task_cancel"), "{context}");
        // The delivery rule is stated once, in the system prompt the turn sent, and names
        // only the task tools the session registered: none.
        let system = &request.system_prompt;
        assert!(system.contains("without another model turn"), "{system}");
        assert!(!system.contains("task_list"), "{system}");
        assert!(!system.contains("task_cancel"), "{system}");
    }
}

// ---- The checklist's hold on the turn ----

fn checklist_notices(recorder: &meka_base::ports::testing::Recorder) -> Vec<String> {
    recorder
        .events()
        .iter()
        .filter_map(|event| match event {
            EngineEvent::Notice(notice) if notice.text.starts_with("Checklist:") => {
                Some(notice.text.clone())
            }
            _ => None,
        })
        .collect()
}

fn nudges_in(messages: &Conversation) -> usize {
    messages
        .as_slice()
        .iter()
        .filter(|message| message.is_nudge())
        .count()
}

#[test]
fn the_checklist_rule_binds_a_normal_end_with_open_items_under_the_cap() {
    use meka_base::conversation::StopReason;

    assert!(should_nudge_checklist(false, &StopReason::EndTurn, 1, 0, 0));
    assert!(should_nudge_checklist(
        false,
        &StopReason::Unknown,
        1,
        CHECKLIST_NUDGE_LIMIT - 1,
        CHECKLIST_NUDGES_PER_TURN - 1
    ));
    assert!(
        !should_nudge_checklist(true, &StopReason::EndTurn, 1, 0, 0),
        "a tool round runs"
    );
    assert!(
        !should_nudge_checklist(false, &StopReason::EndTurn, 0, 0, 0),
        "nothing is open"
    );
    assert!(
        !should_nudge_checklist(false, &StopReason::EndTurn, 1, CHECKLIST_NUDGE_LIMIT, 3),
        "the cap on a run"
    );
    assert!(
        !should_nudge_checklist(false, &StopReason::EndTurn, 1, 0, CHECKLIST_NUDGES_PER_TURN),
        "the cap on the turn, whatever the run"
    );
    assert!(!should_nudge_checklist(
        false,
        &StopReason::MaxTokens,
        1,
        0,
        0
    ));
    assert!(!should_nudge_checklist(
        false,
        &StopReason::Refusal,
        1,
        0,
        0
    ));
    assert!(!should_nudge_checklist(
        false,
        &StopReason::ToolUse,
        1,
        0,
        0
    ));
}

/// The reply that would have ended the turn is answered with the open items, and the turn
/// ends only once they are disposed of: the one notice per nudge is what tells a watcher the
/// turn is still going.
#[tokio::test]
async fn a_reply_that_leaves_an_item_open_is_nudged_until_the_item_is_disposed_of() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["write the tests"]}),
        ),
        answer_round("I have planned it.", MockStopReason::EndTurn),
        checklist_call_round(
            "edit-1",
            "checklist_edit",
            serde_json::json!({"id": 1, "status": "completed"}),
        ),
        answer_round("Done.", MockStopReason::EndTurn),
    ]));
    let (mut agent, store) = agent_for_test(provider).await;
    register_checklist_tools(&agent, &store);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let mut messages = Conversation::new();

    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("plan and do it".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn ends");

    assert!(matches!(outcome, TurnOutcome {
        stop_reason: StopReason::EndTurn,
        ..
    }));
    assert_eq!(nudges_in(&messages), 1, "{:?}", messages.as_slice());
    let last = messages.as_slice().last().expect("a reply");
    assert_eq!(
        last.text_content(),
        "Done.",
        "the turn ended on the reply after the edit"
    );
    assert_eq!(checklist_notices(&recorder), vec![
        "Checklist: 1 open item, continuing, nudge 1 of 3".to_string()
    ]);
    assert!(agent.cells.checklist.get().items.is_empty());
}

/// Three answers in a row that touch no tool end the turn with the item where it is and a
/// notice saying so; a tool round in between starts the count over.
#[tokio::test]
async fn the_cap_ends_a_turn_that_answers_the_nudge_three_times_without_a_tool() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["x"]}),
        ),
        answer_round("one", MockStopReason::EndTurn),
        answer_round("two", MockStopReason::EndTurn),
        checklist_call_round("read-1", "checklist_read", serde_json::json!({})),
        answer_round("three", MockStopReason::EndTurn),
        answer_round("four", MockStopReason::EndTurn),
        answer_round("five", MockStopReason::EndTurn),
        answer_round("six", MockStopReason::EndTurn),
    ]));
    let (mut agent, store) = agent_for_test(provider).await;
    register_checklist_tools(&agent, &store);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let mut messages = Conversation::new();

    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("do x".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn ends");

    assert!(matches!(outcome, TurnOutcome {
        stop_reason: StopReason::EndTurn,
        ..
    }));
    // Two nudges, a read that resets the count, three more, then the cap lets "six" stand.
    assert_eq!(nudges_in(&messages), 5, "{:?}", messages.as_slice());
    assert_eq!(
        messages.as_slice().last().expect("a reply").text_content(),
        "six"
    );
    assert_eq!(checklist_notices(&recorder), vec![
        "Checklist: 1 open item, continuing, nudge 1 of 3".to_string(),
        "Checklist: 1 open item, continuing, nudge 2 of 3".to_string(),
        "Checklist: 1 open item, continuing, nudge 1 of 3".to_string(),
        "Checklist: 1 open item, continuing, nudge 2 of 3".to_string(),
        "Checklist: 1 open item, continuing, nudge 3 of 3".to_string(),
        "Checklist: 1 item left open after 3 nudges".to_string(),
    ]);
    assert_eq!(
        agent.cells.checklist.get().items.len(),
        1,
        "left where it was"
    );
}

/// A deferral is the honest way to stop: it does not hold the turn, and the nudge never fires.
#[tokio::test]
async fn a_deferred_item_does_not_hold_the_turn() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["ask Sam"]}),
        ),
        checklist_call_round(
            "edit-1",
            "checklist_edit",
            serde_json::json!({"id": 1, "status": "deferred", "reason": "waiting on Sam"}),
        ),
        answer_round("Asked; waiting.", MockStopReason::EndTurn),
    ]));
    let (mut agent, store) = agent_for_test(provider).await;
    register_checklist_tools(&agent, &store);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let mut messages = Conversation::new();

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("ask Sam".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn ends");

    assert_eq!(nudges_in(&messages), 0, "{:?}", messages.as_slice());
    assert!(checklist_notices(&recorder).is_empty());
    assert_eq!(agent.cells.checklist.get().items.len(), 1);
}

/// A task that exited while the deferring turn was still running has reported nothing yet, so
/// the item keeps waiting and that turn ends without a nudge. Once the outcome has been
/// delivered the item is open again, and the nudge names the task and how it ended.
#[tokio::test]
async fn an_item_deferred_on_a_task_waits_for_its_report_not_its_exit() {
    use meka_base::task::TaskStatus;
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["read the build log"]}),
        ),
        checklist_call_round(
            "edit-1",
            "checklist_edit",
            serde_json::json!({
                "id": 1, "status": "deferred", "reason": "building", "task": "1a2b3c4d"
            }),
        ),
        answer_round("Build started.", MockStopReason::EndTurn),
        answer_round("Noted.", MockStopReason::EndTurn),
        checklist_call_round(
            "edit-2",
            "checklist_edit",
            serde_json::json!({"id": 1, "status": "completed"}),
        ),
        answer_round("Read it.", MockStopReason::EndTurn),
    ]));
    let (mut agent, store) = agent_for_test(provider).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells.session_id.set(session_id);
    register_checklist_tools(&agent, &store);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let task_id = "1a2b3c4d-0000-4000-8000-000000000000";
    store
        .background_store()
        .start_background_task(&meka_base::task::BackgroundTask {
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
    store
        .background_store()
        .finish_background_task(task_id, TaskStatus::Completed, None, None)
        .await
        .expect("the task ends before the deferral, which the resolver allows");
    let mut messages = Conversation::new();

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("build and read".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the deferring turn ends");
    assert_eq!(
        nudges_in(&messages),
        0,
        "exited but unreported, the task holds nothing: {:?}",
        messages.as_slice()
    );

    store
        .background_store()
        .mark_background_tasks_delivered(&[task_id.to_string()])
        .await
        .expect("the driver stamps the row before the reporting turn");
    let task = store
        .background_store()
        .background_task_by_id(task_id)
        .await
        .expect("read")
        .expect("the row");
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::outcomes(vec![task]),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the reporting turn ends");

    let nudge = messages
        .as_slice()
        .iter()
        .filter_map(|message| message.nudge().map(|(_, text)| text.to_string()))
        .next()
        .expect("the reported task reopened the item");
    assert!(
        nudge.contains("task 1a2b3c4d finished, so this item is open again"),
        "{nudge}"
    );
    assert!(agent.cells.checklist.get().items.is_empty());
}

/// The live shape: the item is deferred on a task that is still running, the turn ends, the
/// task ends, and its outcome opens a turn of its own. A reply in that turn that leaves the
/// item where it is does not end the turn: the task has ended, so the item is open again.
#[tokio::test]
async fn an_outcome_turn_is_nudged_for_the_item_deferred_on_its_task() {
    use meka_base::task::TaskStatus;
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        // Turn 1: defer on the running task and stop, which is allowed.
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["report the build result"]}),
        ),
        checklist_call_round(
            "edit-1",
            "checklist_edit",
            serde_json::json!({
                "id": 1, "status": "deferred", "reason": "building", "task": "1a2b3c4d"
            }),
        ),
        answer_round("Build started.", MockStopReason::EndTurn),
        // Turn 2, opened by the outcome: the model notes it and stops, which is not allowed.
        answer_round("Noted.", MockStopReason::EndTurn),
        checklist_call_round(
            "edit-2",
            "checklist_edit",
            serde_json::json!({"id": 1, "status": "completed"}),
        ),
        answer_round("Reported.", MockStopReason::EndTurn),
    ]));
    let (mut agent, store) = agent_for_test(provider).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells.session_id.set(session_id);
    register_checklist_tools(&agent, &store);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let task_id = "1a2b3c4d-0000-4000-8000-000000000000";
    store
        .background_store()
        .start_background_task(&meka_base::task::BackgroundTask {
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
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("build and report".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the first turn ends");
    assert_eq!(
        nudges_in(&messages),
        0,
        "deferred on a running task, the item waits"
    );

    store
        .background_store()
        .finish_background_task(task_id, TaskStatus::Completed, Some("ok".to_string()), None)
        .await
        .expect("the task ends");
    store
        .background_store()
        .mark_background_tasks_delivered(&[task_id.to_string()])
        .await
        .expect("the driver stamps the row before the reporting turn");
    let task = store
        .background_store()
        .background_task_by_id(task_id)
        .await
        .expect("read")
        .expect("the row");
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::outcomes(vec![task]),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the outcome turn ends");

    assert_eq!(
        nudges_in(&messages),
        1,
        "the ended task reopened the item: {:?}",
        messages.as_slice()
    );
    assert!(agent.cells.checklist.get().items.is_empty());
}

/// The list the model reads is the one the turn's end holds it to. In the turn that reports
/// the task, `checklist_read` and the list an add or an edit echoes show the item open again,
/// as the nudge would; before the report, an exited task still holds it, and the deferral's
/// echo says so.
#[tokio::test]
async fn a_report_turn_reads_the_item_deferred_on_its_task_as_open_again() {
    use meka_base::task::TaskStatus;
    use meka_provider::mock::MockStopReason;

    let (agent, store, session_id, _recorder) = checklist_agent_with_session(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["read the build log"]}),
        ),
        defer_round("edit-1", 1, "1a2b3c4d"),
        answer_round("Build started.", MockStopReason::EndTurn),
        checklist_call_round("read-1", "checklist_read", serde_json::json!({})),
        checklist_call_round(
            "add-2",
            "checklist_add",
            serde_json::json!({"items": ["tell Sam"]}),
        ),
        checklist_call_round(
            "edit-2",
            "checklist_edit",
            serde_json::json!({"id": 2, "status": "in_progress"}),
        ),
        complete_round("edit-3", 1),
        complete_round("edit-4", 2),
        answer_round("Read it.", MockStopReason::EndTurn),
    ])
    .await;
    start_running_task(&store, session_id, TASK_A).await;
    store
        .background_store()
        .finish_background_task(TASK_A, TaskStatus::Completed, None, None)
        .await
        .expect("the task exits ahead of the deferral");
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("build and read".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the deferring turn ends");
    let task = claim_task(&store, TASK_A).await;
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::outcomes(vec![task]),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the reporting turn ends");

    let result = |call: &str| {
        messages
            .as_slice()
            .iter()
            .flat_map(|message| message.content.iter())
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == call => match content.first() {
                    Some(ToolResultContent::Text { text }) => Some(text.clone()),
                    _ => None,
                },
                _ => None,
            })
            .unwrap_or_else(|| panic!("a result for {call}"))
    };
    let waiting = "- 1 (deferred until task 1a2b3c4d reports: building): read the build log";
    assert!(result("edit-1").contains(waiting), "{}", result("edit-1"));
    let reopened = "- 1 (task 1a2b3c4d finished, so this item is open again; was deferred: \
                        building): read the build log";
    for call in ["read-1", "add-2", "edit-2"] {
        assert!(result(call).contains(reopened), "{call}: {}", result(call));
    }
    assert_eq!(nudges_in(&messages), 0, "{:?}", messages.as_slice());
    assert!(agent.cells.checklist.get().items.is_empty());
}

/// A running task `task_id` of `session_id`, as a backgrounded call records one.
async fn start_running_task(store: &Store, session_id: Uuid, task_id: &str) {
    store
        .background_store()
        .start_background_task(&meka_base::task::BackgroundTask {
            id: task_id.to_string(),
            session_id,
            tool: "shell_execute".to_string(),
            label: "make".to_string(),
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
        .expect("a task");
}

/// Stamp `task_id` delivered and read its row back, the way every host does ahead of the turn
/// that reports it.
async fn claim_task(store: &Store, task_id: &str) -> meka_base::task::BackgroundTask {
    store
        .background_store()
        .mark_background_tasks_delivered(&[task_id.to_string()])
        .await
        .expect("the driver stamps the row before the reporting turn");
    store
        .background_store()
        .background_task_by_id(task_id)
        .await
        .expect("read")
        .expect("the row")
}

/// An agent with the checklist tools, a recorder and a session of its own, so a task can be
/// recorded for it.
async fn checklist_agent_with_session(
    rounds: Vec<Vec<MockEvent>>,
) -> (Agent, Store, Uuid, Arc<meka_base::ports::testing::Recorder>) {
    let provider = Arc::new(MockProvider::from_rounds(rounds));
    let (mut agent, store) = agent_for_test(provider).await;
    let session_id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells.session_id.set(session_id);
    register_checklist_tools(&agent, &store);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    (agent, store, session_id, recorder)
}

fn nudge_text(messages: &Conversation) -> String {
    messages
        .as_slice()
        .iter()
        .filter_map(|message| message.nudge().map(|(_, text)| text.to_string()))
        .next_back()
        .expect("a nudge")
}

const TASK_A: &str = "1a2b3c4d-0000-4000-8000-000000000000";
const TASK_B: &str = "2b3c4d5e-0000-4000-8000-000000000000";

fn defer_round(id: &str, item: u64, task: &str) -> Vec<MockEvent> {
    checklist_call_round(
        id,
        "checklist_edit",
        serde_json::json!({
            "id": item, "status": "deferred", "reason": "building", "task": task
        }),
    )
}

/// The task ends after the model has started it and before it defers the item on it, inside
/// the same turn. The deferral is accepted: the task has exited but not reported, and the
/// report is what reopens the item, in the turn that carries it.
#[tokio::test]
async fn a_task_that_ends_before_the_deferral_in_the_same_turn_is_still_one_to_wait_on() {
    use meka_base::task::TaskStatus;
    use meka_provider::mock::MockStopReason;

    let mut deferral = vec![MockEvent::Sleep { ms: 300 }];
    deferral.extend(defer_round("edit-1", 1, "1a2b3c4d"));
    let (agent, store, session_id, _recorder) = checklist_agent_with_session(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["read the build log"]}),
        ),
        deferral,
        answer_round("Build started.", MockStopReason::EndTurn),
        answer_round("Noted.", MockStopReason::EndTurn),
        complete_round("edit-2", 1),
        answer_round("Read it.", MockStopReason::EndTurn),
    ])
    .await;
    start_running_task(&store, session_id, TASK_A).await;
    tokio::spawn({
        let store = store.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            store
                .background_store()
                .finish_background_task(TASK_A, TaskStatus::Completed, None, None)
                .await
                .expect("the task ends during the model's pause");
        }
    });
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("build and read".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the deferring turn ends");
    let task = store
        .background_store()
        .background_task_by_id(TASK_A)
        .await
        .expect("read")
        .expect("the row");
    assert_eq!(
        task.status,
        TaskStatus::Completed,
        "the task ended inside the turn"
    );
    let item = &agent.cells.checklist.get().items[0];
    assert_eq!(item.status, meka_base::checklist::ChecklistStatus::Deferred);
    assert_eq!(item.task.as_deref(), Some("1a2b3c4d"));
    assert_eq!(nudges_in(&messages), 0, "{:?}", messages.as_slice());

    let task = claim_task(&store, TASK_A).await;
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::outcomes(vec![task]),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the reporting turn ends");
    assert!(nudge_text(&messages).contains("task 1a2b3c4d finished, so this item is open again"));
    assert!(agent.cells.checklist.get().items.is_empty());
}

/// The task ends after the deferral and before the turn's end. The end-of-turn check sees a
/// task that has exited and not reported, and holds nothing; the report's turn is the one
/// held.
#[tokio::test]
async fn a_task_that_ends_after_the_deferral_and_before_the_turns_end_holds_nothing_yet() {
    use meka_base::task::TaskStatus;
    use meka_provider::mock::MockStopReason;

    let (agent, store, session_id, recorder) = checklist_agent_with_session(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["read the build log"]}),
        ),
        defer_round("edit-1", 1, "1a2b3c4d"),
        vec![
            MockEvent::Sleep { ms: 300 },
            MockEvent::Text {
                text: "Build started.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ],
        answer_round("Noted.", MockStopReason::EndTurn),
        complete_round("edit-2", 1),
        answer_round("Read it.", MockStopReason::EndTurn),
    ])
    .await;
    start_running_task(&store, session_id, TASK_A).await;
    tokio::spawn({
        let store = store.clone();
        let list = agent.cells.checklist.clone();
        async move {
            // After the deferral, inside the turn: the pause in the last round is where this
            // lands.
            while list
                .get()
                .items
                .first()
                .and_then(|item| item.task.as_deref())
                .is_none()
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            store
                .background_store()
                .finish_background_task(TASK_A, TaskStatus::Completed, None, None)
                .await
                .expect("the task ends after the deferral");
        }
    });
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("build and read".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the deferring turn ends");
    let task = store
        .background_store()
        .background_task_by_id(TASK_A)
        .await
        .expect("read")
        .expect("the row");
    assert_eq!(
        task.status,
        TaskStatus::Completed,
        "the task ended inside the turn"
    );
    assert_eq!(
        nudges_in(&messages),
        0,
        "exited but unreported, it holds nothing: {:?}",
        messages.as_slice()
    );
    assert!(checklist_notices(&recorder).is_empty());

    let task = claim_task(&store, TASK_A).await;
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::outcomes(vec![task]),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the reporting turn ends");
    assert_eq!(nudges_in(&messages), 1);
    assert_eq!(checklist_notices(&recorder), vec![
        "Checklist: 1 open item, continuing, nudge 1 of 3".to_string()
    ]);
    assert!(agent.cells.checklist.get().items.is_empty());
}

/// In the turn that reports the task, deferring the item on that task again is refused: the
/// report has arrived, so the item would be open at once and the nudge would never end. A
/// new reason states the deferral afresh, off the task, and that ends the turn.
#[tokio::test]
async fn re_deferring_on_the_task_that_reported_is_refused_and_a_new_reason_moves_off_it() {
    use meka_base::task::TaskStatus;
    use meka_provider::mock::MockStopReason;

    let (agent, store, session_id, recorder) = checklist_agent_with_session(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["report the build result"]}),
        ),
        defer_round("edit-1", 1, "1a2b3c4d"),
        answer_round("Build started.", MockStopReason::EndTurn),
        // The reporting turn: a note, the nudge, a re-deferral on the same task (refused), a
        // bare re-deferral that would keep it (refused), then one with a new reason.
        answer_round("Noted.", MockStopReason::EndTurn),
        defer_round("edit-2", 1, "1a2b3c4d"),
        checklist_call_round(
            "edit-3",
            "checklist_edit",
            serde_json::json!({"id": 1, "status": "deferred"}),
        ),
        checklist_call_round(
            "edit-4",
            "checklist_edit",
            serde_json::json!({"id": 1, "status": "deferred", "reason": "Sam reviews it"}),
        ),
        answer_round("Handed to Sam.", MockStopReason::EndTurn),
    ])
    .await;
    start_running_task(&store, session_id, TASK_A).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("build and report".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the first turn ends");
    store
        .background_store()
        .finish_background_task(TASK_A, TaskStatus::Failed, Some("boom".to_string()), None)
        .await
        .expect("the task fails");
    let task = claim_task(&store, TASK_A).await;
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::outcomes(vec![task]),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the reporting turn ends");

    let refusals = messages
        .as_slice()
        .iter()
        .flat_map(|message| message.content.iter())
        .filter(|block| match block {
            ContentBlock::ToolResult {
                is_error, content, ..
            } => {
                *is_error
                    && content.iter().any(|content| match content {
                        meka_base::conversation::ToolResultContent::Text { text } => {
                            text.contains("failed and has reported")
                        }
                        _ => false,
                    })
            }
            _ => false,
        })
        .count();
    assert_eq!(
        refusals,
        2,
        "named and kept alike: {:?}",
        messages.as_slice()
    );
    assert!(nudge_text(&messages).contains("task 1a2b3c4d failed, so this item is open again"));
    assert_eq!(nudges_in(&messages), 1);
    assert_eq!(checklist_notices(&recorder), vec![
        "Checklist: 1 open item, continuing, nudge 1 of 3".to_string()
    ]);
    let item = &agent.cells.checklist.get().items[0];
    assert_eq!(item.status, meka_base::checklist::ChecklistStatus::Deferred);
    assert_eq!(item.reason.as_deref(), Some("Sam reviews it"));
    assert_eq!(item.task, None, "off the task, so the turn could end");
}

/// An outcome that does not warrant a turn of its own rides the next prompt, and the item
/// reopens there; the nudge says how the task ended, in the report's own words.
#[tokio::test]
async fn an_item_on_a_task_that_was_canceled_or_interrupted_reopens_on_the_prompt_the_report_rides()
{
    use meka_base::task::TaskStatus;
    use meka_provider::mock::MockStopReason;

    for (how, ended) in [
        (Some(TaskStatus::Canceled), "was canceled"),
        (None, "was interrupted"),
    ] {
        let (agent, store, session_id, _recorder) = checklist_agent_with_session(vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["report the build result"]}),
            ),
            defer_round("edit-1", 1, "1a2b3c4d"),
            answer_round("Build started.", MockStopReason::EndTurn),
            answer_round("Nothing else.", MockStopReason::EndTurn),
            checklist_call_round(
                "edit-2",
                "checklist_edit",
                serde_json::json!({"id": 1, "status": "canceled", "reason": "no build to report"}),
            ),
            answer_round("Dropped it.", MockStopReason::EndTurn),
        ])
        .await;
        start_running_task(&store, session_id, TASK_A).await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::TurnInput::from_parts("build and report".to_string(), Vec::new())
                    .expect("a prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect("the first turn ends");
        match how {
            Some(status) => store
                .background_store()
                .finish_background_task(TASK_A, status, None, None)
                .await
                .expect("the user cancels it"),
            None => {
                store
                    .background_store()
                    .sweep_interrupted_background_tasks(session_id)
                    .await
                    .expect("a later process sweeps it");
            }
        }
        let task = claim_task(&store, TASK_A).await;
        agent
            .run_turn(
                &mut messages,
                crate::TurnInput::from_parts("anything else?".to_string(), Vec::new())
                    .expect("a prompt")
                    .riding(vec![task]),
                crate::TurnCancellation::new(),
            )
            .await
            .expect("the carrying turn ends");
        let nudge = nudge_text(&messages);
        assert!(
            nudge.contains(&format!(
                "task 1a2b3c4d {ended}, so this item is open again"
            )),
            "{nudge}"
        );
        assert!(agent.cells.checklist.get().items.is_empty());
    }
}

/// Two items on two tasks: the report of one reopens its item alone, with the other listed
/// for reference, and a batch that reports both reopens both.
#[tokio::test]
async fn only_the_items_on_the_tasks_that_reported_reopen() {
    use meka_base::task::TaskStatus;
    use meka_provider::mock::MockStopReason;

    let (agent, store, session_id, _recorder) = checklist_agent_with_session(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["read log A", "read log B", "read log C"]}),
        ),
        defer_round("edit-1", 1, "1a2b3c4d"),
        defer_round("edit-2", 2, "2b3c4d5e"),
        checklist_call_round(
            "edit-3",
            "checklist_edit",
            serde_json::json!({"id": 3, "status": "deferred", "reason": "after A and B"}),
        ),
        answer_round("Both started.", MockStopReason::EndTurn),
        // A reports alone.
        answer_round("Noted A.", MockStopReason::EndTurn),
        complete_round("edit-4", 1),
        answer_round("Read A.", MockStopReason::EndTurn),
    ])
    .await;
    start_running_task(&store, session_id, TASK_A).await;
    start_running_task(&store, session_id, TASK_B).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("build both".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the deferring turn ends");
    assert_eq!(nudges_in(&messages), 0);

    store
        .background_store()
        .finish_background_task(TASK_A, TaskStatus::Completed, None, None)
        .await
        .expect("A ends");
    let task = claim_task(&store, TASK_A).await;
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::outcomes(vec![task]),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("A's turn ends");
    let nudge = nudge_text(&messages);
    assert!(
        nudge.contains(
            "Open:\n- 1 (task 1a2b3c4d finished, so this item is open again; was deferred: \
                 building): read log A\n\nDeferred, for reference:\n- 2 (deferred until task \
                 2b3c4d5e reports: building): read log B\n- 3 (deferred: after A and B): read \
                 log C\n"
        ),
        "{nudge}"
    );
    let open: Vec<u64> = agent
        .cells
        .checklist
        .get()
        .items
        .iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(open, vec![2, 3], "B and C still wait");
}

/// Two tasks reporting in one batch reopen both their items in the one turn.
#[tokio::test]
async fn a_batch_of_reports_reopens_every_item_on_them() {
    use meka_base::task::TaskStatus;
    use meka_provider::mock::MockStopReason;

    let (agent, store, session_id, _recorder) = checklist_agent_with_session(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["read log A", "read log B"]}),
        ),
        defer_round("edit-1", 1, "1a2b3c4d"),
        defer_round("edit-2", 2, "2b3c4d5e"),
        answer_round("Both started.", MockStopReason::EndTurn),
        answer_round("Noted both.", MockStopReason::EndTurn),
        complete_round("edit-3", 1),
        complete_round("edit-4", 2),
        answer_round("Read both.", MockStopReason::EndTurn),
    ])
    .await;
    start_running_task(&store, session_id, TASK_A).await;
    start_running_task(&store, session_id, TASK_B).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("build both".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the deferring turn ends");
    for (task, status) in [
        (TASK_A, TaskStatus::Completed),
        (TASK_B, TaskStatus::Failed),
    ] {
        store
            .background_store()
            .finish_background_task(task, status, None, None)
            .await
            .expect("ends");
    }
    let batch = vec![
        claim_task(&store, TASK_A).await,
        claim_task(&store, TASK_B).await,
    ];
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::outcomes(batch),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the batch's turn ends");
    let nudge = nudge_text(&messages);
    assert!(
        nudge.contains("(task 1a2b3c4d finished, so this item is open again;"),
        "{nudge}"
    );
    assert!(
        nudge.contains("(task 2b3c4d5e failed, so this item is open again;"),
        "{nudge}"
    );
    assert!(!nudge.contains("for reference"), "{nudge}");
    assert!(agent.cells.checklist.get().items.is_empty());
}

/// A tool round between two nudges resets the run the cap counts, which a round that only
/// reads the list would otherwise turn into a turn that never ends. The bound on the turn
/// ends it after nine, and the notice names that bound.
#[tokio::test]
async fn a_tool_round_between_every_two_nudges_does_not_buy_more_than_nine_in_a_turn() {
    use meka_provider::mock::MockStopReason;

    let mut rounds = vec![checklist_call_round(
        "add-1",
        "checklist_add",
        serde_json::json!({"items": ["write the tests"]}),
    )];
    for nudge in 0..CHECKLIST_NUDGES_PER_TURN {
        rounds.push(answer_round("Done.", MockStopReason::EndTurn));
        rounds.push(checklist_call_round(
            &format!("read-{nudge}"),
            "checklist_read",
            serde_json::json!({}),
        ));
    }
    rounds.push(answer_round("Done.", MockStopReason::EndTurn));
    // One more than the turn may use: a loop that got here would take it.
    rounds.push(answer_round("Still done.", MockStopReason::EndTurn));
    let (agent, _store, _session_id, recorder) = checklist_agent_with_session(rounds).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("plan and do it".to_string(), Vec::new())
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn ends");
    assert_eq!(nudges_in(&messages), CHECKLIST_NUDGES_PER_TURN as usize);
    let notices = checklist_notices(&recorder);
    assert_eq!(
        notices.len(),
        CHECKLIST_NUDGES_PER_TURN as usize + 1,
        "{notices:?}"
    );
    assert!(
        notices[..CHECKLIST_NUDGES_PER_TURN as usize]
            .iter()
            .all(|notice| notice == "Checklist: 1 open item, continuing, nudge 1 of 3"),
        "every run was reset by the read: {notices:?}"
    );
    assert_eq!(
        notices[CHECKLIST_NUDGES_PER_TURN as usize],
        "Checklist: 1 item left open after 9 nudges this turn"
    );
    assert_eq!(agent.cells.checklist.get().items.len(), 1);
    assert_eq!(
        messages
            .as_slice()
            .last()
            .map(Message::text_content)
            .as_deref(),
        Some("Done."),
        "the turn ended on the reply after the ninth nudge"
    );
}

/// A session whose items were all disposed of has a list with a counter and no items; read
/// back on open, that is nothing to show and nothing to announce, where a list with items is
/// owed to the surface that was not there when they were added.
#[tokio::test]
async fn a_list_read_back_is_announced_only_when_it_has_items_to_show() {
    let (agent, store, _session_id, recorder) = checklist_agent_with_session(Vec::new()).await;
    drop(store);
    let mut emptied = Conversation::new();
    emptied.append(Message::user("plan"));
    emptied.append(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "add-1".to_string(),
            name: "checklist_add".to_string(),
            input: serde_json::json!({"items": ["a"]}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    });
    emptied.append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "add-1".to_string(),
            content: vec![meka_base::conversation::ToolResultContent::Text {
                text: "ok".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
    emptied.append(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "edit-1".to_string(),
            name: "checklist_edit".to_string(),
            input: serde_json::json!({"id": 1, "status": "completed"}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    });
    emptied.append(Message {
        role: Role::User,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: "edit-1".to_string(),
            content: vec![meka_base::conversation::ToolResultContent::Text {
                text: "ok".to_string(),
            }],
            is_error: false,
            display: None,
        }],
        provider_fields: None,
    });
    agent.hydrate_checklist(&emptied).await;
    let announced = || {
        recorder
            .events()
            .iter()
            .filter(|event| matches!(event, EngineEvent::ChecklistUpdated { .. }))
            .count()
    };
    assert_eq!(announced(), 0, "an emptied list is nothing to show");

    let mut open = Conversation::new();
    open.append(Message::user("plan"));
    open.append(emptied.as_slice()[1].clone());
    open.append(emptied.as_slice()[2].clone());
    agent.hydrate_checklist(&open).await;
    assert_eq!(announced(), 1, "a list with an item is owed to the surface");
    agent.hydrate_checklist(&open).await;
    assert_eq!(announced(), 1, "and not twice for the same list");
}

/// A stop with its own outcome is never answered with the list: the turn ends on its own terms.
#[tokio::test]
async fn a_token_limit_stop_is_not_nudged() {
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        checklist_call_round(
            "add-1",
            "checklist_add",
            serde_json::json!({"items": ["x"]}),
        ),
        answer_round("cut sh", MockStopReason::MaxTokens),
    ]));
    let (mut agent, store) = agent_for_test(provider).await;
    register_checklist_tools(&agent, &store);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    let mut messages = Conversation::new();

    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("do x".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn ends");

    assert!(matches!(outcome, TurnOutcome {
        stop_reason: StopReason::MaxTokens,
        ..
    }));
    assert_eq!(nudges_in(&messages), 0);
    assert!(checklist_notices(&recorder).is_empty());
}

/// A turn starts from what the log records, not from what the cell happened to hold: a
/// session made resident, a rewind on another host and a worker's follow-up all arrive this
/// way.
#[tokio::test]
async fn a_turn_reads_the_checklist_back_from_the_conversation_it_starts_on() {
    use meka_base::conversation::{Event, Role};
    use meka_provider::mock::MockStopReason;

    let provider = Arc::new(MockProvider::from_rounds(vec![
        answer_round("Still on it.", MockStopReason::EndTurn),
        checklist_call_round(
            "edit-1",
            "checklist_edit",
            serde_json::json!({"id": 1, "status": "completed"}),
        ),
        answer_round("Done.", MockStopReason::EndTurn),
    ]));
    let (mut agent, store) = agent_for_test(provider).await;
    register_checklist_tools(&agent, &store);
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    // The log of an earlier process: an item added, the turn ended; the cell knows nothing.
    let mut messages = Conversation::from_events(vec![
        Event::Append(Message::user("plan")),
        Event::Append(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "add-0".to_string(),
                name: "checklist_add".to_string(),
                input: serde_json::json!({"items": ["finish the report"]}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        }),
        Event::Append(Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "add-0".to_string(),
                content: vec![meka_base::conversation::ToolResultContent::Text {
                    text: "Added with ids 1.".to_string(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        }),
        Event::Append(Message::assistant_text("Planned.")),
    ]);
    assert!(
        agent.cells.checklist.get().items.is_empty(),
        "the cell starts cold"
    );

    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("carry on".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn ends");

    assert_eq!(nudges_in(&messages), 1, "the recovered item held the turn");
    assert!(agent.cells.checklist.get().items.is_empty());
}

// ---- The screen, live and on a replay of the log ----
//
// A session the screen draws one way live and another once it is resumed is the failure
// these guard. They run real turns, draw each event on the screen's transcript as it arrives,
// then read the session's log back as the screen does when it opens one, and set the two side
// by side.

/// A turn that fails after the compaction it ran on its way in spent tokens persists the
/// session's counters with that spend, as its row records it, so a resume's `/status` agrees
/// with the turn rows.
#[tokio::test]
async fn a_failed_turn_persists_the_spend_of_its_compaction() {
    let spent = |input_tokens: u64, text: &str| {
        let mut round = vec![MockEvent::Usage { input_tokens }];
        round.extend(text_round(text));
        round
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        spent(10, "First answer."),
        spent(500, "A summary on the way in."),
        vec![MockEvent::Fail {
            message: "boom".to_string(),
        }],
    ]));
    let (agent, store) = agent_that_compacts_for_test(provider).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("one".to_string(), Vec::new()).expect("prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("first");
    agent.cells().record_context_tokens(190_000);
    let failed = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("two".to_string(), Vec::new()).expect("prompt"),
            crate::TurnCancellation::new(),
        )
        .await;
    assert!(failed.is_err(), "{failed:?}");
    let session = agent.session_id().expect("a session");
    let rows: u64 = store
        .turn_store()
        .load_turns_for_test(session)
        .await
        .expect("rows")
        .iter()
        .map(|row| row.usage.input_tokens)
        .sum();
    let persisted = store
        .load_session_stats(session)
        .await
        .expect("stats")
        .input_tokens;
    assert_eq!((rows, persisted), (510, 510));
}

/// A turn whose items were all withdrawn while it started, after the compaction it ran on its
/// way in, still has a row: the one that compaction's boundary names, with its spend.
#[tokio::test]
async fn a_turn_left_with_nothing_to_say_keeps_the_row_its_compaction_names() {
    use meka_base::conversation::InboxClass;
    use meka_store::inbox::NewInboxItem;
    let spent = |input_tokens: u64, text: &str| {
        let mut round = vec![MockEvent::Usage { input_tokens }];
        round.extend(text_round(text));
        round
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        spent(10, "First answer."),
        spent(500, "A summary on the way in."),
    ]));
    let (agent, store) = agent_that_compacts_for_test(provider).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("one".to_string(), Vec::new()).expect("prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("first");
    let session = agent.session_id().expect("a session");
    let inbox = store.inbox_store();
    let item = inbox
        .enqueue(
            NewInboxItem::from_parts(
                session,
                InboxClass::Steer,
                Some("test".to_string()),
                "never mind",
            )
            .expect("item"),
        )
        .await
        .expect("enqueue")
        .id;
    let waiting = inbox
        .take_pending(session, &[], chrono::Utc::now())
        .await
        .expect("pending");
    inbox.withdraw(item, None, None).await.expect("withdraw");
    agent.cells().record_context_tokens(190_000);
    let outcome = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::inbox(waiting).expect("items"),
            crate::TurnCancellation::new(),
        )
        .await;
    assert!(
        matches!(outcome, Err(MekaError::EmptyPrompt)),
        "{outcome:?}"
    );
    let rows = store
        .turn_store()
        .load_turns_for_test(session)
        .await
        .expect("rows");
    let spent_on_rows: u64 = rows.iter().map(|row| row.usage.input_tokens).sum();
    assert_eq!(spent_on_rows, 510);
    let named: Vec<Option<Uuid>> = store
        .history_page(session, meka_store::HistoryEdge::Before(None), 100)
        .await
        .expect("the history")
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, meka_store::HistoryKind::Compaction { .. }))
        .map(|entry| entry.turn_id)
        .collect();
    assert!(
        named
            .iter()
            .all(|turn| turn.is_some_and(|turn| rows.iter().any(|row| row.id == turn))),
        "every compaction names a turn on record: {named:?}"
    );
}

/// A turn's row is everything the turn spent, the compaction it ran on its way in included, and
/// a compaction between turns is a row of its own that its boundary names; the session's
/// record counts and sums the rows.
#[tokio::test]
async fn every_compaction_is_spent_on_a_turn_row() {
    use meka_base::turn::{TurnSource, TurnStatus};
    let spent = |input_tokens: u64, text: &str| {
        let mut round = vec![MockEvent::Usage { input_tokens }];
        round.extend(text_round(text));
        round
    };
    let provider = Arc::new(MockProvider::from_rounds(vec![
        spent(10, "First answer."),
        spent(700, "A summary between turns."),
        spent(20, "Second answer."),
        spent(500, "A summary on the way in."),
        spent(30, "Third answer."),
    ]));
    let (agent, store) = agent_that_compacts_for_test(provider).await;
    let mut messages = Conversation::new();
    let turn = async |agent: &Agent, messages: &mut Conversation, prompt: &str| {
        agent
            .run_turn(
                messages,
                crate::TurnInput::from_parts(prompt.to_string(), Vec::new()).expect("a prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
    };
    turn(&agent, &mut messages, "one").await;
    agent
        .compact_session(
            &mut messages,
            meka_tools::session::CompactRequest::new(
                meka_base::conversation::CompactionTrigger::Manual,
            ),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("the compaction");
    assert_eq!(
        agent.current_turn(),
        None,
        "the compaction's turn has ended"
    );
    let session = agent.session_id().expect("a session");
    assert_eq!(
        store
            .load_session_stats(session)
            .await
            .expect("the counters")
            .input_tokens,
        710,
        "the compaction's end persists the counters, as a turn's does"
    );
    turn(&agent, &mut messages, "two").await;
    // Past the ceiling, so the next turn compacts on its way in.
    agent.cells().record_context_tokens(190_000);
    turn(&agent, &mut messages, "three").await;

    let rows = store
        .turn_store()
        .load_turns_for_test(session)
        .await
        .expect("rows");
    let said: Vec<(TurnSource, Option<TurnStatus>, u64)> = rows
        .iter()
        .map(|row| (row.source, row.status, row.usage.input_tokens))
        .collect();
    assert_eq!(said, [
        (TurnSource::Client, Some(TurnStatus::Succeeded), 10),
        (TurnSource::Compaction, Some(TurnStatus::Succeeded), 700),
        (TurnSource::Client, Some(TurnStatus::Succeeded), 20),
        (TurnSource::Client, Some(TurnStatus::Succeeded), 530),
    ]);
    let history = store
        .history_page(session, meka_store::HistoryEdge::Before(None), 100)
        .await
        .expect("the history");
    let compactions: Vec<Option<Uuid>> = history
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, meka_store::HistoryKind::Compaction { .. }))
        .map(|entry| entry.turn_id)
        .collect();
    assert_eq!(compactions, [Some(rows[1].id), Some(rows[3].id)]);
    let record = store
        .session_info(session)
        .await
        .expect("read")
        .expect("the session");
    assert_eq!(
        (record.turn_count, record.usage.input_tokens),
        (4, 1260),
        "the record is its rows"
    );
}

/// A profile named `text-only` on `provider`, reading images or not.
fn text_only_profile(
    provider: Arc<dyn meka_provider::Provider>,
    vision: bool,
) -> meka_provider::ResolvedProfile {
    meka_provider::ResolvedProfile {
        provider,
        profile: "text-only".to_string(),
        context_window: 200_000,
        vision,
        max_output_tokens: None,
    }
}

/// A required MCP server that is down refuses the turn in the engine's admission, ahead of the
/// session's row, the turn's row and every event: only the caller hears of it.
#[tokio::test]
async fn a_turn_refused_for_a_required_mcp_server_writes_no_row_and_says_nothing() {
    let provider = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        text_round("never asked"),
    ]));
    let store = Store::for_test().await;
    let mut bridge = meka_base::config::McpServerConfig::for_test("bridge");
    bridge.required = Some(true);
    let manager = meka_mcp::McpClientManager::prepare(
        &[bridge],
        None,
        None,
        meka_mcp::McpClientContext::new(),
        meka_base::config::DEFAULT_MCP_TOOL_TIMEOUT,
    )
    .await
    .expect("prepare");
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    let agent = crate::testing::build_test_agent_on(
        meka_tools::session::SessionMaterials {
            mcp_manager: Some(Arc::downgrade(&manager)),
            ..meka_tools::session::SessionMaterials::for_test(store.clone())
        },
        meka_provider::ResolvedProfile {
            provider: provider.clone(),
            profile: "test-profile".to_string(),
            context_window: 0,
            vision: true,
            max_output_tokens: None,
        },
        recorder.clone(),
        recorder.clone(),
        meka_tools::ToolRegistry::for_test(Vec::new()),
    );
    let mut messages = Conversation::new();
    let refused = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("hello".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("a required server that is down refuses the turn");
    assert!(
        matches!(&refused, MekaError::McpTurnGated { servers } if servers[0].0 == "bridge"),
        "{refused:?}"
    );
    assert_eq!(
        agent.session_id(),
        None,
        "no session row was written for it"
    );
    assert!(
        recorder.events().is_empty(),
        "nothing was announced: {:?}",
        recorder.events()
    );
    assert!(provider.streams().is_empty(), "nothing was asked");
    assert!(messages.is_empty());
}

/// A profile that reads no image refuses a turn over a history holding one in the engine's
/// admission: the session's turns and events are as they were before it was asked.
#[tokio::test]
async fn a_turn_refused_for_the_images_its_history_holds_writes_no_row_and_says_nothing() {
    let (agent, provider, store, session_id, recorder) =
        agent_with_session(vec![text_round("seen")]).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                .expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("a profile that reads images runs the turn");
    agent.set_provider(text_only_profile(provider.clone(), false));
    let turns_before = store
        .turn_store()
        .load_turns_for_test(session_id)
        .await
        .expect("turns")
        .len();
    let events_before = recorder.events().len();

    let refused = agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("and now?".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("a profile without vision is refused the history's image");
    assert!(
        matches!(&refused, MekaError::Config(message) if message.contains("does not read images")),
        "{refused}"
    );
    assert_eq!(
        store
            .turn_store()
            .load_turns_for_test(session_id)
            .await
            .expect("turns")
            .len(),
        turns_before,
        "no row for the refused turn"
    );
    assert_eq!(
        recorder.events().len(),
        events_before,
        "nothing was announced: {:?}",
        &recorder.events()[events_before..]
    );
    assert_eq!(provider.streams().len(), 1, "nothing was asked");
}

/// The prompt's own image, on a profile that reads none, is refused by the engine's admission as
/// every host's door refuses it, naming the profile, before the session's row or anything else is
/// written, and the admission asked on its own answers the same.
#[tokio::test]
async fn a_prompt_carrying_an_image_on_a_profile_that_reads_none_is_refused_before_anything_is_written()
 {
    let provider = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        text_round("never asked"),
    ]));
    let (mut agent, _store) =
        agent_for_test(Arc::clone(&provider) as Arc<dyn meka_provider::Provider>).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    agent.set_provider(text_only_profile(provider.clone(), false));
    let refused_as = |refused: &MekaError| matches!(refused, MekaError::ProfileReadsNoImages { profile } if profile == "text-only");

    let input = crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
        .expect("a prompt");
    let asked = agent
        .admit_turn(&Conversation::new(), &input, &CancellationToken::new())
        .await
        .expect_err("the admission refuses the prompt's own image");
    assert!(refused_as(&asked), "{asked}");
    let mut messages = Conversation::new();
    let refused = agent
        .run_turn(&mut messages, input, crate::TurnCancellation::new())
        .await
        .expect_err("the turn is refused the prompt's own image");
    assert!(refused_as(&refused), "{refused}");
    assert_eq!(
        agent.session_id(),
        None,
        "no session row was written for it"
    );
    assert!(
        recorder.events().is_empty(),
        "nothing was announced: {:?}",
        recorder.events()
    );
    assert!(provider.streams().is_empty(), "nothing was asked");
    assert!(messages.is_empty());
}

/// An image block among the parts a prompt was sent as is an image the opening carries like an
/// attached one, and the admission counts it: a profile that reads none refuses it before anything
/// is written.
#[tokio::test]
async fn an_image_sent_among_a_prompts_parts_is_refused_on_a_profile_that_reads_none() {
    let provider = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        text_round("never asked"),
    ]));
    let (mut agent, _store) =
        agent_for_test(Arc::clone(&provider) as Arc<dyn meka_provider::Provider>).await;
    let recorder = Arc::new(meka_base::ports::testing::Recorder::new());
    agent.cells.record_for_test(&recorder);
    agent.set_provider(text_only_profile(provider.clone(), false));
    let input = crate::TurnInput::sent(
        vec![
            ContentBlock::Text {
                text: "look at this".to_string(),
                provider_fields: None,
            },
            ContentBlock::Image {
                source: image_source(),
            },
        ],
        Vec::new(),
    )
    .expect("a prompt");

    let refused = agent
        .run_turn(
            &mut Conversation::new(),
            input,
            crate::TurnCancellation::new(),
        )
        .await
        .expect_err("the image among the parts is refused");
    assert!(
        matches!(&refused, MekaError::ProfileReadsNoImages { profile } if profile == "text-only"),
        "{refused}"
    );
    assert_eq!(
        agent.session_id(),
        None,
        "no session row was written for it"
    );
    assert!(recorder.events().is_empty(), "{:?}", recorder.events());
    assert!(provider.streams().is_empty(), "nothing was asked");
}

/// Events that stop a turn the moment the event a test waits for is told.
struct StopsAt {
    awaited: fn(&EngineEvent) -> bool,
    cancellation: crate::TurnCancellation,
    /// Every event told, the awaited one among them.
    told: meka_base::ports::testing::Recorder,
}

#[async_trait::async_trait]
impl meka_base::ports::Events for StopsAt {
    async fn emit(&self, event: EngineEvent) {
        let awaited = (self.awaited)(&event);
        self.told.emit(event).await;
        if awaited {
            self.cancellation.cancel(CancelReason::Client);
        }
    }

    fn may_retry_silently(&self) -> bool {
        true
    }
}

/// A turn stopped while its accepted request's reply held nothing the context keeps leaves the
/// next turn's own attachment within reach of a rejection, whether the stopped turn's prompt
/// was kept or taken back: the attachment is degraded and the turn goes on.
#[tokio::test]
async fn a_rejection_after_a_prompt_withdrawn_past_an_accepted_request_is_still_degraded() {
    for retention in [PromptRetention::Keep, PromptRetention::Withdraw] {
        let gate = CancellationToken::new();
        let (mut agent, _provider, _store, _session_id, _recorder) = agent_with_session(vec![
            vec![
                MockEvent::ThinkingDelta {
                    text: "pondering".to_string(),
                },
                MockEvent::Hold { gate: gate.clone() },
            ],
            vec![MockEvent::FailInvalidRequest {
                message: REJECTION.to_string(),
            }],
            text_round("without the image"),
        ])
        .await;
        let cancellation = crate::TurnCancellation::new();
        agent.cells.events = Arc::new(StopsAt {
            awaited: |event| matches!(event, EngineEvent::ThinkingDelta(_)),
            cancellation: cancellation.clone(),
            told: meka_base::ports::testing::Recorder::new(),
        });
        let mut messages = Conversation::new();
        let stopped = agent
            .run_turn(
                &mut messages,
                crate::TurnInput::from_parts("go".to_string(), Vec::new())
                    .expect("a prompt")
                    .retaining(retention),
                cancellation,
            )
            .await;
        assert!(
            matches!(stopped, Err(MekaError::Interrupted)),
            "{stopped:?}"
        );
        assert_eq!(
            messages.len(),
            usize::from(retention == PromptRetention::Keep),
            "precondition: the stopped turn's prompt is kept or taken back, and its reply left \
             out: {messages:?}"
        );
        let outcome = agent
            .run_turn(
                &mut messages,
                crate::TurnInput::from_parts("look at this".to_string(), vec![image_source()])
                    .expect("a prompt"),
                crate::TurnCancellation::new(),
            )
            .await;
        assert!(
            outcome.is_ok(),
            "after a stopped turn whose prompt was {retention}, the next turn's rejected image \
             is degraded and the turn goes on: {outcome:?}"
        );
    }
}

/// The whole case on a profile that calls deferred tools indirectly: the model loads a tool and
/// calls it through `tool_call`, and every request of the turn carries the same array, with the
/// three discovery tools the registry holds and never the loaded tool. The load answers with the
/// schema as text and promises none in a request, the context block says what calls the tool,
/// and the call, of a tool loaded, runs with no advisory. On a profile that appends, the same
/// load puts the tool in the array and `tool_call` is nowhere.
#[tokio::test]
async fn an_indirect_profile_loads_and_calls_a_deferred_tool_with_the_array_as_it_was() {
    use meka_provider::DeferredToolDelivery;

    async fn turn_on(delivery: DeferredToolDelivery) -> Vec<meka_provider::mock::StreamRequest> {
        let provider = Arc::new(
            MockProvider::from_rounds(vec![
                tool_round(vec![call(
                    "call-load",
                    "tool_load",
                    serde_json::json!({"name": "mcp__bridge__send_file"}),
                )]),
                tool_round(vec![call(
                    "call-send",
                    "tool_call",
                    serde_json::json!({
                        "name": "mcp__bridge__send_file",
                        "arguments": {"path": "/tmp/a.png"},
                    }),
                )]),
                text_round("done"),
            ])
            .delivering(delivery),
        );
        let registry = send_file_registry();
        registry.register_call_tool_for_test();
        registry.publish_profile_for_test(&binding_on(Arc::clone(&provider) as Arc<dyn Provider>));
        let (agent, _store) =
            agent_with_registry_for_test(Arc::clone(&provider) as Arc<dyn Provider>, registry)
                .await;
        let mut messages = Conversation::new();
        agent
            .run_turn(
                &mut messages,
                crate::TurnInput::from_parts("send it".to_string(), Vec::new()).expect("a prompt"),
                crate::TurnCancellation::new(),
            )
            .await
            .expect("the turn runs");
        provider.streams()
    }
    let names = |request: &meka_provider::mock::StreamRequest| -> Vec<String> {
        request.tools.iter().map(|tool| tool.name.clone()).collect()
    };
    let said = |request: &meka_provider::mock::StreamRequest| -> String {
        request
            .messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(ContentBlock::tool_result_text_content(content))
                }
                other => other.model_text().map(|text| text.into_owned()),
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let indirect = turn_on(DeferredToolDelivery::Indirect).await;
    let [opening, after_the_load, after_the_call] = indirect.as_slice() else {
        panic!("three requests: {}", indirect.len());
    };
    assert_eq!(names(opening), [
        "context_replace",
        "tool_load",
        "tool_call"
    ]);
    assert_eq!(names(after_the_load), names(opening));
    assert_eq!(names(after_the_call), names(opening));
    let context = said(opening);
    assert!(context.contains("- **tool_call**"), "{context}");
    assert!(
        context.contains("then call it through `tool_call`"),
        "{context}"
    );
    // The load's own answer, apart from the context block, which names `tool_call` on every
    // request.
    let loaded = after_the_load
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } if tool_use_id == "call-load" => {
                Some(ContentBlock::tool_result_text_content(content))
            }
            _ => None,
        })
        .expect("the load's result");
    assert!(
        loaded.contains("## Schema") && loaded.contains("\"as_photo\""),
        "{loaded}"
    );
    assert!(
        !loaded.contains("next model request") && !loaded.contains("tool_call"),
        "the schema stays text, and how the tool is called is the discovery text's to say: \
         {loaded}"
    );
    let called = said(after_the_call);
    assert!(called.contains("Sent (message id 1)"), "{called}");

    let appended = turn_on(DeferredToolDelivery::Appended).await;
    assert_eq!(names(&appended[0]), ["context_replace", "tool_load"]);
    assert_eq!(names(&appended[1]), [
        "context_replace",
        "tool_load",
        "mcp__bridge__send_file"
    ]);
    assert!(!said(&appended[0]).contains("tool_call"));
}

/// A deferred tool whose schema alone runs past the bound a tool result keeps inline.
struct WideSchema;

#[async_trait::async_trait]
impl meka_tools::Tool for WideSchema {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "mcp__bridge__wide".to_string(),
            description: "Takes one wide argument.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "wide": {
                        "type": "string",
                        "description": "w".repeat(meka_base::conversation::MAX_INLINE_RESULT_BYTES),
                    },
                    "last_property": {"type": "string"},
                },
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        Ok(meka_tools::ToolOutput::text("ran wide".to_string(), false))
    }
}

/// Where the text a load answers with is the schema, that text stays whole in the conversation
/// however large it is and whatever entry the call named: a preview or a note of where it went
/// would show the model no schema, and the tool would count as loaded all the same. The call
/// through `tool_call` that follows runs, on a schema the model was shown to its end.
#[tokio::test]
async fn a_load_s_schema_stays_whole_in_the_conversation_where_no_request_declares_the_tool() {
    let provider = Arc::new(
        MockProvider::from_rounds(vec![
            tool_round(vec![call(
                "call-load",
                "tool_load",
                serde_json::json!({"name": "mcp__bridge__wide", "scratchpad": "schemas"}),
            )]),
            tool_round(vec![call(
                "call-wide",
                "tool_call",
                serde_json::json!({"name": "mcp__bridge__wide", "arguments": {}}),
            )]),
            text_round("done"),
        ])
        .delivering(meka_provider::DeferredToolDelivery::Indirect),
    );
    let registry = meka_tools::ToolRegistry::for_test(vec![Arc::new(WideSchema)]);
    registry.register_load_tool_for_test();
    registry.register_call_tool_for_test();
    registry.mark_deferred_for_test("mcp__bridge__wide");
    registry.publish_profile_for_test(&binding_on(Arc::clone(&provider) as Arc<dyn Provider>));
    let (agent, _store) =
        agent_with_registry_for_test(Arc::clone(&provider) as Arc<dyn Provider>, registry).await;
    let mut messages = Conversation::new();
    agent
        .run_turn(
            &mut messages,
            crate::TurnInput::from_parts("use it".to_string(), Vec::new()).expect("a prompt"),
            crate::TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");

    let result_of = |id: &str| {
        messages
            .as_slice()
            .iter()
            .flat_map(|message| message.content.iter())
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } if tool_use_id == id => Some((content.clone(), *is_error)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the result of {id}"))
    };
    let (load, failed) = result_of("call-load");
    assert!(!failed, "{load:?}");
    assert!(
        load.iter().all(|item| !matches!(
            item,
            meka_base::conversation::ToolResultContent::LargeOutput { .. }
        )),
        "no preview stands in for the schema"
    );
    let shown = ContentBlock::tool_result_text_content(&load);
    assert!(
        shown.len() > meka_base::conversation::MAX_INLINE_RESULT_BYTES
            && shown.contains("\"last_property\""),
        "the schema is shown to its end: {} bytes",
        shown.len()
    );
    let (call, failed) = result_of("call-wide");
    assert!(
        !failed && ContentBlock::tool_result_text_content(&call).contains("ran wide"),
        "{call:?}"
    );
}
