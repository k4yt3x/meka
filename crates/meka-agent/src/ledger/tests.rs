//! The ledger, and the settle of a turn whose task died. Each dead turn is killed at an event the
//! test controls (the scripted provider was asked, a reply began to stream, a tool was reached),
//! never after a wait, and is then settled from its ledger alone.

use std::sync::Arc;

use meka_base::{
    conversation::{ContentBlock, Conversation, Event, InboxClass, Message, PromptRetention},
    error::{MekaError, Result},
    inbox::InboxState,
    permission::Permission,
    ports::{EngineEvent, Events, testing::Recorder},
    turn::{CancelReason, TurnEnding, TurnSource, TurnStatus},
};
use meka_provider::{
    Provider, ToolDefinition,
    mock::{MockEvent, MockProvider, text_round},
};
use meka_store::{RecordedEvent, Store, TurnSweep, inbox::NewInboxItem};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::TurnLedger;
use crate::{
    Agent, Journal, NewSessionRow, StoreJournal, TurnCancellation, TurnInput, TurnOutcome,
    testing::{agent_that_compacts_for_test, agent_with_session, call, tool_round},
};

/// Events that record what they are told and signal once the event a test waits for comes.
struct Signaling {
    recorded: Recorder,
    awaited: fn(&EngineEvent) -> bool,
    arrived: Arc<Notify>,
}

impl Signaling {
    fn on(awaited: fn(&EngineEvent) -> bool) -> Arc<Self> {
        Arc::new(Self {
            recorded: Recorder::new(),
            awaited,
            arrived: Arc::new(Notify::new()),
        })
    }
}

#[async_trait::async_trait]
impl Events for Signaling {
    async fn emit(&self, event: EngineEvent) {
        let awaited = (self.awaited)(&event);
        self.recorded.emit(event).await;
        if awaited {
            self.arrived.notify_one();
        }
    }

    fn may_retry_silently(&self) -> bool {
        true
    }
}

/// Events that, told a turn started, look in the store for the turn's row.
struct LooksForTheRow {
    store: Store,
    session_id: Uuid,
    found: std::sync::Mutex<Option<Option<meka_base::turn::TurnRecord>>>,
}

#[async_trait::async_trait]
impl Events for LooksForTheRow {
    async fn emit(&self, event: EngineEvent) {
        if let EngineEvent::TurnStarted { turn_id } = event {
            let row = self
                .store
                .turn_store()
                .get_turn(self.session_id, turn_id)
                .await
                .expect("the turns table reads");
            *meka_base::sync::lock(&self.found) = Some(row);
        }
    }

    fn may_retry_silently(&self) -> bool {
        true
    }
}

/// The scripted provider, saying each time it is asked: the request has reached it.
struct Announcing {
    inner: Arc<MockProvider>,
    asked: Arc<Notify>,
}

#[async_trait::async_trait]
impl Provider for Announcing {
    async fn complete(
        &self,
        request: meka_provider::CompletionRequest<'_>,
        cancellation: CancellationToken,
    ) -> Result<meka_provider::Completion> {
        self.asked.notify_one();
        self.inner.complete(request, cancellation).await
    }

    async fn stream(
        &self,
        request: meka_provider::CompletionRequest<'_>,
        event_sender: tokio::sync::mpsc::Sender<meka_provider::StreamEvent>,
        cancellation: CancellationToken,
    ) -> Result<()> {
        self.asked.notify_one();
        self.inner.stream(request, event_sender, cancellation).await
    }
}

fn definition(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.to_string(),
        description: "test".to_string(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        ..Default::default()
    }
}

/// A tool that answers at once.
struct Quick;

#[async_trait::async_trait]
impl meka_tools::Tool for Quick {
    fn definition(&self) -> ToolDefinition {
        definition("quick")
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        Ok(meka_tools::ToolOutput::text("done".to_string(), false))
    }
}

/// A tool that says it was reached and never returns: the call a task dies in.
struct Unending(Arc<Notify>);

#[async_trait::async_trait]
impl meka_tools::Tool for Unending {
    fn definition(&self) -> ToolDefinition {
        definition("unending")
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.0.notify_one();
        std::future::pending().await
    }
}

/// What the task a turn died with is recorded as.
fn died() -> MekaError {
    MekaError::Internal("the turn's task was aborted".to_string())
}

