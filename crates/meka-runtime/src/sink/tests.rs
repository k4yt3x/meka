//! The sink and the intake on the real engine, a scripted provider behind it.
//!
//! Only a reply's blocks and a tool call's result have parts; every other message is published as
//! its row. Every `Recorded` value is read back from the store, so each row's value equals the
//! stored one by construction. What the fifteen tests of a kind of turn guard is the rest
//! ([`Stand::assert_live_equals_stored`]): every row history shows was published exactly once, in
//! position order, as it was written; a reply's and its calls' results' rows after their parts and
//! under the ref those were sent under, every other row under none and after the tasks it reports
//! and the inbox changes of the items it carries; no part of any other message; and nothing
//! history does not show, the rows a later join or rewind took aside.

use std::ops::RangeInclusive;

use futures::FutureExt;
use meka_agent::{
    Agent, RewindCut, TurnCancellation, TurnInput, TurnOutcome,
    testing::{EnqueueWhileRunning, build_test_agent, call, tool_round},
};
use meka_base::{
    clock::Clock,
    conversation::{
        CompactionTrigger, Conversation, InboxClass, NudgeKind, OpaqueReasoning, PromptRetention,
        ReplyCut, ReplyRecord,
    },
    image::ImageSource,
    inbox::{InboxOrigin, InboxState},
    ports::{Events, NoticeLevel, ProgressUpdate, ToolOutputMetadata},
    task::{BackgroundTask, TaskStatus},
    turn::TurnStatus,
};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};

use super::*;
use crate::{
    event::{HighWaterMark, Publisher, ReadFrom, Reader},
    prompt::AllowingAsks,
};

fn start() -> DateTime<Utc> {
    "2030-01-01T00:00:00Z".parse().expect("a time")
}

async fn store() -> Store {
    Store::with_clock_for_test(Clock::following_tokio_for_test(start())).await
}

/// A tool that says back what it was given.
struct Echo;

#[async_trait]
impl meka_tools::Tool for Echo {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "echo".to_string(),
            description: "Say it back.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"text": {"type": "string"}}
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        let text = input
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        Ok(meka_tools::ToolOutput::text(text.to_string(), false))
    }
}

fn echo(id: &str, text: &str) -> Vec<MockEvent> {
    call(id, "echo", serde_json::json!({"text": text}))
}

/// The stand-in for the session's task: it feeds the intake what the channel carries and hands
/// what it answers to a publisher, and keeps what a reader attached from the start is handed.
struct Stand {
    store: Store,
    intake: Intake,
    reports: mpsc::Receiver<Report>,
    publisher: Publisher,
    reader: Reader,
    /// Every event the reader was handed, in order.
    published: Vec<Event>,
    facts: Vec<EngineFact>,
    /// Where the log ended when the stand-in opened: history is compared above it.
    start: RowPosition,
    /// Fired once the first words of a reply are published: a stop that lands mid-stream.
    stop_on_words: Option<TurnCancellation>,
    /// Enqueued for its session once the first row is published: an interrupt that arrives
    /// after the turn opened, while its request waits.
    interrupt_after_first_row: Option<(Store, Uuid)>,
}

impl Stand {
    async fn open(store: Store, session: Option<Uuid>, reports: mpsc::Receiver<Report>) -> Self {
        let intake = Intake::open(store.clone(), session)
            .await
            .expect("the intake opens");
        let start = intake.published_through;
        let mut publisher = Publisher::new(store.clock(), &HighWaterMark::default(), 64);
        let reader = publisher.attach(ReadFrom::Now);
        Self {
            store,
            intake,
            reports,
            publisher,
            reader,
            published: Vec::new(),
            facts: Vec::new(),
            start,
            stop_on_words: None,
            interrupt_after_first_row: None,
        }
    }

    /// Run `work`, taking every report while it runs and every one it left behind.
    async fn drive<T>(&mut self, work: impl std::future::Future<Output = T>) -> T {
        let mut work = std::pin::pin!(work);
        let output = loop {
            tokio::select! {
                biased;
                Some(report) = self.reports.recv() => self.take(report).await,
                output = &mut work => break output,
            }
        };
        while let Ok(report) = self.reports.try_recv() {
            self.take(report).await;
        }
        output
    }

    /// Take `report`; once a write is taken, every row of it history shows now was published.
    async fn take(&mut self, report: Report) {
        let written: Option<(Uuid, Vec<RowPosition>)> = match &report {
            Report::Wrote(written) => Some((
                written.session,
                written.rows.iter().map(|row| row.position).collect(),
            )),
            _ => None,
        };
        for taken in self.intake.take(report).await {
            match taken {
                Taken::Publish(event) => self.publish(*event),
                Taken::Fact(fact) => self.facts.push(fact),
                Taken::Ask(ask) => panic!("the stand-in asks nothing: {ask:?}"),
                Taken::Take(_) | Taken::Claim(_) | Taken::Task(_) => {
                    panic!("the stand-in takes nothing")
                }
                Taken::Run(request) => panic!("the stand-in runs nothing: {request:?}"),
            }
        }
        if let Some((session, positions)) = written {
            let shown = history(&self.store, session, HistoryEdge::After(self.start), 10_000)
                .await
                .expect("history reads back")
                .entries;
            let published: Vec<RowPosition> = self
                .recorded()
                .iter()
                .map(|recorded| recorded.position)
                .collect();
            for entry in shown {
                if positions.contains(&entry.position) {
                    assert!(
                        published.contains(&entry.position),
                        "the row at {:?} is published as it is written",
                        entry.position
                    );
                }
            }
        }
    }

    /// The turn's end: nothing but the parts of what no row came for is published here.
    async fn finish_turn(&mut self) {
        for event in self.intake.finish_turn().await {
            assert!(
                matches!(event, Event::Part(PartEvent::Dropped { .. })),
                "nothing but a dropped part waits for the turn's end: {event:?}"
            );
            self.publish(event);
        }
    }

    fn publish(&mut self, event: Event) {
        if let Event::Part(PartEvent::Delta {
            delta: PartDelta::Text(_),
            ..
        }) = &event
            && let Some(stop) = self.stop_on_words.take()
        {
            stop.cancel(meka_base::turn::CancelReason::Client);
        }
        if matches!(event, Event::Recorded(_))
            && let Some((store, session)) = self.interrupt_after_first_row.take()
        {
            tokio::spawn(async move {
                store
                    .inbox_store()
                    .enqueue(
                        meka_store::inbox::NewInboxItem::from_parts(
                            session,
                            InboxClass::Interrupt,
                            Some("test".to_string()),
                            "stop and read this",
                        )
                        .expect("an item"),
                    )
                    .await
                    .expect("enqueued")
            });
        }
        self.publisher.publish_in(event, None);
        while let Some(Some(published)) = self.reader.next().now_or_never() {
            self.published.push((*published.event).clone());
        }
    }

    fn recorded(&self) -> Vec<&Recorded> {
        self.published
            .iter()
            .filter_map(|event| match event {
                Event::Recorded(recorded) => Some(recorded),
                _ => None,
            })
            .collect()
    }

    fn dropped(&self) -> Vec<PartRef> {
        self.published
            .iter()
            .filter_map(|event| match event {
                Event::Part(PartEvent::Dropped { part }) => Some(*part),
                _ => None,
            })
            .collect()
    }

    /// Every row history shows above where the stand-in opened was published once, in position
    /// order; and nothing else was, the rows a later join or rewind took aside, which the later
    /// row names. Then what each row was published after and under.
    async fn assert_live_equals_stored(&self, session: Uuid) {
        let live = self.recorded();
        for pair in live.windows(2) {
            assert!(
                pair[0].position < pair[1].position,
                "rows are published once, in position order: {:?} then {:?}",
                pair[0].position,
                pair[1].position
            );
        }
        let taken: Vec<RangeInclusive<RowPosition>> = live
            .iter()
            .flat_map(|recorded| match &recorded.row {
                Row::Join { rows } | Row::Rewind { rows, .. } => rows.clone(),
                _ => Vec::new(),
            })
            .collect();
        let kept: Vec<Recorded> = live
            .iter()
            .filter(|recorded| !taken.iter().any(|rows| rows.contains(&recorded.position)))
            .map(|recorded| Recorded {
                preview: None,
                ..(*recorded).clone()
            })
            .collect();
        let stored = history(&self.store, session, HistoryEdge::After(self.start), 10_000)
            .await
            .expect("history reads back")
            .entries;
        assert_eq!(
            kept, stored,
            "the rows published live, previews and taken rows aside, are the rows read back"
        );
        self.assert_rows_after_what_they_follow();
    }

    /// No part is a block of a user-role message but a call's result. A reply's row follows its
    /// words, its calls and its reasoning, all under the ref it carries; a row holding calls'
    /// results stands under the ref their parts were sent under; every other row under none, after
    /// an `Inbox` change for each item it carries. No part of a ref follows the last row under it
    /// but a dropped call's.
    fn assert_rows_after_what_they_follow(&self) {
        for event in &self.published {
            if let Event::Part(PartEvent::Completed { block, .. }) = event {
                assert!(
                    matches!(
                        **block,
                        ContentBlock::Thinking { .. }
                            | ContentBlock::RedactedThinking { .. }
                            | ContentBlock::ToolUse { .. }
                            | ContentBlock::ToolResult { .. }
                    ),
                    "only a reply's blocks and a call's result are parts: {block:?}"
                );
            }
        }
        let mut since_reply = 0;
        for (at, event) in self.published.iter().enumerate() {
            let Event::Recorded(Recorded {
                row: Row::Message { body, .. },
                preview,
                position,
                ..
            }) = event
            else {
                continue;
            };
            let before = &self.published[..at];
            match body.role {
                Role::Assistant => {
                    if let Some(Preview::Message(message)) = preview {
                        self.assert_reply_follows_its_parts(before, *message, body, position);
                        for event in &self.published[since_reply..at] {
                            if let Event::Part(PartEvent::Started {
                                part,
                                kind: PartKind::Reasoning,
                            }) = event
                            {
                                assert_eq!(
                                    part.message, *message,
                                    "the reply at {position:?} carries the ref its reasoning \
                                     was sent under"
                                );
                            }
                        }
                    }
                }
                Role::User => {
                    let calls: Vec<&str> = body
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::ToolResult { tool_use_id, .. } => {
                                Some(tool_use_id.as_str())
                            }
                            _ => None,
                        })
                        .collect();
                    let sent_under: Vec<MessageRef> = before
                        .iter()
                        .filter_map(|event| match event {
                            Event::Part(PartEvent::Started {
                                part,
                                kind: PartKind::ToolResult { call },
                            }) if calls.contains(&call.as_str()) => Some(part.message),
                            Event::Part(PartEvent::Completed { part, block, .. }) => match &**block
                            {
                                ContentBlock::ToolResult { tool_use_id, .. }
                                    if calls.contains(&tool_use_id.as_str()) =>
                                {
                                    Some(part.message)
                                }
                                _ => None,
                            },
                            _ => None,
                        })
                        .collect();
                    match (calls.is_empty(), preview) {
                        (true, None) => {}
                        (false, Some(Preview::Message(message))) => assert!(
                            !sent_under.is_empty() && sent_under.iter().all(|sent| sent == message),
                            "the results at {position:?} stand under the ref their parts were \
                             sent under: {sent_under:?} against {message:?}"
                        ),
                        (_, preview) => panic!(
                            "a user-role row stands under no preview but its calls' results': \
                             {position:?} under {preview:?}"
                        ),
                    }
                    for block in &body.content {
                        if let ContentBlock::Inbox {
                            item_id: Some(id), ..
                        } = block
                        {
                            assert!(
                                before.iter().any(|event| matches!(event,
                                    Event::Inbox(change) if change.item.id == *id)),
                                "item {id} is published ahead of the row that carries it"
                            );
                        }
                    }
                }
            }
            since_reply = at;
        }
        let mut last_row: HashMap<MessageRef, usize> = HashMap::new();
        for (at, event) in self.published.iter().enumerate() {
            if let Event::Recorded(Recorded {
                preview: Some(Preview::Message(message)),
                ..
            }) = event
            {
                last_row.insert(*message, at);
            }
        }
        for (at, event) in self.published.iter().enumerate() {
            if let Event::Part(part) = event
                && let Some(row) = last_row.get(&part_of(part).message)
            {
                assert!(
                    at < *row || matches!(part, PartEvent::Dropped { .. }),
                    "no part of a message follows its row: {part:?}"
                );
            }
        }
    }

    /// The reply's row follows its words and its calls, published under its ref.
    fn assert_reply_follows_its_parts(
        &self,
        before: &[Event],
        message: MessageRef,
        body: &Message,
        position: &RowPosition,
    ) {
        let words: String = before
            .iter()
            .filter_map(|event| match event {
                Event::Part(PartEvent::Delta {
                    part,
                    delta: PartDelta::Text(text),
                }) if part.message == message => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let stored: String = body
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } | ContentBlock::Refusal { text, .. } => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(words, stored, "the reply at {position:?} follows its words");
        let calls: Vec<String> = completed_under(before, message)
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let stored: Vec<String> = body
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(calls, stored, "the reply at {position:?} follows its calls");
    }

    /// The parts published under `message`, in order.
    fn parts_under(&self, message: MessageRef) -> Vec<&PartEvent> {
        self.published
            .iter()
            .filter_map(|event| match event {
                Event::Part(part) if part_of(part).message == message => Some(part),
                _ => None,
            })
            .collect()
    }
}