/// A round that streams the beginning of a reply and then holds the rest until `gate`, which no
/// test fires: the request is in flight for as long as the task lives.
fn held_reply(gate: &CancellationToken) -> Vec<MockEvent> {
    vec![
        MockEvent::Text {
            text: "partial".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
    ]
}

fn began_the_reply(event: &EngineEvent) -> bool {
    matches!(event, EngineEvent::AssistantTextDelta(text) if text == "partial")
}

fn prompt(words: &str) -> TurnInput {
    TurnInput::from_parts(words.to_string(), Vec::new()).expect("a prompt")
}

/// Run `input` on `conversation` in a task of its own, as a session runs a turn.
fn spawn_turn(
    agent: &Arc<Agent>,
    conversation: Conversation,
    input: TurnInput,
) -> tokio::task::JoinHandle<Result<TurnOutcome>> {
    let agent = Arc::clone(agent);
    tokio::spawn(async move {
        let mut conversation = conversation;
        agent
            .run_turn(&mut conversation, input, TurnCancellation::new())
            .await
    })
}

/// Kill the turn's task, as a session aborts one or a panic ends one.
async fn kill(turn: tokio::task::JoinHandle<Result<TurnOutcome>>) {
    turn.abort();
    let ended = turn.await;
    assert!(
        ended
            .as_ref()
            .is_err_and(tokio::task::JoinError::is_cancelled),
        "the task was killed, not finished: {ended:?}"
    );
}

/// The conversation read again from the store, with the markers reset, as the doc comment of
/// [`Agent::settle_dead_turn`] says its caller does.
async fn read_again(agent: &Agent, session_id: Uuid) -> Conversation {
    let conversation = agent
        .load_conversation(session_id)
        .await
        .expect("the conversation");
    agent.reset_conversation_markers(&conversation).await;
    conversation
}

/// A finished task's outcome, read for a turn to carry, as a session reads the outcomes ready.
async fn claimed_outcome(store: &Store, session_id: Uuid) -> Vec<meka_base::task::BackgroundTask> {
    let task = meka_base::task::BackgroundTask {
        id: Uuid::new_v4().to_string(),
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

async fn undelivered(store: &Store, session_id: Uuid) -> usize {
    store
        .background_store()
        .list_undelivered_background_tasks(session_id)
        .await
        .expect("tasks")
        .len()
}

/// The turn's row is on record by the time the turn is announced, with the source and the level
/// the ledger holds for it.
#[tokio::test]
async fn a_turn_is_announced_only_once_its_row_is_written() {
    let (mut agent, _provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("answered")]).await;
    let looks = Arc::new(LooksForTheRow {
        store: store.clone(),
        session_id,
        found: std::sync::Mutex::new(None),
    });
    agent.cells.events = looks.clone();
    let ledger = TurnLedger::default();
    agent
        .run_turn(
            &mut Conversation::new(),
            prompt("hello").ledger(ledger.clone()),
            TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let found = meka_base::sync::lock(&looks.found).clone();
    let row = found
        .expect("the turn was announced")
        .expect("its row was on record when it was");
    assert_eq!(
        (row.source, row.permission),
        (TurnSource::Client, Permission::Read)
    );
    assert_eq!(row.ended_at, None, "open while the turn runs");
    assert_eq!(
        ledger.opening(),
        Some((TurnSource::Client, Permission::Read))
    );
}

/// A turn whose opening finds everything it was handed taken back is announced and on record, so
/// its row is closed from its ledger as a turn somebody stopped, the ending is the ledger's, and
/// it says no more than it ever did: its start, and nothing of its end, which its driver closes.
#[tokio::test]
async fn an_opening_left_with_nothing_closes_its_row_from_the_ledger_and_says_no_more() {
    let (agent, provider, store, session_id, recorder) =
        agent_with_session(vec![text_round("never asked")]).await;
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
    let ledger = TurnLedger::default();
    let error = agent
        .run_turn(
            &mut Conversation::new(),
            TurnInput::inbox(handed_in)
                .expect("items")
                .ledger(ledger.clone()),
            TurnCancellation::new(),
        )
        .await
        .expect_err("there is nothing to open on");
    assert!(matches!(error, MekaError::EmptyPrompt), "{error:?}");
    assert!(provider.streams().is_empty());

    let events = recorder.events();
    assert!(
        matches!(events.as_slice(), [EngineEvent::TurnStarted { .. }]),
        "its start and nothing more: {events:?}"
    );
    let rows = store
        .turn_store()
        .load_turns_for_test(session_id)
        .await
        .expect("turns");
    let [row] = rows.as_slice() else {
        panic!("one row: {rows:?}");
    };
    assert!(row.ended_at.is_some(), "closed: {row:?}");
    assert_eq!(
        (row.status, row.reason, row.error.is_some()),
        (
            Some(TurnStatus::Canceled),
            Some(CancelReason::Client),
            false
        )
    );
    let ending = ledger.ending().expect("the ledger has the ending");
    assert_eq!(
        (ending.status, ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::Client))
    );
    assert_eq!(
        store
            .load_session_stats(session_id)
            .await
            .expect("the counters")
            .input_tokens,
        0,
        "nothing was spent"
    );
}

/// A turn whose task dies while a request is in flight, after a round that finished, is closed as
/// failed with what that round spent; its kept prompt stays, and the conversation read again from
/// the store is one the next turn runs on.
#[tokio::test]
async fn a_turn_whose_task_dies_mid_request_is_closed_as_failed_with_what_its_finished_rounds_spent()
 {
    let gate = CancellationToken::new();
    let mut finished = vec![MockEvent::Usage { input_tokens: 120 }];
    finished.extend(tool_round(vec![call(
        "call-1",
        "quick",
        serde_json::json!({}),
    )]));
    let (mut agent, provider, store, session_id, _recorder) = agent_with_session(vec![
        finished,
        held_reply(&gate),
        text_round("on the conversation read again"),
    ])
    .await;
    agent
        .tool_registry
        .register_for_test(Arc::new(Quick))
        .expect("register");
    let signaling = Signaling::on(began_the_reply);
    agent.cells.events = signaling.clone();
    let agent = Arc::new(agent);
    let ledger = TurnLedger::default();
    let turn = spawn_turn(
        &agent,
        Conversation::new(),
        prompt("run it").ledger(ledger.clone()),
    );
    signaling.arrived.notified().await;
    kill(turn).await;

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert_eq!(settled.ending.status, TurnStatus::Failed);
    assert_eq!(
        settled.ending.usage.input_tokens, 120,
        "what the finished round spent"
    );
    assert!(!settled.prompt_withdrawn, "a kept prompt stays");
    let row = store
        .turn_store()
        .get_turn(session_id, settled.turn_id)
        .await
        .expect("read")
        .expect("the row");
    assert_eq!(
        (row.status, row.usage.input_tokens),
        (Some(TurnStatus::Failed), 120)
    );
    assert!(row.ended_at.is_some());

    let mut conversation = read_again(&agent, session_id).await;
    assert_eq!(
        conversation.len(),
        3,
        "the prompt and the round that finished, and nothing of the request that did not"
    );
    agent
        .run_turn(&mut conversation, prompt("go on"), TurnCancellation::new())
        .await
        .expect("the next turn runs on the conversation read again");
    let request = provider.streams().last().expect("asked").messages.clone();
    assert_eq!(request.len(), 4, "{request:?}");
}

/// A turn whose task was ended for not heeding a stop is closed as stopped for that stop, with what
/// its finished rounds spent: how its task ended is no part of why the turn did.
#[tokio::test]
async fn a_dead_turn_given_up_on_after_a_stop_is_closed_as_stopped_for_it() {
    let gate = CancellationToken::new();
    let mut finished = vec![MockEvent::Usage { input_tokens: 120 }];
    finished.extend(tool_round(vec![call(
        "call-1",
        "quick",
        serde_json::json!({}),
    )]));
    let (mut agent, _provider, store, session_id, _recorder) =
        agent_with_session(vec![finished, held_reply(&gate)]).await;
    agent
        .tool_registry
        .register_for_test(Arc::new(Quick))
        .expect("register");
    let signaling = Signaling::on(began_the_reply);
    agent.cells.events = signaling.clone();
    let agent = Arc::new(agent);
    let ledger = TurnLedger::default();
    let turn = spawn_turn(
        &agent,
        Conversation::new(),
        prompt("run it").ledger(ledger.clone()),
    );
    signaling.arrived.notified().await;
    kill(turn).await;

    let settled = agent
        .settle_dead_turn(&ledger, &died(), Some(CancelReason::ServerShutdown))
        .await
        .expect("an announced turn is settled");
    assert_eq!(
        (settled.ending.status, settled.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::ServerShutdown))
    );
    assert_eq!(
        settled.ending.usage.input_tokens, 120,
        "what the finished round spent"
    );
    let row = store
        .turn_store()
        .get_turn(session_id, settled.turn_id)
        .await
        .expect("read")
        .expect("the row");
    assert_eq!(
        (row.status, row.reason, row.usage.input_tokens),
        (
            Some(TurnStatus::Canceled),
            Some(CancelReason::ServerShutdown),
            120
        )
    );
    assert!(row.ended_at.is_some());
}

/// The item a steer brought, handed in for an inbox turn, its prompt withdrawn if the turn
/// produces nothing, as the inbox driver opens one.
async fn an_inbox_turn(store: &Store, session_id: Uuid, ledger: &TurnLedger) -> (TurnInput, Uuid) {
    an_inbox_turn_saying(store, session_id, ledger, "check the build").await
}

/// [`an_inbox_turn`] on a steer saying `body`.
async fn an_inbox_turn_saying(
    store: &Store,
    session_id: Uuid,
    ledger: &TurnLedger,
    body: &str,
) -> (TurnInput, Uuid) {
    let inbox = store.inbox_store();
    let item = inbox
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Steer,
                Some("test".to_string()),
                body,
            )
            .expect("item"),
        )
        .await
        .expect("enqueue")
        .id;
    let handed_in = inbox
        .take_pending(session_id, &[], chrono::Utc::now())
        .await
        .expect("pending");
    let input = TurnInput::inbox(handed_in)
        .expect("items")
        .retaining(PromptRetention::Withdraw)
        .ledger(ledger.clone());
    (input, item)
}

/// Whether the log as stored ends on a withdrawal, the repair that takes the prompt back.
async fn ends_on_a_withdrawal(store: &Store, session_id: Uuid) -> bool {
    let events = store.load_events(session_id).await.expect("events");
    matches!(
        events.last(),
        Some(Event::Repair { replaced_count: 1, messages }) if messages.is_empty()
    )
}

/// A turn whose task dies inside a tool call has saved nothing after its prompt: the round is
/// saved whole with its results or not at all. But the request that made the call was accepted,
/// which stamped the prompt's item delivered, and taking the prompt back would take the item out
/// of the log with no way to offer it again. So the prompt stays, its item in it, and the row is
/// closed with what that request spent.
#[tokio::test]
async fn a_turn_whose_task_dies_mid_tool_round_keeps_the_prompt_its_accepted_request_delivered() {
    let mut calling = vec![MockEvent::Usage { input_tokens: 80 }];
    calling.extend(tool_round(vec![call(
        "call-1",
        "unending",
        serde_json::json!({}),
    )]));
    let (agent, provider, store, session_id, _recorder) =
        agent_with_session(vec![calling, text_round("on the conversation read again")]).await;
    let reached = Arc::new(Notify::new());
    agent
        .tool_registry
        .register_for_test(Arc::new(Unending(Arc::clone(&reached))))
        .expect("register");
    let agent = Arc::new(agent);
    let ledger = TurnLedger::default();
    let (input, item) = an_inbox_turn(&store, session_id, &ledger).await;
    let turn = spawn_turn(&agent, Conversation::new(), input);
    reached.notified().await;
    kill(turn).await;

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert_eq!(settled.ending.status, TurnStatus::Failed);
    assert_eq!(
        settled.ending.usage.input_tokens, 80,
        "what the request that finished spent"
    );
    assert!(!settled.prompt_withdrawn, "nothing is taken back");
    assert!(!ledger.took_its_prompt_back());
    assert!(!ends_on_a_withdrawal(&store, session_id).await);
    assert_eq!(
        store
            .inbox_store()
            .get(item)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Delivered,
        "the accepted request delivered the item"
    );

    let mut conversation = read_again(&agent, session_id).await;
    let messages = conversation.as_slice();
    assert!(
        matches!(messages, [only] if serde_json::to_string(only)
            .expect("json")
            .contains("check the build")),
        "the prompt stays, its item in it, and no call is left without its result: {messages:?}"
    );
    agent
        .run_turn(&mut conversation, prompt("go on"), TurnCancellation::new())
        .await
        .expect("the next turn runs on the conversation read again");
    let request = provider.streams().last().expect("asked").messages.clone();
    assert!(
        request
            .iter()
            .flat_map(|message| &message.content)
            .all(|block| !matches!(block, ContentBlock::ToolUse { .. })),
        "{request:?}"
    );
}

/// A turn whose task dies before the provider answered its first request takes back a prompt
/// its caller produces again, and offers again the item it carried, which no accepted request
/// has read.
#[tokio::test]
async fn a_turn_whose_task_dies_before_its_request_is_answered_offers_its_items_again() {
    let gate = CancellationToken::new();
    let (mut agent, _provider, store, session_id, _recorder) = agent_with_session(vec![
        held_reply(&gate),
        text_round("on the conversation read again"),
    ])
    .await;
    let signaling = Signaling::on(began_the_reply);
    agent.cells.events = signaling.clone();
    let agent = Arc::new(agent);
    let ledger = TurnLedger::default();
    let (input, item) = an_inbox_turn(&store, session_id, &ledger).await;
    let turn = spawn_turn(&agent, Conversation::new(), input);
    signaling.arrived.notified().await;
    kill(turn).await;

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert_eq!(settled.ending.status, TurnStatus::Failed);
    assert!(settled.prompt_withdrawn && ledger.took_its_prompt_back());
    assert!(ends_on_a_withdrawal(&store, session_id).await);
    assert_eq!(
        store
            .inbox_store()
            .get(item)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Pending,
        "the item is offered again"
    );

    let mut conversation = read_again(&agent, session_id).await;
    assert!(conversation.is_empty(), "{:?}", conversation.as_slice());
    agent
        .run_turn(&mut conversation, prompt("go on"), TurnCancellation::new())
        .await
        .expect("the next turn runs on the conversation read again");
}