fn event_of(report: &Report) -> Option<&Event> {
    match report {
        Report::Event(event) => Some(event),
        _ => None,
    }
}

fn published_of(taken: &Taken) -> Option<&Event> {
    match taken {
        Taken::Publish(event) => Some(event),
        Taken::Fact(_)
        | Taken::Ask(_)
        | Taken::Take(_)
        | Taken::Claim(_)
        | Taken::Task(_)
        | Taken::Run(_) => None,
    }
}

fn part_of(part: &PartEvent) -> PartRef {
    match part {
        PartEvent::Started { part, .. }
        | PartEvent::Delta { part, .. }
        | PartEvent::Completed { part, .. }
        | PartEvent::Dropped { part } => *part,
    }
}

/// The blocks completed under `message` in `published` and not dropped since, in index order.
fn completed_under(published: &[Event], message: MessageRef) -> Vec<ContentBlock> {
    let mut blocks: BTreeMap<usize, ContentBlock> = BTreeMap::new();
    for event in published {
        match event {
            Event::Part(PartEvent::Completed { part, block, .. }) if part.message == message => {
                blocks.insert(part.index, (**block).clone());
            }
            Event::Part(PartEvent::Dropped { part }) if part.message == message => {
                blocks.remove(&part.index);
            }
            _ => {}
        }
    }
    blocks.into_values().collect()
}

/// One session's agent on a scripted provider, writing through a sink the stand-in reads.
struct Harness {
    stand: Stand,
    agent: Agent,
    store: Store,
    conversation: Conversation,
    /// Whether an observer is shown reasoning as it streams, which the sink tells the engine.
    shows_reasoning: Arc<AtomicBool>,
}

impl Harness {
    /// A session whose row is written, holding `seed` already.
    async fn new(rounds: Vec<Vec<MockEvent>>, tools: Vec<Arc<dyn meka_tools::Tool>>) -> Self {
        Self::seeded(rounds, tools, Vec::new()).await
    }

    async fn seeded(
        rounds: Vec<Vec<MockEvent>>,
        tools: Vec<Arc<dyn meka_tools::Tool>>,
        seed: Vec<Message>,
    ) -> Self {
        let store = store().await;
        let session = store
            .create_session(None, "test-profile".to_string())
            .await
            .expect("a session");
        if !seed.is_empty() {
            store
                .save_events_atomic_marking_inbox(
                    session,
                    seed.into_iter().map(LogEvent::Append).collect::<Vec<_>>(),
                    &[],
                    None,
                )
                .await
                .expect("seeded");
        }
        let conversation = Conversation::from_events(
            store
                .load_view_events(session)
                .await
                .expect("the log loads"),
        );
        let mut harness = Self::on(store, rounds, tools, Some(session)).await;
        harness.conversation = conversation;
        harness
    }

    /// An agent whose session's row its first turn writes.
    async fn unwritten(rounds: Vec<Vec<MockEvent>>) -> Self {
        Self::on(store().await, rounds, Vec::new(), None).await
    }

    async fn on(
        store: Store,
        rounds: Vec<Vec<MockEvent>>,
        tools: Vec<Arc<dyn meka_tools::Tool>>,
        session: Option<Uuid>,
    ) -> Self {
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let registry = meka_tools::ToolRegistry::for_test(tools);
        let mut agent = build_test_agent(provider, registry, &store);
        if let Some(session) = session {
            agent.cells().session_id.set(session);
        }
        let shows_reasoning = Arc::new(AtomicBool::new(false));
        let (sink, reports) = Sink::for_test(store.clone(), Arc::clone(&shows_reasoning));
        agent.set_ports_for_test(sink.clone(), Arc::new(AllowingAsks), Arc::new(AllowingAsks));
        let agent = agent.with_journal_for_test(sink);
        let stand = Stand::open(store.clone(), session, reports).await;
        Self {
            stand,
            agent,
            store,
            conversation: Conversation::new(),
            shows_reasoning,
        }
    }

    async fn turn(&mut self, input: TurnInput) -> Result<TurnOutcome> {
        self.turn_under(input, TurnCancellation::new()).await
    }

    async fn turn_under(
        &mut self,
        input: TurnInput,
        cancellation: TurnCancellation,
    ) -> Result<TurnOutcome> {
        let Self {
            stand,
            agent,
            conversation,
            ..
        } = self;
        let result = stand
            .drive(agent.run_turn(conversation, input, cancellation))
            .await;
        stand.finish_turn().await;
        result
    }

    fn session(&self) -> Uuid {
        self.agent
            .cells()
            .session_id
            .get()
            .expect("the session's row is written")
    }

    async fn assert_live_equals_stored(&self) {
        self.stand.assert_live_equals_stored(self.session()).await;
    }
}

fn prompt(words: &str) -> TurnInput {
    TurnInput::from_parts(words.to_string(), Vec::new()).expect("a prompt")
}

// A turn of each kind: what was published live is what history reads back.

#[tokio::test(start_paused = true)]
async fn a_plain_reply_is_published_as_history_reads_it_back() {
    let mut harness = Harness::unwritten(vec![text_round("hello there")]).await;
    harness.turn(prompt("hi")).await.expect("the turn ends");
    harness.assert_live_equals_stored().await;
    assert_eq!(
        harness.stand.recorded().len(),
        2,
        "the prompt and the reply"
    );
}