/// A turn whose task dies before its prompt reached the disk has the stop rule save it, and when
/// the store refuses that too, the outcome the prompt carried is offered again rather than lost
/// with the task.
#[tokio::test]
async fn a_turn_whose_task_dies_with_its_prompt_unsaved_puts_back_the_outcomes_riding_it() {
    let gate = CancellationToken::new();
    let (mut agent, _provider, store, session_id, _recorder) = agent_with_session(vec![
        held_reply(&gate),
        text_round("on the conversation read again"),
    ])
    .await;
    let signaling = Signaling::on(began_the_reply);
    agent.cells.events = signaling.clone();
    let agent = Arc::new(agent);
    let claimed = claimed_outcome(&store, session_id).await;
    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_the_prompt BEFORE INSERT ON messages \
                 WHEN NEW.content LIKE '%unsavable prompt%' \
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .await;
    let ledger = TurnLedger::default();
    let turn = spawn_turn(
        &agent,
        Conversation::new(),
        prompt("unsavable prompt")
            .riding(claimed)
            .ledger(ledger.clone()),
    );
    signaling.arrived.notified().await;
    kill(turn).await;
    assert_eq!(ledger.claimed().len(), 1, "precondition: held by the turn");

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert_eq!(settled.ending.status, TurnStatus::Failed);
    assert!(ledger.claimed().is_empty(), "the turn holds it no longer");
    assert_eq!(
        undelivered(&store, session_id).await,
        1,
        "the outcome is offered again"
    );

    let mut conversation = read_again(&agent, session_id).await;
    assert!(conversation.is_empty(), "the prompt never reached the disk");
    agent
        .run_turn(&mut conversation, prompt("go on"), TurnCancellation::new())
        .await
        .expect("the next turn runs on the conversation read again");
}

/// A turn whose task dies on its way in, in the compaction ahead of its opening, holds the
/// outcomes it was to carry in no message: they are offered again, and its row, on record since it
/// was announced, is closed as failed.
#[tokio::test]
async fn a_turn_whose_task_dies_on_its_way_in_puts_back_the_outcomes_it_was_to_carry() {
    let gate = CancellationToken::new();
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("the first answer"),
        vec![MockEvent::Hold { gate: gate.clone() }],
        text_round("on the conversation read again"),
    ]));
    let (agent, store) =
        agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    let mut first = Conversation::new();
    agent
        .run_turn(
            &mut first,
            prompt("the first question"),
            TurnCancellation::new(),
        )
        .await
        .expect("the first turn runs");
    let session_id = agent.session_id().expect("a session");
    let asked = Arc::new(Notify::new());
    agent.set_provider(meka_provider::ResolvedProfile {
        provider: Arc::new(Announcing {
            inner: Arc::clone(&provider),
            asked: Arc::clone(&asked),
        }),
        profile: "test-profile".to_string(),
        context_window: 200_000,
        vision: true,
        max_output_tokens: None,
    });
    // Past the ceiling, so the next turn compacts on its way in.
    agent.cells().record_context_tokens(190_000);
    let agent = Arc::new(agent);
    let claimed = claimed_outcome(&store, session_id).await;
    let ledger = TurnLedger::default();
    let turn = spawn_turn(
        &agent,
        first,
        prompt("the second question")
            .riding(claimed)
            .ledger(ledger.clone()),
    );
    asked.notified().await;
    kill(turn).await;
    assert_eq!(
        provider.completions().len(),
        1,
        "precondition: the summarizer was asked"
    );

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert_eq!(settled.ending.status, TurnStatus::Failed);
    let row = store
        .turn_store()
        .get_turn(session_id, settled.turn_id)
        .await
        .expect("read")
        .expect("the row");
    assert_eq!(row.status, Some(TurnStatus::Failed));
    assert_eq!(
        undelivered(&store, session_id).await,
        1,
        "the outcome is offered again"
    );

    let mut conversation = read_again(&agent, session_id).await;
    assert_eq!(
        conversation.len(),
        2,
        "the first turn, and nothing of the second"
    );
    agent
        .run_turn(&mut conversation, prompt("go on"), TurnCancellation::new())
        .await
        .expect("the next turn runs on the conversation read again");
}

/// A turn the engine saw to its own end has nothing left to settle: settling it as dead answers
/// nothing and writes nothing.
#[tokio::test]
async fn settling_a_dead_turn_the_engine_saw_to_its_end_answers_nothing_and_writes_nothing() {
    let (agent, _provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("answered")]).await;
    let ledger = TurnLedger::default();
    agent
        .run_turn(
            &mut Conversation::new(),
            prompt("hello").ledger(ledger.clone()),
            TurnCancellation::new(),
        )
        .await
        .expect("the turn runs");
    let events = store.load_events(session_id).await.expect("events").len();
    let turns = format!(
        "{:?}",
        store
            .turn_store()
            .load_turns_for_test(session_id)
            .await
            .expect("turns")
    );
    let stats = store
        .load_session_stats(session_id)
        .await
        .expect("the counters");

    assert!(
        agent
            .settle_dead_turn(&ledger, &died(), None)
            .await
            .is_none()
    );
    assert_eq!(
        store.load_events(session_id).await.expect("events").len(),
        events
    );
    assert_eq!(
        format!(
            "{:?}",
            store
                .turn_store()
                .load_turns_for_test(session_id)
                .await
                .expect("turns")
        ),
        turns
    );
    assert_eq!(
        format!(
            "{:?}",
            store
                .load_session_stats(session_id)
                .await
                .expect("the counters")
        ),
        format!("{stats:?}")
    );
}

fn streamed_words(event: &EngineEvent) -> bool {
    matches!(event, EngineEvent::AssistantTextDelta(_))
}

/// A reply an inbox interrupt cut after words had streamed is kept, and the items the interrupt
/// brought follow it as a message of their own, which opens a turn as a prompt does. A turn whose
/// task then dies in the request after has nothing taken back: the message at the end of the log
/// is not its prompt, and the items it carries are stamped in the log for the next accepted
/// request to deliver.
#[tokio::test]
async fn a_turn_whose_task_dies_after_an_interrupt_appended_its_items_takes_nothing_back() {
    let gate = CancellationToken::new();
    let (mut agent, _provider, store, session_id, _recorder) = agent_with_session(vec![
        vec![
            MockEvent::Text {
                text: "the words so far".to_string(),
            },
            MockEvent::Hold { gate: gate.clone() },
        ],
        vec![
            MockEvent::Text {
                text: "after the interrupt".to_string(),
            },
            MockEvent::Hold { gate: gate.clone() },
        ],
        text_round("on the conversation read again"),
    ])
    .await;
    let signaling = Signaling::on(streamed_words);
    agent.cells.events = signaling.clone();
    let agent = Arc::new(agent);
    let ledger = TurnLedger::default();
    let (input, _item) = an_inbox_turn(&store, session_id, &ledger).await;
    let turn = spawn_turn(&agent, Conversation::new(), input);
    signaling.arrived.notified().await;
    let interrupt = store
        .inbox_store()
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Interrupt,
                Some("test".to_string()),
                "stop and read this",
            )
            .expect("item"),
        )
        .await
        .expect("enqueue")
        .id;
    // The request the interrupt led to has begun its reply: the arrived message is on disk.
    signaling.arrived.notified().await;
    kill(turn).await;

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert!(!settled.prompt_withdrawn, "nothing is taken back");
    assert!(!ends_on_a_withdrawal(&store, session_id).await);
    let interrupt_state = || async {
        store
            .inbox_store()
            .get(interrupt)
            .await
            .expect("get")
            .expect("row")
            .state()
    };
    assert_eq!(
        interrupt_state().await,
        InboxState::Appended,
        "the interrupt's item stands in the log, for the next request to deliver"
    );

    let mut conversation = read_again(&agent, session_id).await;
    let last = conversation.as_slice().last().expect("a message");
    assert!(
        serde_json::to_string(last)
            .expect("json")
            .contains("stop and read this"),
        "the log ends on the message the interrupt brought: {last:?}"
    );
    agent
        .run_turn(&mut conversation, prompt("go on"), TurnCancellation::new())
        .await
        .expect("the next turn runs on the conversation read again");
    assert_eq!(interrupt_state().await, InboxState::Delivered);
}

/// The write a [`Dying`] journal never answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiesIn {
    /// The write of the turn's row, which the store has taken.
    TurnsRow,
    /// The first row of the conversation the turn saves, which the store has taken.
    FirstSave,
    /// The write of the turn's ending, which the store has not seen.
    Close,
    /// The first write of several rows at once, which the store has taken.
    RowsSave,
}

/// A journal whose caller dies inside one write: it says the write was reached and never answers
/// it, so the engine is parked in that await when the test drops it. The store answers from a
/// thread of its own, often before its caller is polled again, so nothing read off the ledger
/// between two polls can catch the engine there. It dies once: every write after, the settle's
/// among them, goes to the store.
struct Dying {
    journal: StoreJournal,
    dies_in: DiesIn,
    died: std::sync::atomic::AtomicBool,
    reached: Notify,
}

impl Dying {
    fn on(store: &Store, dies_in: DiesIn) -> Arc<Self> {
        Arc::new(Self {
            journal: StoreJournal::new(store.clone()),
            dies_in,
            died: std::sync::atomic::AtomicBool::new(false),
            reached: Notify::new(),
        })
    }

    /// Whether this call is the one write that is never answered.
    fn dies(&self, write: DiesIn) -> bool {
        self.dies_in == write && !self.died.swap(true, std::sync::atomic::Ordering::SeqCst)
    }

    /// Say the write was reached, and never answer.
    async fn never<T>(&self) -> T {
        self.reached.notify_one();
        std::future::pending().await
    }
}

#[async_trait::async_trait]
impl Journal for Dying {
    async fn ensure_session(
        &self,
        row: NewSessionRow,
    ) -> Result<(
        Uuid,
        std::result::Result<meka_base::fs::FileLock, MekaError>,
    )> {
        self.journal.ensure_session(row).await
    }

    async fn open_turn(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        source: TurnSource,
        permission: Permission,
        started_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        let opened = self
            .journal
            .open_turn(session_id, turn_id, source, permission, started_at)
            .await;
        if self.dies(DiesIn::TurnsRow) {
            return self.never().await;
        }
        opened
    }

    async fn close_turn(&self, turn_id: Uuid, ending: &TurnEnding) -> Result<()> {
        if self.dies(DiesIn::Close) {
            return self.never().await;
        }
        self.journal.close_turn(turn_id, ending).await
    }