#[tokio::test(start_paused = true)]
async fn a_streamed_reply_with_reasoning_is_published_as_history_reads_it_back() {
    for shows_reasoning in [false, true] {
        let mut harness = Harness::new(
            vec![vec![
                // A thought whose text is never shown, signed, which the row keeps.
                MockEvent::ThinkingProgress {
                    estimated_tokens: Some(3),
                },
                MockEvent::ThinkingComplete {
                    opaque: Some(OpaqueReasoning::Signed {
                        signature: "first".to_string(),
                    }),
                },
                MockEvent::ThinkingDelta {
                    text: "weighing it".to_string(),
                },
                MockEvent::ThinkingComplete {
                    opaque: Some(OpaqueReasoning::Signed {
                        signature: "signed".to_string(),
                    }),
                },
                MockEvent::Text {
                    text: "the ".to_string(),
                },
                MockEvent::Text {
                    text: "answer".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ]],
            Vec::new(),
        )
        .await;
        harness
            .shows_reasoning
            .store(shows_reasoning, Ordering::SeqCst);
        harness
            .turn(prompt("think first"))
            .await
            .expect("the turn ends");
        harness.assert_live_equals_stored().await;
        let reply = harness.stand.recorded()[1].clone();
        let Some(Preview::Message(message)) = reply.preview else {
            panic!("the reply was streamed under a ref: {reply:?}");
        };
        let reasoning = completed_under(&harness.stand.published, message);
        assert!(
            matches!(reasoning.as_slice(), [
                ContentBlock::Thinking { parts: unshown, .. },
                ContentBlock::Thinking { parts: worded, .. },
            ] if unshown.is_empty() && worded[0].text == "weighing it"),
            "both thoughts are completed as the stream gave them, under the reply's ref, whether \
             or not reasoning is shown ({shows_reasoning}): {reasoning:?}"
        );
        assert!(
            harness.stand.dropped().is_empty(),
            "nothing of the reply is dropped"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_tool_round_is_published_as_history_reads_it_back() {
    let mut harness = Harness::new(
        vec![tool_round(vec![echo("call-1", "pong")]), text_round("done")],
        vec![Arc::new(Echo)],
    )
    .await;
    harness.turn(prompt("ping")).await.expect("the turn ends");
    harness.assert_live_equals_stored().await;
    assert_eq!(
        harness.stand.recorded().len(),
        4,
        "the prompt, the call, its result and the answer"
    );
}

#[tokio::test(start_paused = true)]
async fn a_batch_of_calls_is_published_as_history_reads_it_back() {
    let mut harness = Harness::new(
        vec![
            tool_round(vec![echo("call-1", "one"), echo("call-2", "two")]),
            text_round("both done"),
        ],
        vec![Arc::new(Echo)],
    )
    .await;
    harness.turn(prompt("twice")).await.expect("the turn ends");
    harness.assert_live_equals_stored().await;
    let results = harness.stand.recorded()[2].clone();
    let Some(Preview::Message(message)) = results.preview else {
        panic!("the results were announced: {results:?}");
    };
    let indices: Vec<usize> = harness
        .stand
        .parts_under(message)
        .iter()
        .filter(|part| matches!(part, PartEvent::Completed { .. }))
        .map(|part| part_of(part).index)
        .collect();
    assert_eq!(indices, vec![0, 1], "each result has a part of its own");
}

#[tokio::test(start_paused = true)]
async fn a_call_that_is_refused_is_published_as_history_reads_it_back() {
    let mut harness = Harness::new(
        vec![
            tool_round(vec![call("call-1", "no_such_tool", serde_json::json!({}))]),
            text_round("no luck"),
        ],
        Vec::new(),
    )
    .await;
    harness.turn(prompt("try it")).await.expect("the turn ends");
    harness.assert_live_equals_stored().await;
    let refused = harness.stand.recorded()[2].clone();
    assert!(
        matches!(&refused.row, Row::Message { body, .. }
            if matches!(body.content.first(), Some(ContentBlock::ToolResult { is_error: true, .. }))),
        "the call is answered with its refusal: {refused:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_nudge_is_published_as_history_reads_it_back() {
    let mut harness = Harness::new(
        vec![
            vec![
                MockEvent::ThinkingDelta {
                    text: "only thinking".to_string(),
                },
                MockEvent::ThinkingComplete { opaque: None },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("said aloud"),
        ],
        Vec::new(),
    )
    .await;
    harness.turn(prompt("well?")).await.expect("the turn ends");
    harness.assert_live_equals_stored().await;
    assert!(
        harness
            .stand
            .recorded()
            .iter()
            .any(|recorded| matches!(&recorded.row,
            Row::Message { body, .. } if body.is_nudge())),
        "the nudge has a row"
    );
}

#[tokio::test(start_paused = true)]
async fn an_inbox_item_delivered_mid_turn_is_published_as_history_reads_it_back() {
    let store = store().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let mut harness = Harness::on(
        store.clone(),
        vec![
            tool_round(vec![call(
                "call-1",
                "enqueue_while_running",
                serde_json::json!({}),
            )]),
            text_round("read it"),
        ],
        vec![Arc::new(EnqueueWhileRunning {
            store,
            class: InboxClass::Steer,
            body: "and check the logs",
        })],
        Some(session),
    )
    .await;
    harness.turn(prompt("go")).await.expect("the turn ends");
    harness.assert_live_equals_stored().await;
    let states: Vec<Option<InboxState>> = harness
        .stand
        .published
        .iter()
        .filter_map(|event| match event {
            Event::Inbox(change) => Some(change.was),
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        vec![Some(InboxState::Pending), Some(InboxState::Appended)],
        "the item is told appended, then delivered, each with the state it left"
    );
}

#[tokio::test(start_paused = true)]
async fn a_schedules_fire_is_published_as_history_reads_it_back() {
    let store = store().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let fired = store
        .schedule_store()
        .queue_fire_for_test(session, "Check the deploy.", meka_base::inbox::Fire {
            schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
            gate_output: None,
            occurrences: 2,
            due_at: start() - chrono::Duration::minutes(30),
            fired_at: start(),
        })
        .await
        .expect("the fire is queued");
    let item = store
        .inbox_store()
        .get(fired.item_id)
        .await
        .expect("read")
        .expect("the item");
    let mut harness = Harness::on(
        store,
        vec![text_round("deployed")],
        Vec::new(),
        Some(session),
    )
    .await;
    harness
        .turn(TurnInput::inbox(vec![item]).expect("an opening"))
        .await
        .expect("the turn ends");
    harness.assert_live_equals_stored().await;
    let published = &harness.stand.published;
    let told = published
        .iter()
        .position(|event| {
            matches!(event, Event::Inbox(change)
            if change.item.id == fired.item_id
                && matches!(&change.item.origin, InboxOrigin::Fire(fire)
                    if meka_base::ports::FireLateness::of(fire).is_some()))
        })
        .expect("the fire's item is told, and how late it ran with it");
    let carried = published
        .iter()
        .position(|event| {
            matches!(event, Event::Recorded(Recorded { row: Row::Message { body, .. }, .. })
            if body.content.iter().any(|block| matches!(block, ContentBlock::Scheduled { .. })))
        })
        .expect("the row carrying the fire is published");
    assert!(
        told < carried,
        "the item is told ahead of the row that carries it"
    );
}

#[tokio::test(start_paused = true)]
async fn a_prompt_with_an_image_is_published_as_history_reads_it_back() {
    let mut harness = Harness::new(vec![text_round("a square")], Vec::new()).await;
    harness
        .turn(
            TurnInput::from_parts("what is it?".to_string(), vec![ImageSource::Base64 {
                media_type: "image/png".to_string(),
                data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==".to_string(),
            }])
            .expect("a prompt"),
        )
        .await
        .expect("the turn ends");
    harness.assert_live_equals_stored().await;
    let prompt = harness.stand.recorded()[0].clone();
    assert!(
        matches!(&prompt.row, Row::Message { body, .. } if body.content.iter().any(|block|
            matches!(block, ContentBlock::Image { source: ImageSource::Blob { .. } }))),
        "the row holds its image as the store does, in a blob: {prompt:?}"
    );
}

/// Eight messages, enough for a compaction to have something to summarize.
fn eight_messages() -> Vec<Message> {
    (0..4)
        .flat_map(|round| {
            [
                Message::user(format!("question {round}")),
                Message::assistant_text(format!("answer {round}")),
            ]
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_compaction_inside_the_turn_is_published_as_history_reads_it_back() {
    let mut harness = Harness::seeded(
        vec![
            vec![MockEvent::FailContextOverflow {
                message: "prompt is too long".to_string(),
            }],
            text_round("the log said everything was fine"),
            text_round("done"),
        ],
        Vec::new(),
        eight_messages(),
    )
    .await;
    harness.agent = harness.agent.compacting_for_test();
    harness
        .turn(prompt("summarize the log"))
        .await
        .expect("the turn ends");
    harness.assert_live_equals_stored().await;
    let published = &harness.stand.published;
    let started = published
        .iter()
        .find_map(|event| match event {
            Event::Compaction(CompactionEvent::Started { id, .. }) => Some(id.clone()),
            _ => None,
        })
        .expect("the compaction is announced");
    let row = published
        .iter()
        .position(|event| {
            matches!(event, Event::Recorded(Recorded {
            row: Row::Compaction { .. },
            preview: Some(Preview::Compaction(id)),
            ..
        }) if *id == started)
        })
        .expect("its row stands under the id it was announced under");
    assert!(
        matches!(
            published.get(row + 1),
            Some(Event::HistoryChanged {
                because: HistoryChange::Compacted,
                ..
            })
        ),
        "a compaction changes what earlier rows mean"
    );
}

#[tokio::test(start_paused = true)]
async fn a_compaction_that_fails_is_published_as_history_reads_it_back() {
    let mut harness = Harness::seeded(
        vec![
            vec![MockEvent::FailContextOverflow {
                message: "prompt is too long".to_string(),
            }],
            vec![MockEvent::Fail {
                message: "the summarizer is down".to_string(),
            }],
        ],
        Vec::new(),
        eight_messages(),
    )
    .await;
    harness.agent = harness.agent.compacting_for_test();
    harness
        .turn(prompt("summarize the log"))
        .await
        .expect_err("the turn fails with its compaction");
    harness.assert_live_equals_stored().await;
    assert!(
        harness
            .stand
            .recorded()
            .iter()
            .any(|recorded| matches!(recorded, Recorded {
                row: Row::CompactionFailed { .. },
                preview: Some(Preview::Compaction(_)),
                ..
            })),
        "the failure's row stands under the compaction it ends"
    );
}

/// A compaction that fails is ended once for its observers: by its row when the store records it,
/// and in its row's place when the store refuses the row.
#[tokio::test(start_paused = true)]
async fn a_compaction_that_fails_is_ended_once_whether_or_not_its_row_is_written() {
    for refused in [false, true] {
        let mut harness = Harness::seeded(
            vec![
                vec![MockEvent::FailContextOverflow {
                    message: "prompt is too long".to_string(),
                }],
                vec![MockEvent::Fail {
                    message: "the summarizer is down".to_string(),
                }],
            ],
            Vec::new(),
            eight_messages(),
        )
        .await;
        harness.agent = harness.agent.compacting_for_test();
        if refused {
            harness
                .store
                .run_sql_for_test(
                    "CREATE TRIGGER refuse_compaction_failures BEFORE INSERT ON messages \
                     WHEN NEW.kind = 'compaction_failed' \
                     BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END",
                )
                .await;
        }
        harness
            .turn(prompt("summarize the log"))
            .await
            .expect_err("the turn fails with its compaction");
        let started = harness
            .stand
            .published
            .iter()
            .find_map(|event| match event {
                Event::Compaction(CompactionEvent::Started { id, .. }) => Some(id.clone()),
                _ => None,
            })
            .expect("the compaction started");
        let ended: Vec<&Event> = harness
            .stand
            .published
            .iter()
            .filter(|event| match event {
                Event::Compaction(CompactionEvent::Failed { id, .. }) => *id == started,
                Event::Recorded(Recorded {
                    row: Row::CompactionFailed { .. },
                    preview: Some(Preview::Compaction(id)),
                    ..
                }) => *id == started,
                _ => false,
            })
            .collect();
        assert_eq!(ended.len(), 1, "refused {refused}: {ended:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_reply_cut_by_a_stop_is_published_as_history_reads_it_back() {
    let gate = tokio_util::sync::CancellationToken::new();
    let mut harness = Harness::new(
        vec![vec![
            MockEvent::Text {
                text: "the first words".to_string(),
            },
            MockEvent::Hold { gate },
        ]],
        Vec::new(),
    )
    .await;
    let cancellation = TurnCancellation::new();
    harness.stand.stop_on_words = Some(cancellation.clone());
    harness
        .turn_under(prompt("tell me"), cancellation)
        .await
        .expect_err("the turn is stopped");
    harness.assert_live_equals_stored().await;
    assert!(
        harness
            .stand
            .recorded()
            .iter()
            .any(|recorded| matches!(&recorded.row,
            Row::Message { reply: Some(reply), .. } if reply.cut.is_some())),
        "the cut reply has a row that says it was cut"
    );
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_fails_is_published_as_history_reads_it_back() {
    let mut harness = Harness::new(
        vec![vec![
            MockEvent::Text {
                text: "halfway".to_string(),
            },
            MockEvent::Fail {
                message: "the provider fell over".to_string(),
            },
        ]],
        Vec::new(),
    )
    .await;
    harness
        .turn(prompt("go on"))
        .await
        .expect_err("the turn fails");
    harness.assert_live_equals_stored().await;
    // The ending the engine tells the session is what the turn's row records; the error's own
    // text, live only, is the session's to hand on.
    let told = harness
        .stand
        .facts
        .iter()
        .find_map(|fact| match fact {
            EngineFact::TurnEnded { ending, .. } => Some(ending.clone()),
            _ => None,
        })
        .expect("the engine tells the turn's end");
    let stored = harness
        .store
        .turn_store()
        .load_turns_for_test(harness.session())
        .await
        .expect("turns")
        .pop()
        .expect("the turn's row");
    assert_eq!(told.status, TurnStatus::Failed);
    assert_eq!(stored.status, Some(TurnStatus::Failed));
    assert_eq!(told.error, stored.error);
}

#[tokio::test(start_paused = true)]
async fn a_rewind_afterwards_is_published_as_history_reads_it_back() {
    let mut harness = Harness::new(
        vec![text_round("first answer"), text_round("second answer")],
        Vec::new(),
    )
    .await;
    harness.turn(prompt("first")).await.expect("the turn ends");
    harness.turn(prompt("second")).await.expect("the turn ends");
    let session = harness.session();
    let Harness {
        stand,
        agent,
        conversation,
        ..
    } = &mut harness;
    stand
        .drive(agent.rewind_resident(session, conversation, RewindCut::Turns(1)))
        .await
        .expect("the rewind is saved");
    harness.assert_live_equals_stored().await;
    let published = &harness.stand.published;
    let rewind = published
        .iter()
        .position(|event| {
            matches!(
                event,
                Event::Recorded(Recorded {
                    row: Row::Rewind { .. },
                    ..
                })
            )
        })
        .expect("the rewind has a row");
    assert!(
        matches!(
            published.get(rewind + 1),
            Some(Event::HistoryChanged {
                because: HistoryChange::Rewound,
                ..
            })
        ),
        "a rewind changes what earlier rows mean"
    );
}

/// A rewind offers again each item whose text it took, told as the rewind left it, ahead of the
/// rewind's row.
#[tokio::test(start_paused = true)]
async fn a_rewind_tells_each_item_it_offers_again() {
    let mut harness = Harness::new(
        vec![vec![MockEvent::Fail {
            message: "the provider fell over".to_string(),
        }]],
        Vec::new(),
    )
    .await;
    let session = harness.session();
    let left = harness
        .store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                session,
                InboxClass::Followup,
                Some("test".to_string()),
                "check the deploy",
            )
            .expect("an item"),
        )
        .await
        .expect("enqueued")
        .id;
    harness
        .turn(prompt("go"))
        .await
        .expect_err("the turn fails");
    let Harness {
        stand,
        agent,
        conversation,
        ..
    } = &mut harness;
    let from = stand.published.len();
    stand
        .drive(agent.rewind_resident(session, conversation, RewindCut::Turns(1)))
        .await
        .expect("the rewind is saved");
    harness.assert_live_equals_stored().await;
    let told: Vec<String> = harness.stand.published[from..]
        .iter()
        .map(|event| match event {
            Event::Inbox(change) if change.item.id == left => {
                format!("{:?} to {:?}", change.was, change.item.state())
            }
            Event::Recorded(Recorded {
                row: Row::Rewind { .. },
                ..
            }) => "the rewind".to_string(),
            other => event_said(other),
        })
        .collect();
    assert_eq!(
        told.get(..2),
        Some(
            &[
                "Some(Appended) to Pending".to_string(),
                "the rewind".to_string()
            ][..]
        ),
        "{told:?}"
    );
}

// The pairing's harder cases.

#[tokio::test(start_paused = true)]
async fn a_prompt_joined_by_an_interrupt_is_three_rows_with_no_preview() {
    let gate = tokio_util::sync::CancellationToken::new();
    let store = store().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let mut harness = Harness::on(
        store.clone(),
        vec![vec![MockEvent::Hold { gate }], text_round("read it")],
        Vec::new(),
        Some(session),
    )
    .await;
    harness.stand.interrupt_after_first_row = Some((store, session));
    harness.turn(prompt("start")).await.expect("the turn ends");
    harness.assert_live_equals_stored().await;
    let users: Vec<(&str, Option<Preview>)> = harness
        .stand
        .recorded()
        .iter()
        .filter_map(|recorded| match &recorded.row {
            Row::Message { body, .. } if body.role == Role::User => {
                Some(("message", recorded.preview.clone()))
            }
            Row::Join { .. } => Some(("join", recorded.preview.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        users,
        vec![("message", None), ("join", None), ("message", None)],
        "the prompt, the join that took it, and the joined message, each its row alone"
    );
}

#[tokio::test(start_paused = true)]
async fn a_request_sent_again_without_a_row_goes_on_under_the_ref_it_opened() {
    let mut harness = Harness::new(
        vec![
            vec![
                MockEvent::ThinkingProgress {
                    estimated_tokens: Some(12),
                },
                MockEvent::FailRetryable {
                    message: "overloaded".to_string(),
                    retry_after_secs: Some(1),
                },
            ],
            text_round("on the second try"),
        ],
        Vec::new(),
    )
    .await;
    harness
        .turn(prompt("try"))
        .await
        .expect("the retry answers");
    harness.assert_live_equals_stored().await;
    let first = harness
        .stand
        .published
        .iter()
        .find_map(|event| match event {
            Event::Part(PartEvent::Started {
                part,
                kind: PartKind::Reasoning,
            }) => Some(part.message),
            _ => None,
        })
        .expect("the first attempt's thought was shown");
    let reply = harness.stand.recorded()[1].clone();
    assert_eq!(
        reply.preview,
        Some(Preview::Message(first)),
        "nothing marks where the failed attempt ended: the answer goes on under its ref"
    );
    assert!(
        harness.stand.dropped().is_empty(),
        "and nothing of it is dropped"
    );
}

/// One round streaming a call that an interrupt cuts once the turn opened.
fn a_call_cut_by_an_interrupt(gate: tokio_util::sync::CancellationToken) -> Vec<MockEvent> {
    vec![
        MockEvent::ToolUseStart {
            id: "call-1".to_string(),
            name: "echo".to_string(),
        },
        MockEvent::ToolUseEnd {
            input: serde_json::json!({"text": "never"}),
        },
        MockEvent::Hold { gate },
    ]
}

#[tokio::test(start_paused = true)]
async fn rows_after_a_compaction_and_a_join_are_published_as_they_are_written() {
    let gate = tokio_util::sync::CancellationToken::new();
    let mut harness = Harness::seeded(
        vec![
            vec![MockEvent::FailContextOverflow {
                message: "prompt is too long".to_string(),
            }],
            text_round("the log said everything was fine"),
            vec![MockEvent::Hold { gate }],
            vec![
                MockEvent::ThinkingDelta {
                    text: "only thinking".to_string(),
                },
                MockEvent::ThinkingComplete { opaque: None },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("said aloud"),
        ],
        Vec::new(),
        eight_messages(),
    )
    .await;
    harness.agent = harness.agent.compacting_for_test();
    harness.stand.interrupt_after_first_row = Some((harness.store.clone(), harness.session()));
    harness
        .turn(prompt("summarize the log"))
        .await
        .expect("the turn ends");
    harness.assert_live_equals_stored().await;
    let kinds: Vec<&str> = harness
        .stand
        .recorded()
        .iter()
        .map(|recorded| match &recorded.row {
            Row::Message { body, .. } if body.is_nudge() => "nudge",
            Row::Message { body, .. } if body.role == Role::User => "user",
            Row::Message { .. } => "reply",
            Row::Compaction { .. } => "compaction",
            Row::CompactionFailed { .. } => "compaction failed",
            Row::Rewind { .. } => "rewind",
            Row::Join { .. } => "join",
        })
        .collect();
    assert_eq!(kinds, vec![
        "user",
        "compaction",
        "join",
        "user",
        "reply",
        "nudge",
        "reply"
    ]);
}

#[tokio::test(start_paused = true)]
async fn a_reply_after_one_cut_and_left_out_stands_under_its_own_ref() {
    // The engine's path when an interrupt cuts a reply and its item is withdrawn before it is
    // read: the reply is recorded and taken out of the context, and the request goes again.
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let (sink, mut reports) = Sink::for_test(store.clone(), Arc::new(AtomicBool::new(false)));
    sink.emit(EngineEvent::TurnStarted { turn_id: turn }).await;
    sink.emit(EngineEvent::AssistantTextDelta(
        "the first words".to_string(),
    ))
    .await;
    let cut = ReplyRecord {
        stop: None,
        cut: Some(ReplyCut::Interrupted),
        model: None,
        profile: None,
        usage: None,
        provider_fields: None,
    };
    sink.save_events(
        session,
        vec![
            RecordedEvent::reply(Message::assistant_text("the first words"), cut),
            taking_one_back().into(),
        ],
        &[],
        &[],
        Some(turn),
    )
    .await
    .expect("written");
    sink.emit(EngineEvent::AssistantTextDelta("the answer".to_string()))
        .await;
    sink.save_events(
        session,
        vec![LogEvent::Append(Message::assistant_text("the answer")).into()],
        &[],
        &[],
        Some(turn),
    )
    .await
    .expect("written");
    let mut published = Vec::new();
    while let Ok(report) = reports.try_recv() {
        published.extend(intake.take(report).await);
    }
    let mut refs: Vec<(Option<Preview>, Vec<MessageRef>)> = Vec::new();
    let mut parts: Vec<MessageRef> = Vec::new();
    for event in published.iter().filter_map(published_of) {
        match event {
            Event::Part(part) => parts.push(part_of(part).message),
            Event::Recorded(recorded) => {
                refs.push((recorded.preview.clone(), std::mem::take(&mut parts)));
            }
            _ => {}
        }
    }
    assert_eq!(refs.len(), 2, "both replies have a row: {refs:?}");
    for (preview, parts) in &refs {
        assert!(
            parts
                .iter()
                .all(|part| Some(Preview::Message(*part)) == *preview),
            "each reply's row stands under the ref of its own words: {refs:?}"
        );
    }
    assert_ne!(refs[0].0, refs[1].0, "{refs:?}");
    assert!(
        intake.finish_turn().await.is_empty(),
        "nothing is dropped at the end"
    );
}

#[tokio::test(start_paused = true)]
async fn results_an_interrupt_writes_again_joined_stand_under_the_ref_they_were_published_under() {
    // The engine's path when an interrupt cuts the request after a tool round once a thought's
    // estimate streamed, with nothing to record: the results message is taken back and written
    // again with the item joined.
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let mut published = Vec::new();
    let (sink, mut reports) = Sink::for_test(store.clone(), Arc::new(AtomicBool::new(false)));
    sink.emit(EngineEvent::TurnStarted { turn_id: turn }).await;
    sink.emit(EngineEvent::ToolCallStarted {
        id: "call-1".to_string(),
        name: "echo".to_string(),
        input: serde_json::json!({"text": "pong"}),
        display_summary: None,
        unparsed: None,
    })
    .await;
    sink.emit(EngineEvent::ToolCallCompleted {
        id: "call-1".to_string(),
        name: "echo".to_string(),
        is_error: false,
        content: Vec::new(),
        metadata: None,
        display: None,
    })
    .await;
    let result = ContentBlock::ToolResult {
        tool_use_id: "call-1".to_string(),
        content: Vec::new(),
        is_error: false,
        display: None,
    };
    let results = Message {
        role: Role::User,
        content: vec![result.clone()],
        provider_fields: None,
    };
    sink.save_events(
        session,
        vec![
            LogEvent::Append(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: "call-1".to_string(),
                    name: "echo".to_string(),
                    input: serde_json::json!({"text": "pong"}),
                    unparsed: None,
                    provider_fields: None,
                }],
                provider_fields: None,
            })
            .into(),
            LogEvent::Append(results).into(),
        ],
        &[],
        &[],
        Some(turn),
    )
    .await
    .expect("written");
    // The session reads each write back before the next lands, as it does while a turn runs.
    while let Ok(report) = reports.try_recv() {
        published.extend(intake.take(report).await);
    }
    sink.emit(EngineEvent::ThinkingProgress {
        estimated_tokens: Some(4),
    })
    .await;
    sink.save_events(
        session,
        vec![
            taking_one_back().into(),
            LogEvent::Append(Message {
                role: Role::User,
                content: vec![result, ContentBlock::Text {
                    text: "stop and read this".to_string(),
                    provider_fields: None,
                }],
                provider_fields: None,
            })
            .into(),
        ],
        &[],
        &[],
        Some(turn),
    )
    .await
    .expect("written");
    while let Ok(report) = reports.try_recv() {
        published.extend(intake.take(report).await);
    }
    let events: Vec<&Event> = published.iter().filter_map(published_of).collect();
    let sent_under = events
        .iter()
        .find_map(|event| match event {
            Event::Part(PartEvent::Started {
                part,
                kind: PartKind::ToolResult { call },
            }) if call == "call-1" => Some(part.message),
            _ => None,
        })
        .expect("the result was published");
    let results_rows: Vec<Option<Preview>> = events
        .iter()
        .filter_map(|event| match event {
            Event::Recorded(Recorded {
                row: Row::Message { body, .. },
                preview,
                ..
            }) if body.role == Role::User => Some(preview.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        results_rows,
        vec![
            Some(Preview::Message(sent_under)),
            Some(Preview::Message(sent_under))
        ],
        "the results and the joined message holding them stand under the ref the results were \
         published under"
    );
}

#[tokio::test(start_paused = true)]
async fn the_results_of_a_round_after_a_cut_one_stand_under_a_ref_of_their_own() {
    let gate = tokio_util::sync::CancellationToken::new();
    let store = store().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let mut harness = Harness::on(
        store.clone(),
        vec![
            a_call_cut_by_an_interrupt(gate),
            tool_round(vec![call(
                "call-2",
                "enqueue_while_running",
                serde_json::json!({}),
            )]),
            text_round("read both"),
        ],
        vec![
            Arc::new(Echo),
            Arc::new(EnqueueWhileRunning {
                store: store.clone(),
                class: InboxClass::Steer,
                body: "and check the logs",
            }),
        ],
        Some(session),
    )
    .await;
    harness.stand.interrupt_after_first_row = Some((store, session));
    harness.turn(prompt("go")).await.expect("the turn ends");
    harness.assert_live_equals_stored().await;
    let result_ref = |call: &str| {
        harness
            .stand
            .published
            .iter()
            .find_map(|event| match event {
                Event::Part(PartEvent::Started {
                    part,
                    kind: PartKind::ToolResult { call: started },
                }) if started == call => Some(part.message),
                _ => None,
            })
    };
    let cut = result_ref("call-1").expect("the cut round's call started");
    let second = result_ref("call-2").expect("the second round's call started");
    assert_ne!(cut, second, "each round's results have a ref of their own");
    let results = harness
        .stand
        .recorded()
        .into_iter()
        .find(|recorded| {
            matches!(&recorded.row, Row::Message { body, .. }
            if body.content.iter().any(|block| matches!(block, ContentBlock::ToolResult { .. })))
        })
        .expect("the second round's results have a row")
        .clone();
    assert_eq!(results.preview, Some(Preview::Message(second)));
    assert!(
        matches!(&results.row, Row::Message { body, .. }
            if body.content.iter().any(|block| matches!(block, ContentBlock::Inbox { .. }))),
        "the row carries what arrived while the call ran"
    );
    assert!(
        harness
            .stand
            .dropped()
            .iter()
            .all(|part| part.message != second),
        "nothing of the second round is dropped"
    );
}

#[tokio::test(start_paused = true)]
async fn parts_of_an_attempt_an_interrupt_cut_with_nothing_kept_are_not_continued_under_its_ref() {
    let gate = tokio_util::sync::CancellationToken::new();
    let store = store().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let mut harness = Harness::on(
        store.clone(),
        vec![
            vec![
                MockEvent::ThinkingProgress {
                    estimated_tokens: Some(2),
                },
                MockEvent::Hold { gate },
            ],
            text_round("read it"),
        ],
        Vec::new(),
        Some(session),
    )
    .await;
    harness.stand.interrupt_after_first_row = Some((store, session));
    harness.turn(prompt("start")).await.expect("the turn ends");
    harness.assert_live_equals_stored().await;
    let published = &harness.stand.published;
    let cut = published
        .iter()
        .find_map(|event| match event {
            Event::Part(PartEvent::Started {
                part,
                kind: PartKind::Reasoning,
            }) => Some(part.message),
            _ => None,
        })
        .expect("the cut attempt's thought was shown");
    let reply = harness
        .stand
        .recorded()
        .into_iter()
        .rev()
        .find(|recorded| {
            matches!(&recorded.row, Row::Message { body, .. } if body.role == Role::Assistant)
        })
        .expect("the answer has a row")
        .clone();
    assert_ne!(
        reply.preview,
        Some(Preview::Message(cut)),
        "the answer after the interrupt stands under a ref of its own"
    );
    assert!(
        harness
            .stand
            .parts_under(cut)
            .iter()
            .any(|part| matches!(part, PartEvent::Dropped { .. })),
        "the cut attempt kept nothing, so what it showed is dropped at the turn's end"
    );
}

#[tokio::test(start_paused = true)]
async fn a_prompt_taken_back_offers_its_items_again_and_says_the_state_they_left() {
    let store = store().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let enqueued = store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                session,
                InboxClass::Followup,
                Some("test".to_string()),
                "check the deploy",
            )
            .expect("an item"),
        )
        .await
        .expect("enqueued");
    let item = store
        .inbox_store()
        .get(enqueued.id)
        .await
        .expect("read")
        .expect("the item");
    let mut harness = Harness::on(
        store,
        vec![vec![MockEvent::Fail {
            message: "the provider fell over".to_string(),
        }]],
        Vec::new(),
        Some(session),
    )
    .await;
    harness
        .turn(
            TurnInput::inbox(vec![item])
                .expect("an opening")
                .retaining(PromptRetention::Withdraw),
        )
        .await
        .expect_err("the turn fails");
    harness.assert_live_equals_stored().await;
    let states: Vec<Option<InboxState>> = harness
        .stand
        .published
        .iter()
        .filter_map(|event| match event {
            Event::Inbox(change) if change.item.id == enqueued.id => Some(change.was),
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        vec![Some(InboxState::Pending), Some(InboxState::Appended)],
        "the item is told appended with the prompt, then pending again with its withdrawal"
    );
}

#[tokio::test(start_paused = true)]
async fn a_reply_whose_stream_failed_has_its_parts_dropped_at_its_turns_end() {
    let mut harness = Harness::new(
        vec![vec![
            MockEvent::ThinkingProgress {
                estimated_tokens: Some(3),
            },
            MockEvent::Fail {
                message: "the provider fell over".to_string(),
            },
        ]],
        Vec::new(),
    )
    .await;
    harness
        .turn(prompt("go"))
        .await
        .expect_err("the turn fails");
    harness.assert_live_equals_stored().await;
    let published = &harness.stand.published;
    let started = published
        .iter()
        .find_map(|event| match event {
            Event::Part(PartEvent::Started { part, .. }) => Some(*part),
            _ => None,
        })
        .expect("the thought was shown");
    let dropped: Vec<PartRef> = published
        .iter()
        .filter_map(|event| match event {
            Event::Part(PartEvent::Dropped { part }) => Some(*part),
            _ => None,
        })
        .collect();
    assert_eq!(dropped, vec![started], "each part of it is dropped, once");
}

// The intake's rules, on rows written by hand.

/// A session with a turn on record, for rows written by hand.
async fn session_with_a_turn(store: &Store) -> (Uuid, Uuid) {
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let turn = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            session,
            turn,
            TurnSource::Client,
            Permission::Read,
            &start().to_rfc3339(),
        )
        .await
        .expect("a turn");
    (session, turn)
}

fn user(blocks: &[&str]) -> LogEvent {
    LogEvent::Append(Message {
        role: Role::User,
        content: blocks
            .iter()
            .map(|text| ContentBlock::Text {
                text: (*text).to_string(),
                provider_fields: None,
            })
            .collect(),
        provider_fields: None,
    })
}

fn taking_one_back() -> LogEvent {
    LogEvent::Repair {
        replaced_count: 1,
        messages: Vec::new(),
    }
}

/// The report of one row written by hand, which nothing was announced for.
fn wrote(session: Uuid, position: i64, takes_back: bool) -> Report {
    Report::Wrote(Written {
        session,
        rows: vec![WrittenRow {
            position: RowPosition(position),
            preview: None,
            takes_back,
        }],
        items: Vec::new(),
        tasks: Vec::new(),
    })
}

/// What `taken` publishes, said briefly: a row by its kind and position, anything else by its
/// kind.
fn said(taken: &[Taken]) -> Vec<String> {
    taken
        .iter()
        .filter_map(|taken| match taken {
            Taken::Publish(event) => Some(event_said(event)),
            Taken::Fact(_)
            | Taken::Ask(_)
            | Taken::Take(_)
            | Taken::Claim(_)
            | Taken::Task(_)
            | Taken::Run(_) => None,
        })
        .collect()
}

fn event_said(event: &Event) -> String {
    match event {
        Event::Recorded(recorded) => {
            let kind = match &recorded.row {
                Row::Message { .. } => "message",
                Row::Compaction { .. } => "compaction",
                Row::CompactionFailed { .. } => "compaction failed",
                Row::Rewind { .. } => "rewind",
                Row::Join { .. } => "join",
            };
            format!("{kind} {}", recorded.position.0)
        }
        Event::HistoryChanged { position, because } => {
            format!("history changed {} {because:?}", position.0)
        }
        Event::Part(part) => {
            let PartRef { message, index, .. } = part_of(part);
            let kind = match part {
                PartEvent::Started { .. } => "started",
                PartEvent::Delta { .. } => "delta",
                PartEvent::Completed { .. } => "completed",
                PartEvent::Dropped { .. } => "dropped",
            };
            format!("{kind} {}.{index}", message.0)
        }
        other => format!("{other:?}")
            .split(['(', ' ', '{'])
            .next()
            .unwrap_or_default()
            .to_string(),
    }
}

async fn save(store: &Store, session: Uuid, event: &LogEvent, turn: Option<Uuid>) -> i64 {
    store
        .save_event_marking_inbox(session, event, &[], turn)
        .await
        .expect("saved")
        .0
}

#[tokio::test(start_paused = true)]
async fn an_intake_opened_on_a_log_ending_in_an_empty_repair_publishes_the_join_it_becomes() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let prompt = save(&store, session, &user(&["look"]), Some(turn)).await;
    let repair = save(&store, session, &taking_one_back(), Some(turn)).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let joined = save(&store, session, &user(&["look", "and this"]), Some(turn)).await;
    let taken = intake.take(wrote(session, joined, false)).await;
    assert_eq!(said(&taken), vec![
        format!("join {repair}"),
        format!("message {joined}")
    ]);
    let Some(Event::Recorded(Recorded {
        row: Row::Join { rows },
        ..
    })) = taken.first().and_then(published_of)
    else {
        panic!("{taken:?}");
    };
    assert_eq!(rows, &vec![RowPosition(prompt)..=RowPosition(prompt)]);
}

#[tokio::test(start_paused = true)]
async fn a_repair_at_the_end_of_a_write_is_read_again_with_the_row_after_it() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let prompt = save(&store, session, &user(&["look"]), Some(turn)).await;
    assert_eq!(
        said(&intake.take(wrote(session, prompt, false)).await),
        vec![format!("message {prompt}")]
    );
    let repair = save(&store, session, &taking_one_back(), Some(turn)).await;
    assert!(
        said(&intake.take(wrote(session, repair, true)).await).is_empty(),
        "a repair that took its prompt back says nothing until the row after it"
    );
    let joined = save(&store, session, &user(&["look", "and this"]), Some(turn)).await;
    assert_eq!(
        said(&intake.take(wrote(session, joined, false)).await),
        vec![format!("join {repair}"), format!("message {joined}")]
    );
}

#[tokio::test(start_paused = true)]
async fn a_row_published_that_the_row_after_it_changes_says_history_changed() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let prompt = save(&store, session, &user(&["look"]), Some(turn)).await;
    intake.take(wrote(session, prompt, false)).await;
    // Written between turns, the repair is a rewind as soon as it is written.
    let rewind = save(&store, session, &taking_one_back(), None).await;
    assert_eq!(
        said(&intake.take(wrote(session, rewind, true)).await),
        vec![
            format!("rewind {rewind}"),
            format!("history changed {rewind} Rewound")
        ]
    );
    let joined = save(&store, session, &user(&["look", "and this"]), Some(turn)).await;
    assert_eq!(
        said(&intake.take(wrote(session, joined, false)).await),
        vec![
            format!("history changed {rewind} Resettled"),
            format!("message {joined}")
        ],
        "the rewind brought straight back is a join now, which its row's earlier event cannot say"
    );
}

#[tokio::test(start_paused = true)]
async fn the_read_back_stops_at_the_last_position_reported() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let first = save(&store, session, &user(&["one"]), Some(turn)).await;
    let second = save(
        &store,
        session,
        &LogEvent::Append(Message::assistant_text("two")),
        Some(turn),
    )
    .await;
    assert_eq!(
        said(&intake.take(wrote(session, first, false)).await),
        vec![format!("message {first}")],
        "a row written since the report is the next report's, whose parts may not be out yet"
    );
    assert_eq!(
        said(&intake.take(wrote(session, second, false)).await),
        vec![format!("message {second}")]
    );
}

#[tokio::test(start_paused = true)]
async fn a_message_no_row_came_for_has_each_part_dropped_once_at_its_turns_end() {
    let store = store().await;
    let mut intake = Intake::open(store, None).await.expect("the intake opens");
    let part = |index: usize| PartRef {
        turn_id: None,
        message: MessageRef(3),
        index,
    };
    for event in [
        PartEvent::Started {
            part: part(0),
            kind: PartKind::Reasoning,
        },
        PartEvent::Completed {
            part: part(0),
            block: Box::new(ContentBlock::reasoning("so", None)),
            live: None,
        },
        PartEvent::Started {
            part: part(1),
            kind: PartKind::ToolUse {
                call: "call-1".to_string(),
                name: "echo".to_string(),
            },
        },
        PartEvent::Dropped { part: part(1) },
    ] {
        intake.take(Report::event(Event::Part(event))).await;
    }
    let dropped: Vec<String> = intake.finish_turn().await.iter().map(event_said).collect();
    assert_eq!(dropped, vec!["dropped 3.0"]);
    assert!(intake.finish_turn().await.is_empty(), "and only once");
}

#[tokio::test(start_paused = true)]
async fn a_turn_sweep_that_deleted_rows_says_history_changed_at_the_logs_end() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let end = save(&store, session, &user(&["one"]), Some(turn)).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    assert_eq!(said(&intake.take(Report::Swept { session }).await), vec![
        format!("history changed {end} Swept")
    ]);
    let (sink, mut reports) = Sink::for_test(store.clone(), Arc::new(AtomicBool::new(false)));
    sink.sweep_expired_turns(session, start() - chrono::Duration::days(1))
        .await
        .expect("the sweep runs");
    assert!(
        reports.try_recv().is_err(),
        "a sweep that deleted nothing changes no history"
    );
}

/// A compaction's write reports every row it wrote, each at its own position: the boundary, the
/// copies, and the repair the store writes after them when the view had rewritten a kept message,
/// so the report ends where the log does.
#[tokio::test(start_paused = true)]
async fn a_compaction_s_report_names_every_row_it_wrote_the_repair_included() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    save(&store, session, &user(&["look"]), Some(turn)).await;
    // The view rewrites the prompt in place, as a degrade or a redaction does.
    let rewritten = Message::user("look, as the view rewrote it");
    save(
        &store,
        session,
        &LogEvent::Repair {
            replaced_count: 1,
            messages: vec![rewritten.clone()],
        },
        Some(turn),
    )
    .await;
    let boundary = LogEvent::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 1,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    let (sink, mut reports) = Sink::for_test(store.clone(), Arc::new(AtomicBool::new(false)));

    let written = sink
        .save_compaction(session, &boundary, &[rewritten], &[], Some(turn))
        .await
        .expect("the compaction is written");

    let repair = written
        .repair
        .expect("the view had rewritten the kept message");
    let mut reported = Vec::new();
    while let Ok(report) = reports.try_recv() {
        if let Report::Wrote(Written { rows, .. }) = report {
            reported.extend(rows.iter().map(|row| row.position.0));
        }
    }
    assert_eq!(reported, [written.boundary, written.copies[0], repair]);
    let end = store
        .last_log_row(session)
        .await
        .expect("the log's end")
        .expect("a row");
    assert_eq!(reported.last(), Some(&end));
}

/// A write that delivers a background task's outcome reports the task as the write left it,
/// through each door that writes the conversation, and the session's side hands it over ahead of
/// the rows the write wrote: the session tells every change of a task's row, and tells this one
/// before the row that reports the task is published.
#[tokio::test(start_paused = true)]
async fn a_write_reports_each_task_it_delivered_ahead_of_its_rows() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let mut tasks = Vec::new();
    for label in ["one row", "a round", "a compaction"] {
        let task = meka_store::background::testing::task_fixture(&store, session, label).await;
        store
            .background_store()
            .finish_background_task(&task.id, TaskStatus::Completed, None, None)
            .await
            .expect("finished");
        tasks.push(task.id);
    }
    let boundary = LogEvent::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 2,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    let (sink, mut reports) = Sink::for_test(store.clone(), Arc::new(AtomicBool::new(false)));
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");

    sink.save_event(
        session,
        &user(&["the first report"]),
        &[],
        &tasks[..1],
        Some(turn),
    )
    .await
    .expect("one row");
    sink.save_events(
        session,
        vec![user(&["the second report"]).into()],
        &[],
        &tasks[1..2],
        Some(turn),
    )
    .await
    .expect("a round");
    sink.save_compaction(session, &boundary, &[], &tasks[2..], Some(turn))
        .await
        .expect("a compaction");

    let mut told = Vec::new();
    while let Ok(report) = reports.try_recv() {
        let taken = intake.take(report).await;
        let delivered: Vec<(String, bool)> = taken
            .iter()
            .filter_map(|taken| match taken {
                Taken::Task(task) => Some((task.id.clone(), task.delivered_at.is_some())),
                _ => None,
            })
            .collect();
        let first_row = taken
            .iter()
            .position(|taken| matches!(taken, Taken::Publish(_)))
            .expect("the write's row is published");
        let last_task = taken
            .iter()
            .rposition(|taken| matches!(taken, Taken::Task(_)))
            .expect("the write's task is handed over");
        assert!(last_task < first_row, "ahead of the rows: {taken:?}");
        told.extend(delivered);
    }
    assert_eq!(
        told,
        tasks
            .iter()
            .map(|task| (task.clone(), true))
            .collect::<Vec<_>>(),
        "each told once, as delivered"
    );
}

/// A delivery reported without its rows, as a compaction reports one whose rows cannot be paired
/// with what it kept: the session's side hands over each task the report names, and the rows the
/// report left out are read back and published by the next write's report, behind them.
#[tokio::test(start_paused = true)]
async fn a_delivery_reported_without_its_rows_is_handed_over_and_its_rows_read_back_by_the_next_write()
 {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let task = meka_store::background::testing::task_fixture(&store, session, "a build").await;
    store
        .background_store()
        .finish_background_task(&task.id, TaskStatus::Completed, None, None)
        .await
        .expect("finished");
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    // The write the unpaired branch stands behind: made on the store, reported as a delivery
    // alone.
    let boundary = LogEvent::CompactBoundary {
        summary: Message::user("the summary"),
        replaced_count: 0,
        record: meka_base::conversation::CompactionRecord::for_test(),
        loaded_tools_snapshot: Default::default(),
        checklist_snapshot: Default::default(),
    };
    let (rows, delivered) = store
        .save_compaction_carrying(
            session,
            &boundary,
            &[],
            std::slice::from_ref(&task.id),
            Some(turn),
        )
        .await
        .expect("the compaction is written");
    assert_eq!(delivered.len(), 1, "the write delivered the task");
    let taken = intake.take(Report::Delivered { tasks: delivered }).await;
    assert!(
        matches!(taken.as_slice(), [Taken::Task(told)] if told.id == task.id
            && told.delivered_at.is_some()),
        "the task is handed to the session, as delivered: {taken:?}"
    );
    // The next write's report reads the unreported row back.
    let (sink, mut reports) = Sink::for_test(store.clone(), Arc::new(AtomicBool::new(false)));
    sink.save_event(session, &user(&["after it"]), &[], &[], Some(turn))
        .await
        .expect("one row");
    let mut published = Vec::new();
    while let Ok(report) = reports.try_recv() {
        for taken in intake.take(report).await {
            if let Taken::Publish(event) = taken
                && let Event::Recorded(recorded) = &*event
            {
                published.push(recorded.position.0);
            }
        }
    }
    assert!(
        published.contains(&rows.boundary),
        "the compaction's row is published by the next write's read back: {published:?}"
    );
}

/// An agent that reads its session again and drops a call a crash left unanswered writes the
/// repair through its journal, so its sink reports the row as it reports every other.
#[tokio::test(start_paused = true)]
async fn a_read_that_drops_a_call_left_unanswered_reports_its_repair() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    save(&store, session, &user(&["run it"]), Some(turn)).await;
    let unanswered = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: "call-1".to_string(),
            name: "shell_execute".to_string(),
            input: serde_json::json!({"command": "true"}),
            unparsed: None,
            provider_fields: None,
        }],
        provider_fields: None,
    };
    save(&store, session, &LogEvent::Append(unanswered), Some(turn)).await;
    let provider = Arc::new(MockProvider::from_rounds(Vec::new()));
    let agent = build_test_agent(
        provider,
        meka_tools::ToolRegistry::for_test(Vec::new()),
        &store,
    );
    agent.cells().session_id.set(session);
    let (sink, mut reports) = Sink::for_test(store.clone(), Arc::new(AtomicBool::new(false)));
    let agent = agent.with_journal_for_test(sink);

    let conversation = agent
        .load_conversation(session)
        .await
        .expect("the conversation");

    assert_eq!(conversation.len(), 1, "the call is dropped");
    let mut reported = Vec::new();
    while let Ok(report) = reports.try_recv() {
        if let Report::Wrote(Written { rows, .. }) = report {
            reported.extend(rows.iter().map(|row| row.position.0));
        }
    }
    let end = store
        .last_log_row(session)
        .await
        .expect("the log's end")
        .expect("a row");
    assert_eq!(reported, [end], "the repair's row");
}

#[tokio::test(start_paused = true)]
async fn an_intake_opened_on_a_log_ending_in_a_rewind_publishes_no_second_rewind() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    save(&store, session, &user(&["look"]), Some(turn)).await;
    save(&store, session, &taking_one_back(), None).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let next = save(&store, session, &user(&["something else"]), Some(turn)).await;
    assert_eq!(
        said(&intake.take(wrote(session, next, false)).await),
        vec![format!("message {next}")],
        "the rewind was published before the log was opened again"
    );
}