    async fn save_event(
        &self,
        session_id: Uuid,
        event: &Event,
        marking: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<i64> {
        let saved = self
            .journal
            .save_event(session_id, event, marking, outcomes, turn)
            .await;
        if self.dies(DiesIn::FirstSave) {
            return self.never().await;
        }
        saved
    }

    async fn save_event_resetting_inbox(
        &self,
        session_id: Uuid,
        event: &Event,
        resetting: &[Uuid],
        not_before: chrono::DateTime<chrono::Utc>,
        turn: Option<Uuid>,
    ) -> Result<i64> {
        self.journal
            .save_event_resetting_inbox(session_id, event, resetting, not_before, turn)
            .await
    }

    async fn save_events(
        &self,
        session_id: Uuid,
        events: Vec<RecordedEvent>,
        marking: &[Uuid],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<Vec<i64>> {
        let saved = self
            .journal
            .save_events(session_id, events, marking, outcomes, turn)
            .await;
        if self.dies(DiesIn::RowsSave) {
            return self.never().await;
        }
        saved
    }

    async fn save_compaction(
        &self,
        session_id: Uuid,
        boundary: &Event,
        kept: &[Message],
        outcomes: &[String],
        turn: Option<Uuid>,
    ) -> Result<meka_store::CompactionRows> {
        self.journal
            .save_compaction(session_id, boundary, kept, outcomes, turn)
            .await
    }

    async fn save_rewind(&self, session_id: Uuid, event: &Event) -> Result<i64> {
        self.journal.save_rewind(session_id, event).await
    }

    async fn mark_delivered(&self, session_id: Uuid) -> Result<Vec<Uuid>> {
        self.journal.mark_delivered(session_id).await
    }

    async fn stamp_appended_after_rewrite(&self, ids: &[Uuid]) -> Result<()> {
        self.journal.stamp_appended_after_rewrite(ids).await
    }

    async fn reset_pending(
        &self,
        ids: &[Uuid],
        not_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        self.journal.reset_pending(ids, not_before).await
    }

    async fn sweep_expired_turns(
        &self,
        session_id: Uuid,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<TurnSweep> {
        self.journal.sweep_expired_turns(session_id, cutoff).await
    }
}

/// Run `turn` until its journal reaches the write it dies in, then drop it there: a task killed
/// inside that await.
async fn kill_inside<T>(turn: impl std::future::Future<Output = T>, dying: &Dying) {
    tokio::select! {
        _ = turn => panic!("the turn ended before it reached the write it is killed inside"),
        () = dying.reached.notified() => {}
    }
}

/// How many stored rows append the message whose text holds `words`.
async fn appended_saying(store: &Store, session_id: Uuid, words: &str) -> usize {
    store
        .load_events(session_id)
        .await
        .expect("events")
        .iter()
        .filter(|event| {
            matches!(event, Event::Append(message)
                if serde_json::to_string(message).expect("json").contains(words))
        })
        .count()
}

/// A turn whose task dies inside its prompt's eager save leaves the store holding the prompt and
/// the ledger saying it never saw the save return. The store is what counts: a kept prompt is not
/// saved a second time, and the outcome it carries is delivered with it, not offered again.
#[tokio::test]
async fn a_turn_whose_task_dies_inside_its_prompts_save_keeps_the_one_copy_the_store_took() {
    let (agent, provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("never asked")]).await;
    let dying = Dying::on(&store, DiesIn::FirstSave);
    let agent = agent.with_journal_for_test(dying.clone());
    let claimed = claimed_outcome(&store, session_id).await;
    let ledger = TurnLedger::default();
    let mut conversation = Conversation::new();
    kill_inside(
        agent.run_turn(
            &mut conversation,
            prompt("save me once")
                .riding(claimed)
                .ledger(ledger.clone()),
            TurnCancellation::new(),
        ),
        &dying,
    )
    .await;
    assert!(
        ledger.prompt().is_some_and(|prompt| !prompt.saved),
        "precondition: the ledger never saw the save return"
    );

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert!(!settled.prompt_withdrawn);
    assert_eq!(
        appended_saying(&store, session_id, "save me once").await,
        1,
        "the prompt is on disk once, from the save the store finished"
    );
    assert_eq!(
        undelivered(&store, session_id).await,
        0,
        "the outcome the stored prompt carries is not offered again"
    );
    assert!(provider.streams().is_empty());
}

/// A turn whose task dies inside its prompt's eager save, the prompt to be withdrawn, has it
/// taken back from the store that took it, with its items offered again, rather than left in the
/// log with its items offered a second time.
#[tokio::test]
async fn a_turn_whose_task_dies_inside_its_prompts_save_takes_back_the_prompt_the_store_took() {
    let (agent, _provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("never asked")]).await;
    let dying = Dying::on(&store, DiesIn::FirstSave);
    let agent = agent.with_journal_for_test(dying.clone());
    let ledger = TurnLedger::default();
    let (input, item) = an_inbox_turn(&store, session_id, &ledger).await;
    let mut conversation = Conversation::new();
    kill_inside(
        agent.run_turn(&mut conversation, input, TurnCancellation::new()),
        &dying,
    )
    .await;
    assert!(
        ledger.prompt().is_some_and(|prompt| !prompt.saved),
        "precondition: the ledger never saw the save return"
    );

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert!(settled.prompt_withdrawn);
    assert!(
        ends_on_a_withdrawal(&store, session_id).await,
        "the prompt the store took is taken back"
    );
    assert_eq!(
        store
            .inbox_store()
            .get(item)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Pending,
        "and its item is offered again"
    );
    assert!(read_again(&agent, session_id).await.is_empty());
}

/// A turn whose task dies inside its own close has its ending in the ledger already, and its
/// counters taken: settling it writes that same ending, a turn that completed staying completed,
/// and counts nothing twice.
#[tokio::test]
async fn a_dead_turn_whose_close_had_begun_settles_to_the_ending_it_holds_counting_nothing_twice() {
    let gate = CancellationToken::new();
    let mut spending = vec![MockEvent::Usage { input_tokens: 70 }];
    spending.extend(held_reply(&gate));
    let (mut agent, _provider, store, session_id, _recorder) =
        agent_with_session(vec![spending]).await;
    let signaling = Signaling::on(began_the_reply);
    agent.cells.events = signaling.clone();
    let dying = Dying::on(&store, DiesIn::Close);
    let agent = Arc::new(agent.with_journal_for_test(dying.clone()));
    let ledger = TurnLedger::default();
    let turn = spawn_turn(
        &agent,
        Conversation::new(),
        prompt("run it").ledger(ledger.clone()),
    );
    signaling.arrived.notified().await;
    kill(turn).await;
    // The engine's own close, killed inside the write of the turn's ending: as a task dies that
    // reached its end.
    kill_inside(
        agent.close_from_ledger(
            &ledger,
            Ok(meka_base::conversation::StopReason::EndTurn),
            None,
            None,
        ),
        &dying,
    )
    .await;
    assert!(
        ledger.ending().is_some(),
        "precondition: the close had decided its ending"
    );
    let counted = format!("{:?}", agent.session_stats_snapshot());

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert_eq!(
        settled.ending.status,
        TurnStatus::Succeeded,
        "the ending the close had decided"
    );
    let row = store
        .turn_store()
        .get_turn(session_id, settled.turn_id)
        .await
        .expect("read")
        .expect("the row");
    assert_eq!(row.status, Some(TurnStatus::Succeeded));
    assert_eq!(
        format!("{:?}", agent.session_stats_snapshot()),
        counted,
        "the counters are as the close left them"
    );
}

/// A turn whose future is dropped before it is first polled never reaches its own start; the
/// ledger the input was handed knows the turn and the outcomes riding it all the same, whichever
/// builder came last, and lets them go, ready as they were.
#[tokio::test]
async fn a_turn_dropped_before_its_first_poll_puts_back_the_outcomes_riding_it() {
    let (agent, _provider, store, session_id, _recorder) = agent_with_session(Vec::new()).await;
    let ridden_then_ledgered = TurnLedger::default();
    let ledgered_then_ridden = TurnLedger::default();
    let identified = TurnLedger::default();
    let inputs = [
        prompt("never run")
            .riding(claimed_outcome(&store, session_id).await)
            .ledger(ridden_then_ledgered.clone()),
        prompt("never run either")
            .ledger(ledgered_then_ridden.clone())
            .riding(claimed_outcome(&store, session_id).await),
    ];
    for input in inputs {
        drop(agent.run_turn(&mut Conversation::new(), input, TurnCancellation::new()));
    }
    let turn_id = Uuid::new_v4();
    drop(
        prompt("named")
            .ledger(identified.clone())
            .identified(turn_id),
    );
    assert_eq!(
        identified.entries().turn_id,
        Some(turn_id),
        "the id it runs under"
    );
    for ledger in [&ridden_then_ledgered, &ledgered_then_ridden] {
        assert_eq!(ledger.claimed().len(), 1, "precondition: held by the turn");
        assert!(
            agent
                .settle_dead_turn(ledger, &died(), None)
                .await
                .is_none(),
            "nothing was announced"
        );
        assert!(ledger.claimed().is_empty(), "the turn holds it no longer");
    }
    assert_eq!(
        undelivered(&store, session_id).await,
        2,
        "both outcomes are offered again"
    );
}

/// A turn whose task dies inside the write of its row may have left the row in the store or not,
/// and is closed as failed either way: an update of a row that never landed matches nothing.
#[tokio::test]
async fn a_turn_whose_task_dies_inside_its_rows_write_is_closed_as_failed() {
    let (agent, provider, store, session_id, _recorder) =
        agent_with_session(vec![text_round("never asked")]).await;
    let dying = Dying::on(&store, DiesIn::TurnsRow);
    let agent = agent.with_journal_for_test(dying.clone());
    let ledger = TurnLedger::default();
    let mut conversation = Conversation::new();
    kill_inside(
        agent.run_turn(
            &mut conversation,
            prompt("hello").ledger(ledger.clone()),
            TurnCancellation::new(),
        ),
        &dying,
    )
    .await;
    assert_eq!(
        ledger.entries().row,
        super::Row::Opening,
        "precondition: the ledger never saw the row's write return"
    );

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("a turn that began its row is settled");
    assert_eq!(settled.ending.status, TurnStatus::Failed);
    let row = store
        .turn_store()
        .get_turn(session_id, settled.turn_id)
        .await
        .expect("read")
        .expect("the row the store finished writing");
    assert_eq!(row.status, Some(TurnStatus::Failed), "{row:?}");
    assert!(provider.streams().is_empty());
}

/// An agent that compacts, with one turn behind it, on a window the next opening alone overflows,
/// so that opening is compacted before its first request: the summarizer answers `summarizer`.
async fn a_turn_that_compacts_after_its_prompt(
    summarizer: Vec<MockEvent>,
    gate: &CancellationToken,
) -> (Arc<Agent>, Arc<Signaling>, Store, Uuid, Conversation) {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        text_round("the first answer"),
        summarizer,
        held_reply(gate),
    ]));
    let (mut agent, store) =
        agent_that_compacts_for_test(Arc::clone(&provider) as Arc<dyn Provider>).await;
    let mut first = Conversation::new();
    agent
        .run_turn(
            &mut first,
            prompt("the first question"),
            TurnCancellation::new(),
        )
        .await
        .expect("the first turn runs");
    let session_id = agent.session_id().expect("a session");
    agent.set_context_window_for_test(1_000);
    let signaling = Signaling::on(began_the_reply);
    agent.cells.events = signaling.clone();
    (Arc::new(agent), signaling, store, session_id, first)
}

/// A turn whose task dies after a compaction rewrote the log under its prompt has the prompt on
/// disk, in the kept tail or the summary: it is neither taken back nor saved again, and its item
/// stays where the rewrite put it.
#[tokio::test]
async fn a_turn_whose_task_dies_after_a_compaction_rewrote_its_prompt_leaves_the_prompt_be() {
    let gate = CancellationToken::new();
    let (agent, signaling, store, session_id, first) =
        a_turn_that_compacts_after_its_prompt(text_round("a summary"), &gate).await;
    let ledger = TurnLedger::default();
    let (input, item) =
        an_inbox_turn_saying(&store, session_id, &ledger, &"a long steer ".repeat(800)).await;
    let turn = spawn_turn(&agent, first, input);
    signaling.arrived.notified().await;
    kill(turn).await;
    assert!(
        ledger.prompt().is_some_and(|prompt| prompt.rewritten),
        "precondition: a compaction rewrote the log after the prompt"
    );
    let events = store.load_events(session_id).await.expect("events").len();

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert!(!settled.prompt_withdrawn);
    assert_eq!(
        store.load_events(session_id).await.expect("events").len(),
        events,
        "nothing taken back, nothing saved again"
    );
    assert_eq!(
        store
            .inbox_store()
            .get(item)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Appended,
        "the item stays in the log, not offered a second time"
    );
}

/// A compaction that fails after the prompt leaves a row on record that changes nothing in the
/// view. A turn whose task then dies before any request was answered still ends on its prompt in
/// the stored log, so a prompt to be withdrawn is taken back and its item offered again.
#[tokio::test]
async fn a_turn_whose_task_dies_after_a_failed_compaction_takes_back_the_prompt_it_stood_on() {
    let gate = CancellationToken::new();
    let (agent, signaling, store, session_id, first) = a_turn_that_compacts_after_its_prompt(
        vec![MockEvent::Fail {
            message: "the summarizer is down".to_string(),
        }],
        &gate,
    )
    .await;
    let ledger = TurnLedger::default();
    let (input, item) =
        an_inbox_turn_saying(&store, session_id, &ledger, &"a long steer ".repeat(800)).await;
    let turn = spawn_turn(&agent, first, input);
    signaling.arrived.notified().await;
    kill(turn).await;
    let events = store.load_events(session_id).await.expect("events");
    assert!(
        matches!(events.last(), Some(Event::CompactionFailed(_))),
        "precondition: the failed compaction is the last row: {:?}",
        events.last()
    );

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    assert!(settled.prompt_withdrawn);
    assert!(ends_on_a_withdrawal(&store, session_id).await);
    assert_eq!(
        store
            .inbox_store()
            .get(item)
            .await
            .expect("get")
            .expect("row")
            .state(),
        InboxState::Pending,
        "its item is offered again"
    );
}

// A compaction between turns, in a ledger its caller keeps.

/// The summarizer's round, spending `input_tokens`.
fn a_summary_spending(input_tokens: u64) -> Vec<MockEvent> {
    let mut round = vec![MockEvent::Usage { input_tokens }];
    round.extend(text_round("a summary"));
    round
}

fn manual() -> meka_tools::session::CompactRequest {
    meka_tools::session::CompactRequest::new(meka_base::conversation::CompactionTrigger::Manual)
}

/// An agent on a session with one turn behind it, the conversation that turn left, and a summary
/// to come that spends 700.
async fn one_turn_to_compact() -> (Agent, Store, Uuid, Arc<Recorder>, Conversation) {
    let (agent, _provider, store, session_id, recorder) =
        agent_with_session(vec![text_round("answered"), a_summary_spending(700)]).await;
    let mut conversation = Conversation::new();
    agent
        .run_turn(&mut conversation, prompt("hello"), TurnCancellation::new())
        .await
        .expect("the turn runs");
    (agent, store, session_id, recorder, conversation)
}