#[tokio::test(start_paused = true)]
async fn an_intake_opened_on_a_rewind_the_next_row_makes_a_join_says_history_changed() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    save(&store, session, &user(&["look"]), Some(turn)).await;
    let rewind = save(&store, session, &taking_one_back(), None).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let joined = save(&store, session, &user(&["look", "and this"]), Some(turn)).await;
    assert_eq!(
        said(&intake.take(wrote(session, joined, false)).await),
        vec![
            format!("history changed {rewind} Resettled"),
            format!("message {joined}")
        ]
    );
}

/// Make every read of the session's rows fail until [`restore_reads`], by moving the table
/// they are read from.
async fn break_reads(store: &Store) {
    store
        .run_sql_for_test("ALTER TABLE messages RENAME TO messages_moved")
        .await;
}

async fn restore_reads(store: &Store) {
    store
        .run_sql_for_test("ALTER TABLE messages_moved RENAME TO messages")
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_turns_last_write_that_failed_to_read_back_is_read_again_at_its_end() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let last = save(&store, session, &user(&["one"]), Some(turn)).await;
    break_reads(&store).await;
    assert!(said(&intake.take(wrote(session, last, false)).await).is_empty());
    restore_reads(&store).await;
    let ended: Vec<String> = intake.finish_turn().await.iter().map(event_said).collect();
    assert_eq!(ended, vec![format!("message {last}")]);
}