/// A compaction between turns run in a ledger its caller keeps is recorded there, its opening and
/// the ending its row records, and says what it spent as a turn that finished says its own.
#[tokio::test]
async fn compact_between_turns_records_in_the_caller_s_ledger() {
    let (agent, store, session_id, recorder, mut conversation) = one_turn_to_compact().await;
    let (ledger, id) = (TurnLedger::default(), Uuid::new_v4());

    agent
        .compact_between_turns(
            &mut conversation,
            manual(),
            &TurnCancellation::new(),
            id,
            ledger.clone(),
        )
        .await
        .expect("compacted");
    assert_eq!(
        ledger.opening().map(|(source, _)| source),
        Some(TurnSource::Compaction)
    );
    let ending = ledger.ending().expect("its ending, in the caller's ledger");
    assert_eq!(
        (ending.status, ending.usage.input_tokens),
        (TurnStatus::Succeeded, 700)
    );
    let row = store
        .turn_store()
        .get_turn(session_id, id)
        .await
        .expect("read")
        .expect("its row");
    assert_eq!(
        (row.status, row.usage.input_tokens),
        (Some(TurnStatus::Succeeded), 700)
    );
    assert!(
        recorder.events().iter().any(
            |event| matches!(event, EngineEvent::TokenUsage(usage) if usage.input_tokens == 700)
        ),
        "its spend is said"
    );
    assert!(
        agent
            .settle_dead_turn(&ledger, &died(), None)
            .await
            .is_none(),
        "a compaction that returned leaves nothing to settle"
    );
}

/// Events that, told what a turn spent, never return: a task saying so dies there.
struct StallsOnTheSpend {
    said: Arc<Notify>,
}

#[async_trait::async_trait]
impl Events for StallsOnTheSpend {
    async fn emit(&self, event: EngineEvent) {
        if matches!(event, EngineEvent::TokenUsage(_)) {
            self.said.notify_one();
            std::future::pending::<()>().await;
        }
    }

    fn may_retry_silently(&self) -> bool {
        true
    }
}

/// A compaction between turns whose task dies after its close has its ending in the ledger and
/// its row closed: settling it answers that ending, writes the row no second time and counts
/// nothing twice.
#[tokio::test]
async fn a_compaction_whose_task_dies_after_its_close_settles_to_the_ending_it_recorded() {
    let (mut agent, store, session_id, _recorder, mut conversation) = one_turn_to_compact().await;
    let said = Arc::new(Notify::new());
    agent.cells.events = Arc::new(StallsOnTheSpend {
        said: Arc::clone(&said),
    });
    let agent = Arc::new(agent);
    let (ledger, id) = (TurnLedger::default(), Uuid::new_v4());
    let compaction = tokio::spawn({
        let (agent, ledger) = (Arc::clone(&agent), ledger.clone());
        async move {
            agent
                .compact_between_turns(
                    &mut conversation,
                    manual(),
                    &TurnCancellation::new(),
                    id,
                    ledger,
                )
                .await
        }
    });
    said.notified().await;
    compaction.abort();
    assert!(
        compaction.await.is_err_and(|ended| ended.is_cancelled()),
        "the task was killed, not finished"
    );
    let counted = format!("{:?}", agent.session_stats_snapshot());

    let settled = agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("a compaction whose row was written is settled");
    assert_eq!(
        settled.ending.status,
        TurnStatus::Succeeded,
        "the ending its close recorded"
    );
    let row = store
        .turn_store()
        .get_turn(session_id, id)
        .await
        .expect("read")
        .expect("its row");
    assert_eq!(row.status, Some(TurnStatus::Succeeded), "{row:?}");
    assert_eq!(
        format!("{:?}", agent.session_stats_snapshot()),
        counted,
        "the counters are as the close left them"
    );
}

/// An interrupt that cuts a request before the provider answered joins the turn's prompt, in one
/// write that takes the prompt back, appends it joined and stamps the interrupt's item. A turn
/// whose task dies inside that write, once the store has taken it, loses no item: whatever the
/// settle does with the prompt, an item whose words it takes out of the conversation is offered
/// again, and none is stamped delivered by a request that never carried it.
#[tokio::test]
async fn a_turn_whose_task_dies_inside_an_interrupts_join_loses_no_item() {
    let gate = CancellationToken::new();
    let (agent, provider, store, session_id, _recorder) = agent_with_session(vec![
        vec![MockEvent::Hold { gate: gate.clone() }],
        text_round("on the conversation read again"),
    ])
    .await;
    let dying = Dying::on(&store, DiesIn::RowsSave);
    let agent = agent.with_journal_for_test(dying.clone());
    let ledger = TurnLedger::default();
    let (input, steer) = an_inbox_turn(&store, session_id, &ledger).await;
    // Waiting before the turn's first request, and not one of the items handed in: the opening
    // leaves it, and the watch of the first request finds it at once.
    let interrupt = store
        .inbox_store()
        .enqueue(
            NewInboxItem::from_parts(
                session_id,
                InboxClass::Interrupt,
                Some("test".to_string()),
                "stop and read this",
            )
            .expect("item"),
        )
        .await
        .expect("enqueue")
        .id;
    let mut conversation = Conversation::new();
    kill_inside(
        agent.run_turn(&mut conversation, input, TurnCancellation::new()),
        &dying,
    )
    .await;
    let state = |item: Uuid| {
        let store = store.clone();
        async move {
            store
                .inbox_store()
                .get(item)
                .await
                .expect("get")
                .expect("row")
                .state()
        }
    };
    assert_eq!(
        state(interrupt).await,
        InboxState::Appended,
        "precondition: the store took the join, which stamped the interrupt's item"
    );
    assert!(
        ledger
            .prompt()
            .is_some_and(|prompt| prompt.inbox_ids == [steer]),
        "precondition: the ledger never saw the join"
    );

    agent
        .settle_dead_turn(&ledger, &died(), None)
        .await
        .expect("an announced turn is settled");
    let withdrawn = ends_on_a_withdrawal(&store, session_id).await;
    let mut conversation = read_again(&agent, session_id).await;
    let in_the_log = serde_json::to_string(conversation.as_slice())
        .expect("json")
        .contains("stop and read this");
    assert_eq!(
        withdrawn, !in_the_log,
        "the join's words go with the prompt"
    );
    let after_the_settle = (state(steer).await, state(interrupt).await);
    agent
        .run_turn(&mut conversation, prompt("go on"), TurnCancellation::new())
        .await
        .expect("the next turn runs on the conversation read again");
    let carried = provider.streams().iter().any(|request| {
        serde_json::to_string(&request.messages)
            .expect("json")
            .contains("stop and read this")
    });
    let after_the_next_turn = state(interrupt).await;
    assert!(
        carried || after_the_next_turn != InboxState::Delivered,
        "an item no request carried is not stamped delivered: withdrawn={withdrawn}, after the \
         settle (steer, interrupt)={after_the_settle:?}, after the next turn={after_the_next_turn:?}"
    );
    if withdrawn {
        assert_eq!(
            after_the_settle,
            (InboxState::Pending, InboxState::Pending),
            "the interrupt's words left the conversation, so its item is offered again"
        );
    }
}