#[tokio::test(start_paused = true)]
async fn rows_that_failed_to_read_back_twice_are_given_up_at_the_turns_end() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let last = save(&store, session, &user(&["one"]), Some(turn)).await;
    break_reads(&store).await;
    intake.take(wrote(session, last, false)).await;
    let ended: Vec<String> = intake.finish_turn().await.iter().map(event_said).collect();
    assert_eq!(
        ended,
        vec![format!("history changed {last} Unread")],
        "history holds what could not be read back, and says so"
    );
    restore_reads(&store).await;
    let next = save(&store, session, &user(&["two"]), Some(turn)).await;
    assert_eq!(
        said(&intake.take(wrote(session, next, false)).await),
        vec![format!("message {next}")],
        "nothing of a turn that ended is published after its end"
    );
}

#[tokio::test(start_paused = true)]
async fn a_write_of_more_rows_than_one_read_holds_is_read_back_whole() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let mut intake = Intake::open(store.clone(), Some(session))
        .await
        .expect("the intake opens");
    let count = READ_BACK_ENTRIES + 6;
    let positions = store
        .save_events_atomic_marking_inbox(
            session,
            (0..count)
                .map(|row| user(&[&format!("row {row}")]))
                .collect::<Vec<_>>(),
            &[],
            Some(turn),
        )
        .await
        .expect("written")
        .0;
    let report = Report::Wrote(Written {
        session,
        rows: positions
            .iter()
            .map(|position| WrittenRow {
                position: RowPosition(*position),
                preview: None,
                takes_back: false,
            })
            .collect(),
        items: Vec::new(),
        tasks: Vec::new(),
    });
    assert_eq!(said(&intake.take(report).await).len(), count);
}
// What each of the engine's events becomes.

/// What a sink on a store of its own reports for `events`, emitted in order.
async fn emitted(events: Vec<EngineEvent>) -> Vec<Report> {
    let (sink, mut reports) = Sink::for_test(store().await, Arc::new(AtomicBool::new(false)));
    for event in events {
        sink.emit(event).await;
    }
    std::iter::from_fn(|| reports.try_recv().ok()).collect()
}

/// `reports`, said briefly.
fn reported(reports: &[Report]) -> Vec<String> {
    reports
        .iter()
        .map(|report| match report {
            Report::Event(event) => event_said(event),
            Report::Fact(fact) => format!(
                "fact {}",
                format!("{fact:?}")
                    .split([' ', '(', '{'])
                    .next()
                    .unwrap_or_default()
            ),
            Report::Items { items } => format!("items {}", items.len()),
            Report::Wrote(written) => format!("wrote {}", written.rows.len()),
            Report::SessionCreated { .. } => "session created".to_string(),
            Report::Swept { .. } => "swept".to_string(),
            Report::Asked(_) => "asked".to_string(),
            Report::Take(_) => "take".to_string(),
            Report::Claim(_) => "claim".to_string(),
            Report::Delivered { .. } => "delivered".to_string(),
            Report::Run(_) => "run".to_string(),
        })
        .collect()
}

fn usage() -> meka_base::stats::TokenUsage {
    meka_base::stats::TokenUsage::default()
}

#[tokio::test(start_paused = true)]
async fn the_engines_turn_and_session_events_are_handed_to_the_session_as_they_are() {
    let turn_id = Uuid::new_v4();
    let reports = emitted(vec![
        EngineEvent::SessionStarted { id: Uuid::new_v4() },
        EngineEvent::TurnStarted { turn_id },
        EngineEvent::TurnOpened {
            permission: Permission::Read,
        },
        EngineEvent::TokenUsage(usage()),
        EngineEvent::TurnFinished,
        EngineEvent::TurnEnded {
            turn_id,
            ending: TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
        },
        EngineEvent::PromptWithdrawn,
    ])
    .await;
    assert_eq!(reported(&reports), vec![
        "fact SessionStarted",
        "fact TurnStarted",
        "fact TurnOpened",
        "fact TokenUsage",
        "fact TurnFinished",
        "fact TurnEnded",
        "fact PromptWithdrawn",
    ]);
}

#[tokio::test(start_paused = true)]
async fn streamed_words_are_one_text_part_started_once_and_never_completed() {
    let reports = emitted(vec![
        EngineEvent::AssistantTextDelta("the ".to_string()),
        EngineEvent::AssistantTextDelta("answer".to_string()),
    ])
    .await;
    assert_eq!(reported(&reports), vec![
        "started 1.0",
        "delta 1.0",
        "delta 1.0"
    ]);
    assert!(matches!(
        event_of(&reports[0]),
        Some(Event::Part(PartEvent::Started {
            kind: PartKind::Text,
            ..
        }))
    ));
}

#[tokio::test(start_paused = true)]
async fn reasoning_streams_into_one_part_its_block_completes() {
    let reports = emitted(vec![
        EngineEvent::ThinkingProgress {
            estimated_tokens: Some(4),
        },
        EngineEvent::ThinkingDelta("weighing".to_string()),
        EngineEvent::ThinkingBlock {
            content: "weighing".to_string(),
        },
        EngineEvent::AssistantTextDelta("so".to_string()),
    ])
    .await;
    assert_eq!(reported(&reports), vec![
        "started 1.0",
        "delta 1.0",
        "delta 1.0",
        "completed 1.0",
        "started 1.1",
        "delta 1.1"
    ]);
    assert!(matches!(
        event_of(&reports[1]),
        Some(Event::Part(PartEvent::Delta {
            delta: PartDelta::ReasoningEstimate(Some(4)),
            ..
        }))
    ));
    assert!(
        matches!(event_of(&reports[3]), Some(Event::Part(PartEvent::Completed { block, .. }))
        if matches!(&**block, ContentBlock::Thinking { parts, opaque: None, .. } if parts[0].text == "weighing"))
    );
}

#[tokio::test(start_paused = true)]
async fn a_thought_that_ends_never_ends_its_replys_message() {
    let reports = emitted(vec![
        EngineEvent::ThinkingProgress {
            estimated_tokens: None,
        },
        EngineEvent::ThinkingEnded,
        EngineEvent::AssistantTextDelta("the answer".to_string()),
    ])
    .await;
    assert_eq!(
        reported(&reports),
        vec![
            "started 1.0",
            "delta 1.0",
            "completed 1.0",
            "started 1.1",
            "delta 1.1",
        ],
        "a thought with no text shown is the reply's, as its row holds it"
    );
}

#[tokio::test(start_paused = true)]
async fn a_turns_end_ends_its_replys_message() {
    let reports = emitted(vec![
        EngineEvent::AssistantTextDelta("cut short".to_string()),
        EngineEvent::TurnEnded {
            turn_id: Uuid::new_v4(),
            ending: TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
        },
        EngineEvent::AssistantTextDelta("another".to_string()),
    ])
    .await;
    assert_eq!(reported(&reports), vec![
        "started 1.0",
        "delta 1.0",
        "fact TurnEnded",
        "started 2.0",
        "delta 2.0"
    ]);
}

#[tokio::test(start_paused = true)]
async fn redacted_thinking_is_one_completed_part() {
    let reports = emitted(vec![EngineEvent::RedactedThinking]).await;
    assert_eq!(reported(&reports), vec!["completed 1.0"]);
    assert!(
        matches!(event_of(&reports[0]), Some(Event::Part(PartEvent::Completed { block, .. }))
        if matches!(**block, ContentBlock::RedactedThinking { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn a_call_is_its_use_in_the_reply_and_its_result_in_the_message_after() {
    let reports = emitted(vec![
        EngineEvent::ToolCallComposing {
            id: "call-1".to_string(),
            name: "shell_execute".to_string(),
        },
        EngineEvent::ToolCallStarted {
            id: "call-1".to_string(),
            name: "shell_execute".to_string(),
            input: serde_json::json!({"command": "make"}),
            display_summary: Some("make".to_string()),
            unparsed: None,
        },
        EngineEvent::ToolCallOutputDelta {
            id: "call-1".to_string(),
            chunk: "building".to_string(),
        },
        EngineEvent::McpProgress(ProgressUpdate {
            server_name: "exa".to_string(),
            tool_name: "search".to_string(),
            tool_use_id: "call-1".to_string(),
            progress: 1.0,
            total: Some(2.0),
            message: None,
        }),
        EngineEvent::SubAgentActivity {
            tool_call_id: "call-1".to_string(),
            summary: "reading".to_string(),
        },
        EngineEvent::ToolCallCompleted {
            id: "call-1".to_string(),
            name: "shell_execute".to_string(),
            is_error: false,
            content: Vec::new(),
            metadata: Some(ToolOutputMetadata::CommandExit {
                exit_code: Some(0),
                signal: None,
                reason: None,
                closing: None,
            }),
            display: None,
        },
    ])
    .await;
    assert_eq!(reported(&reports), vec![
        "started 1.0",
        "completed 1.0",
        "started 2.0",
        "delta 2.0",
        "delta 2.0",
        "delta 2.0",
        "completed 2.0"
    ]);
    assert!(matches!(
        event_of(&reports[1]),
        Some(Event::Part(PartEvent::Completed {
            live: Some(LiveExtras::ToolUse {
                display_summary: Some(_)
            }),
            ..
        }))
    ));
    assert!(
        matches!(event_of(&reports[2]), Some(Event::Part(PartEvent::Started {
        kind: PartKind::ToolResult { call },
        ..
    })) if call == "call-1")
    );
    let deltas: Vec<&PartDelta> = reports[3..6]
        .iter()
        .filter_map(|report| match report {
            Report::Event(event) => match &**event {
                Event::Part(PartEvent::Delta { delta, .. }) => Some(delta),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert!(matches!(deltas.as_slice(), [
        PartDelta::Output(_),
        PartDelta::Progress { .. },
        PartDelta::Activity(_)
    ]));
    assert!(matches!(
        event_of(&reports[6]),
        Some(Event::Part(PartEvent::Completed {
            live: Some(LiveExtras::ToolResult(_)),
            ..
        }))
    ));
}

#[tokio::test(start_paused = true)]
async fn a_call_nothing_will_run_has_both_its_parts_dropped() {
    let reports = emitted(vec![
        EngineEvent::ToolCallStarted {
            id: "call-1".to_string(),
            name: "echo".to_string(),
            input: serde_json::json!({}),
            display_summary: None,
            unparsed: None,
        },
        EngineEvent::ToolCallDropped {
            id: "call-1".to_string(),
            started: true,
        },
    ])
    .await;
    assert_eq!(reported(&reports), vec![
        "completed 1.0",
        "started 2.0",
        "dropped 1.0",
        "dropped 2.0"
    ]);
}

/// A call to a command that streams, as the engine starts it.
fn command_started(id: &str) -> EngineEvent {
    EngineEvent::ToolCallStarted {
        id: id.to_string(),
        name: "shell_execute".to_string(),
        input: serde_json::json!({"command": "make"}),
        display_summary: None,
        unparsed: None,
    }
}

fn output_of(id: &str, chunk: &str) -> EngineEvent {
    EngineEvent::ToolCallOutputDelta {
        id: id.to_string(),
        chunk: chunk.to_string(),
    }
}

/// What `reports` say of the commands' output and their results: each output event as its call's
/// id and its text, each result as its call's id alone, in the order sent.
fn outputs(reports: &[Report]) -> Vec<(String, Option<String>)> {
    let mut calls = HashMap::new();
    let mut said = Vec::new();
    for report in reports {
        match event_of(report) {
            Some(Event::Part(PartEvent::Started {
                part,
                kind: PartKind::ToolResult { call },
            })) => {
                calls.insert(*part, call.clone());
            }
            Some(Event::Part(PartEvent::Delta {
                part,
                delta: PartDelta::Output(text),
            })) => said.push((calls[part].clone(), Some(text.clone()))),
            Some(Event::Part(PartEvent::Completed { part, .. })) if calls.contains_key(part) => {
                said.push((calls[part].clone(), None));
            }
            _ => {}
        }
    }
    said
}

/// A running command's output is coalesced per call: its first chunk at once, then one event at
/// most each interval. What arrives inside an interval is held and told when the interval ends,
/// whether or not the command prints again, since the last lines before a long silent step are the
/// ones a person is waiting on, and so is what a later interval holds; what is still held when the
/// call ends goes just ahead of its result. Each call is held apart.
#[tokio::test(start_paused = true)]
async fn a_command_s_output_is_coalesced_per_call_and_told_as_each_interval_ends() {
    let (sink, mut reports) = Sink::for_test(store().await, Arc::new(AtomicBool::new(false)));
    let moment = std::time::Duration::from_millis(1);
    let mut seen: Vec<Report> = Vec::new();
    let said = |call: &str, text: Option<&str>| (call.to_string(), text.map(str::to_string));
    sink.emit(command_started("one")).await;
    sink.emit(command_started("two")).await;
    sink.emit(output_of("one", "a")).await;
    sink.emit(output_of("one", "b")).await;
    sink.emit(output_of("two", "x")).await;
    tokio::time::sleep(OUTPUT_INTERVAL - moment).await;
    sink.emit(output_of("one", "c")).await;
    seen.extend(std::iter::from_fn(|| reports.try_recv().ok()));
    assert_eq!(outputs(&seen), [
        said("one", Some("a")),
        said("two", Some("x"))
    ]);

    // The command prints nothing more: a moment past the interval's end, what it held was told.
    tokio::time::sleep(moment * 2).await;
    seen.extend(std::iter::from_fn(|| reports.try_recv().ok()));
    assert_eq!(outputs(&seen).last(), Some(&said("one", Some("bc"))));

    // And again for what the next interval holds.
    sink.emit(output_of("one", "d")).await;
    tokio::time::sleep(OUTPUT_INTERVAL).await;
    seen.extend(std::iter::from_fn(|| reports.try_recv().ok()));
    assert_eq!(outputs(&seen).last(), Some(&said("one", Some("d"))));

    sink.emit(output_of("one", "e")).await;
    sink.emit(EngineEvent::ToolCallCompleted {
        id: "one".to_string(),
        name: "shell_execute".to_string(),
        is_error: false,
        content: Vec::new(),
        metadata: None,
        display: None,
    })
    .await;
    tokio::time::sleep(OUTPUT_INTERVAL * 4).await;
    seen.extend(std::iter::from_fn(|| reports.try_recv().ok()));
    assert_eq!(outputs(&seen), [
        said("one", Some("a")),
        said("two", Some("x")),
        said("one", Some("bc")),
        said("one", Some("d")),
        said("one", Some("e")),
        said("one", None),
    ]);
}

/// No two events of one call's output are closer than the interval: while a send waits for the
/// interval's end, every chunk is held for it, one that arrives as the interval ends included, and
/// that send tells them together. A chunk held after it begins a wait of its own, and one that
/// arrives with no interval running is told at once.
#[test]
fn output_is_held_for_the_send_that_waits_for_its_interval_s_end() {
    let began = tokio::time::Instant::now();
    let at = |millis: u64| began + std::time::Duration::from_millis(millis);
    let interval = u64::try_from(OUTPUT_INTERVAL.as_millis()).expect("milliseconds");
    let mut drafts = Drafts::default();
    let texts = |reports: Vec<Report>| -> Vec<String> {
        reports
            .iter()
            .filter_map(|report| match event_of(report) {
                Some(Event::Part(PartEvent::Delta {
                    delta: PartDelta::Output(text),
                    ..
                })) => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    let output = |drafts: &mut Drafts, text: &str, millis: u64| {
        let (reports, due) = drafts.translate(output_of("one", text), at(millis));
        (texts(reports), due)
    };
    drafts.translate(command_started("one"), at(0));
    assert_eq!(output(&mut drafts, "a", 0), (vec!["a".to_string()], None));
    let waits_until = |millis: u64| Some(("one".to_string(), at(millis)));
    assert_eq!(
        output(&mut drafts, "b", 10),
        (vec![], waits_until(interval))
    );
    assert_eq!(output(&mut drafts, "c", interval), (vec![], None));
    let told = drafts.take_held_output("one", at(interval));
    assert_eq!(texts(told.into_iter().collect()), ["bc"]);
    assert!(drafts.take_held_output("one", at(interval)).is_none());

    assert_eq!(
        output(&mut drafts, "d", interval + 10),
        (vec![], waits_until(interval * 2))
    );
    let told = drafts.take_held_output("one", at(interval * 2));
    assert_eq!(texts(told.into_iter().collect()), ["d"]);
    assert_eq!(
        output(&mut drafts, "e", interval * 4),
        (vec!["e".to_string()], None)
    );
}

/// The output held for a call that is dropped is dropped with it: nothing of it is sent, then or
/// when the interval it was held for ends.
#[tokio::test(start_paused = true)]
async fn a_dropped_call_drops_the_output_held_for_it() {
    let (sink, mut reports) = Sink::for_test(store().await, Arc::new(AtomicBool::new(false)));
    for event in [
        command_started("one"),
        output_of("one", "a"),
        output_of("one", "b"),
        EngineEvent::ToolCallDropped {
            id: "one".to_string(),
            started: true,
        },
    ] {
        sink.emit(event).await;
    }
    tokio::time::sleep(OUTPUT_INTERVAL * 2).await;
    let reports: Vec<Report> = std::iter::from_fn(|| reports.try_recv().ok()).collect();
    assert_eq!(outputs(&reports), [(
        "one".to_string(),
        Some("a".to_string())
    )]);
    assert_eq!(
        reported(&reports).last().map(String::as_str),
        Some("dropped 2.0")
    );
}

#[tokio::test(start_paused = true)]
async fn progress_for_a_call_whose_result_completed_publishes_nothing() {
    let reports = emitted(vec![
        EngineEvent::ToolCallStarted {
            id: "call-1".to_string(),
            name: "echo".to_string(),
            input: serde_json::json!({}),
            display_summary: None,
            unparsed: None,
        },
        EngineEvent::ToolCallCompleted {
            id: "call-1".to_string(),
            name: "echo".to_string(),
            is_error: false,
            content: Vec::new(),
            metadata: None,
            display: None,
        },
        EngineEvent::McpProgress(ProgressUpdate {
            server_name: "exa".to_string(),
            tool_name: "search".to_string(),
            tool_use_id: "call-1".to_string(),
            progress: 2.0,
            total: Some(2.0),
            message: None,
        }),
        EngineEvent::ToolCallOutputDelta {
            id: "call-1".to_string(),
            chunk: "late".to_string(),
        },
        EngineEvent::SubAgentActivity {
            tool_call_id: "call-1".to_string(),
            summary: "late".to_string(),
        },
    ])
    .await;
    assert_eq!(
        reported(&reports),
        vec!["completed 1.0", "started 2.0", "completed 2.0"],
        "what arrives for a call after its result is no part of anything"
    );
}

/// Output of a call the sink never saw start, before any call starts or beside one that runs, is
/// no part of anything: nothing is published for it, and the running call's output goes on.
#[tokio::test(start_paused = true)]
async fn output_of_a_call_never_started_publishes_nothing() {
    let reports = emitted(vec![
        output_of("unknown", "before"),
        command_started("one"),
        output_of("unknown", "beside"),
        output_of("one", "live"),
    ])
    .await;
    assert_eq!(
        reported(&reports),
        vec!["completed 1.0", "started 2.0", "delta 2.0"],
        "output of a call the sink never saw start is no part of anything"
    );
    assert_eq!(outputs(&reports), [(
        "one".to_string(),
        Some("live".to_string())
    )]);
}

#[tokio::test(start_paused = true)]
async fn a_user_role_message_announces_nothing_and_its_row_stands_under_no_preview() {
    let store = store().await;
    let (session, turn) = session_with_a_turn(&store).await;
    let (sink, mut reports) = Sink::for_test(store.clone(), Arc::new(AtomicBool::new(false)));
    let nudge = Message {
        role: Role::User,
        content: vec![ContentBlock::Nudge {
            kind: NudgeKind::Checklist,
            text: "items are open".to_string(),
        }],
        provider_fields: None,
    };
    sink.emit(EngineEvent::AssistantTextDelta("so far".to_string()))
        .await;
    sink.save_events(
        session,
        vec![
            LogEvent::Append(Message::assistant_text("so far")).into(),
            LogEvent::Append(nudge.clone()).into(),
        ],
        &[],
        &[],
        Some(turn),
    )
    .await
    .expect("written");
    for event in [
        EngineEvent::Nudged {
            kind: NudgeKind::Checklist,
            text: "items are open".to_string(),
        },
        EngineEvent::MessageAppended {
            message: nudge,
            outcomes: Vec::new(),
            late: Vec::new(),
        },
        EngineEvent::BackgroundReported {
            tasks: Vec::new(),
            text: "finished".to_string(),
        },
        EngineEvent::InboxAppended {
            blocks: Vec::new(),
            late: Vec::new(),
        },
    ] {
        sink.emit(event).await;
    }
    let reports: Vec<Report> = std::iter::from_fn(|| reports.try_recv().ok()).collect();
    assert_eq!(reported(&reports), vec![
        "started 1.0",
        "delta 1.0",
        "wrote 2"
    ]);
    let Report::Wrote(written) = &reports[2] else {
        panic!("{reports:?}");
    };
    let previews: Vec<Option<Preview>> =
        written.rows.iter().map(|row| row.preview.clone()).collect();
    assert_eq!(previews, vec![Some(Preview::Message(MessageRef(1))), None]);
}

#[tokio::test(start_paused = true)]
async fn the_sink_tells_the_engine_whether_reasoning_is_shown() {
    let shows_reasoning = Arc::new(AtomicBool::new(false));
    let (sink, _reports) = Sink::for_test(store().await, Arc::clone(&shows_reasoning));
    assert!(sink.may_retry_silently());
    shows_reasoning.store(true, Ordering::SeqCst);
    assert!(!sink.may_retry_silently());
}

#[tokio::test(start_paused = true)]
async fn what_says_something_of_the_session_is_published_as_it_is() {
    let reports = emitted(vec![
        EngineEvent::ChecklistUpdated { items: Vec::new() },
        EngineEvent::ContextMeasured { used: 5, window: 0 },
        EngineEvent::ContextMeasured {
            used: 5,
            window: 100,
        },
        EngineEvent::Notice(meka_base::ports::Notice::info("hello")),
        EngineEvent::Notice(meka_base::ports::Notice {
            redaction: Some(meka_base::stats::Redaction {
                images: 1,
                bytes: 10,
                positions: Vec::new(),
            }),
            ..meka_base::ports::Notice::warn("an image was left out")
        }),
    ])
    .await;
    let events: Vec<&Event> = reports
        .iter()
        .filter_map(|report| match report {
            Report::Event(event) => Some(&**event),
            _ => None,
        })
        .collect();
    assert!(
        matches!(events.as_slice(), [
            Event::Checklist(_),
            Event::Context {
                used: 5,
                window: None
            },
            Event::Context {
                used: 5,
                window: Some(100)
            },
            Event::Notice(Notice {
                level: NoticeLevel::Info,
                kind: NoticeKind::Advisory,
                ..
            }),
            Event::Notice(Notice {
                kind: NoticeKind::Redaction,
                ..
            }),
        ]),
        "{events:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_compaction_is_its_start_and_its_calls_under_its_id() {
    let reports = emitted(vec![
        EngineEvent::CompactionStarted {
            id: "c-1".to_string(),
            trigger: CompactionTrigger::Manual,
        },
        EngineEvent::CheckpointCallCompleted {
            id: "c-1/0".to_string(),
            name: "memory_write".to_string(),
            input: serde_json::json!({}),
            content: Vec::new(),
            is_error: false,
            display: None,
        },
        EngineEvent::Compacted {
            id: "c-1".to_string(),
            record: meka_base::conversation::CompactionRecord::for_test(),
            generation: 1,
        },
        EngineEvent::CompactionFailed {
            id: "c-2".to_string(),
            trigger: CompactionTrigger::Manual,
            error: meka_base::error::RecordedFailure::Sentence("no".to_string()),
            interrupted: false,
        },
    ])
    .await;
    assert!(
        reports.len() == 2
            && matches!(reports.iter().filter_map(event_of).collect::<Vec<_>>().as_slice(), [
        Event::Compaction(CompactionEvent::Started { id: started, .. }),
        Event::Compaction(CompactionEvent::Call { call }),
    ] if started == "c-1" && call.id == "c-1/0"),
        "{reports:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn how_a_reply_stopped_is_left_to_its_row() {
    let reports = emitted(vec![
        EngineEvent::ReplyStopped {
            stop_reason: meka_base::conversation::StopReason::MaxTokens,
        },
        EngineEvent::NoAnswer,
    ])
    .await;
    assert!(reports.is_empty(), "{reports:?}");
}

/// Every variant of the engine's events, by name, which fails to build when one is added: the
/// sink's translation, which has no arm for the rest, fails with it.
fn variant(event: &EngineEvent) -> &'static str {
    match event {
        EngineEvent::SessionStarted { .. } => "SessionStarted",
        EngineEvent::TurnStarted { .. } => "TurnStarted",
        EngineEvent::TurnOpened { .. } => "TurnOpened",
        EngineEvent::TurnEnded { .. } => "TurnEnded",
        EngineEvent::TurnFinished => "TurnFinished",
        EngineEvent::PromptWithdrawn => "PromptWithdrawn",
        EngineEvent::InboxAppended { .. } => "InboxAppended",
        EngineEvent::InboxDelivered { .. } => "InboxDelivered",
        EngineEvent::InboxWithdrawn { .. } => "InboxWithdrawn",
        EngineEvent::Nudged { .. } => "Nudged",
        EngineEvent::BackgroundReported { .. } => "BackgroundReported",
        EngineEvent::MessageAppended { .. } => "MessageAppended",
        EngineEvent::AssistantTextDelta(_) => "AssistantTextDelta",
        EngineEvent::ReplyStopped { .. } => "ReplyStopped",
        EngineEvent::NoAnswer => "NoAnswer",
        EngineEvent::ThinkingProgress { .. } => "ThinkingProgress",
        EngineEvent::ThinkingEnded => "ThinkingEnded",
        EngineEvent::ThinkingDelta(_) => "ThinkingDelta",
        EngineEvent::ThinkingBlock { .. } => "ThinkingBlock",
        EngineEvent::RedactedThinking => "RedactedThinking",
        EngineEvent::ToolCallComposing { .. } => "ToolCallComposing",
        EngineEvent::ToolCallStarted { .. } => "ToolCallStarted",
        EngineEvent::ToolCallDropped { .. } => "ToolCallDropped",
        EngineEvent::ToolCallCompleted { .. } => "ToolCallCompleted",
        EngineEvent::ToolCallOutputDelta { .. } => "ToolCallOutputDelta",
        EngineEvent::ChecklistUpdated { .. } => "ChecklistUpdated",
        EngineEvent::SubAgentActivity { .. } => "SubAgentActivity",
        EngineEvent::TokenUsage(_) => "TokenUsage",
        EngineEvent::ContextMeasured { .. } => "ContextMeasured",
        EngineEvent::Notice(_) => "Notice",
        EngineEvent::McpProgress(_) => "McpProgress",
        EngineEvent::CompactionStarted { .. } => "CompactionStarted",
        EngineEvent::Compacted { .. } => "Compacted",
        EngineEvent::CompactionFailed { .. } => "CompactionFailed",
        EngineEvent::CheckpointCallCompleted { .. } => "CheckpointCallCompleted",
    }
}

/// One of each of the engine's events, emitted alone, and what each becomes.
#[tokio::test(start_paused = true)]
async fn every_variant_of_the_engines_events_becomes_what_it_stands_for() {
    let text = || ContentBlock::Text {
        text: "words".to_string(),
        provider_fields: None,
    };
    let task = BackgroundTask {
        id: "7f3a1c22".to_string(),
        session_id: Uuid::new_v4(),
        tool: "shell_execute".to_string(),
        label: "cargo test".to_string(),
        status: TaskStatus::Completed,
        outcome: None,
        scratchpad_entry: None,
        started_at: start(),
        finished_at: Some(start()),
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    let ending = || {
        TurnEnding::succeeded(
            meka_base::conversation::StopReason::EndTurn,
            meka_base::turn::TurnUsage::default(),
        )
    };
    let cases: Vec<(EngineEvent, Vec<&str>)> = vec![
        (EngineEvent::SessionStarted { id: Uuid::new_v4() }, vec![
            "fact SessionStarted",
        ]),
        (
            EngineEvent::TurnStarted {
                turn_id: Uuid::new_v4(),
            },
            vec!["fact TurnStarted"],
        ),
        (
            EngineEvent::TurnOpened {
                permission: Permission::Read,
            },
            vec!["fact TurnOpened"],
        ),
        (
            EngineEvent::TurnEnded {
                turn_id: Uuid::new_v4(),
                ending: ending(),
            },
            vec!["fact TurnEnded"],
        ),
        (EngineEvent::TurnFinished, vec!["fact TurnFinished"]),
        (EngineEvent::PromptWithdrawn, vec!["fact PromptWithdrawn"]),
        (
            EngineEvent::InboxAppended {
                blocks: vec![text()],
                late: Vec::new(),
            },
            Vec::new(),
        ),
        (
            EngineEvent::InboxDelivered {
                item_ids: vec![Uuid::new_v4()],
            },
            Vec::new(),
        ),
        (
            EngineEvent::InboxWithdrawn {
                item_id: Uuid::new_v4(),
            },
            Vec::new(),
        ),
        (
            EngineEvent::Nudged {
                kind: NudgeKind::VisibleReply,
                text: "say it".to_string(),
            },
            Vec::new(),
        ),
        (
            EngineEvent::BackgroundReported {
                tasks: vec![task],
                text: "finished".to_string(),
            },
            Vec::new(),
        ),
        (
            EngineEvent::MessageAppended {
                message: Message {
                    role: Role::User,
                    content: vec![text()],
                    provider_fields: None,
                },
                outcomes: Vec::new(),
                late: Vec::new(),
            },
            Vec::new(),
        ),
        (EngineEvent::AssistantTextDelta("words".to_string()), vec![
            "started 1.0",
            "delta 1.0",
        ]),
        (
            EngineEvent::ReplyStopped {
                stop_reason: meka_base::conversation::StopReason::MaxTokens,
            },
            Vec::new(),
        ),
        (EngineEvent::NoAnswer, Vec::new()),
        (
            EngineEvent::ThinkingProgress {
                estimated_tokens: None,
            },
            vec!["started 1.0", "delta 1.0"],
        ),
        (EngineEvent::ThinkingEnded, Vec::new()),
        (EngineEvent::ThinkingDelta("so".to_string()), vec![
            "started 1.0",
            "delta 1.0",
        ]),
        (
            EngineEvent::ThinkingBlock {
                content: "so".to_string(),
            },
            vec!["completed 1.0"],
        ),
        (EngineEvent::RedactedThinking, vec!["completed 1.0"]),
        (
            EngineEvent::ToolCallComposing {
                id: "call-1".to_string(),
                name: "echo".to_string(),
            },
            vec!["started 1.0"],
        ),
        (
            EngineEvent::ToolCallStarted {
                id: "call-1".to_string(),
                name: "echo".to_string(),
                input: serde_json::json!({}),
                display_summary: None,
                unparsed: None,
            },
            vec!["completed 1.0", "started 2.0"],
        ),
        (
            EngineEvent::ToolCallDropped {
                id: "call-1".to_string(),
                started: false,
            },
            Vec::new(),
        ),
        (
            EngineEvent::ToolCallCompleted {
                id: "call-1".to_string(),
                name: "echo".to_string(),
                is_error: false,
                content: Vec::new(),
                metadata: None,
                display: None,
            },
            vec!["completed 1.0"],
        ),
        (
            EngineEvent::ToolCallOutputDelta {
                id: "call-1".to_string(),
                chunk: "out".to_string(),
            },
            Vec::new(),
        ),
        (EngineEvent::ChecklistUpdated { items: Vec::new() }, vec![
            "Checklist",
        ]),
        (
            EngineEvent::SubAgentActivity {
                tool_call_id: "call-1".to_string(),
                summary: "reading".to_string(),
            },
            Vec::new(),
        ),
        (EngineEvent::TokenUsage(usage()), vec!["fact TokenUsage"]),
        (EngineEvent::ContextMeasured { used: 1, window: 2 }, vec![
            "Context",
        ]),
        (
            EngineEvent::Notice(meka_base::ports::Notice::info("hello")),
            vec!["Notice"],
        ),
        (
            EngineEvent::McpProgress(ProgressUpdate {
                server_name: "exa".to_string(),
                tool_name: "search".to_string(),
                tool_use_id: "call-1".to_string(),
                progress: 1.0,
                total: None,
                message: None,
            }),
            Vec::new(),
        ),
        (
            EngineEvent::CompactionStarted {
                id: "c-1".to_string(),
                trigger: CompactionTrigger::Manual,
            },
            vec!["Compaction"],
        ),
        (
            EngineEvent::Compacted {
                id: "c-1".to_string(),
                record: meka_base::conversation::CompactionRecord::for_test(),
                generation: 1,
            },
            Vec::new(),
        ),
        (
            EngineEvent::CompactionFailed {
                id: "c-1".to_string(),
                trigger: CompactionTrigger::Manual,
                error: meka_base::error::RecordedFailure::Sentence("no".to_string()),
                interrupted: false,
            },
            Vec::new(),
        ),
        (
            EngineEvent::CheckpointCallCompleted {
                id: "c-1/0".to_string(),
                name: "memory_write".to_string(),
                input: serde_json::json!({}),
                content: Vec::new(),
                is_error: false,
                display: None,
            },
            vec!["Compaction"],
        ),
    ];
    let named: std::collections::BTreeSet<&str> =
        cases.iter().map(|(event, _)| variant(event)).collect();
    assert_eq!(
        (named.len(), cases.len()),
        (35, 35),
        "one case for each of the variants `variant` names"
    );
    for (event, expected) in cases {
        let name = variant(&event);
        let reports = emitted(vec![event]).await;
        assert_eq!(reported(&reports), expected, "{name}");
    }
}
