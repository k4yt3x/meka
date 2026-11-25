//! The session's task on the real engine, a scripted provider behind it, the store's clock
//! following tokio's paused one. Every test paces itself on an event: the provider was sent a
//! request, a part was published, a tool was reached. A wait a deadlock would make endless is
//! bounded by [`within`], whose timer a paused clock reaches only once nothing at all can run.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::FutureExt;
use meka_agent::{
    Journal, NewSessionRow,
    testing::{build_test_agent, call, tool_round},
};
use meka_base::{
    clock::Clock,
    conversation::{ContentBlock, Conversation, Event as LogEvent, Message, PromptRetention},
    error::{MekaError, Result},
    fs::FileLock,
    image::ImageSource,
    permission::{EnabledPermissions, Permission, SharedPermission},
    turn::{CancelReason, TurnEnding, TurnSource, TurnStatus},
};
use meka_provider::{
    ResolvedProfile,
    mock::{MockEvent, MockProvider, MockStopReason, text_round},
};
use meka_store::{CreatedSession, RecordedEvent, Store, TurnSweep};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;
use crate::runtime::{
    event::{PartKind, Published},
    handle::TurnInput,
    sink::{AllowingAsks, Sink},
};

fn start_of_the_tests() -> DateTime<Utc> {
    "2030-01-01T00:00:00Z".parse().expect("a time")
}

/// What a turn whose task died failed on, as every host is told.
const TASK_DIED: &str = "the turn's task ended before the turn did";

async fn store() -> Store {
    Store::with_clock_for_test(Clock::following_tokio_for_test(start_of_the_tests())).await
}

/// `future`, which must end: under a paused clock the bound is reached only when nothing else can
/// run, which is a deadlock.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3600), future)
        .await
        .expect("the session does not wait forever")
}

// The parts of a session, built as `src/runtime/sink/tests.rs` builds them.

/// What a session is opened with in a test.
struct Setup {
    rounds: Vec<Vec<MockEvent>>,
    tools: Vec<Arc<dyn meka_tools::Tool>>,
    written: bool,
    seed: Vec<Message>,
    slots: Arc<dyn TurnSlots>,
    bound: Option<usize>,
    journal: Option<Arc<Trap>>,
    blind: bool,
    occupancy: Option<u64>,
    checklist: bool,
    enabled: Option<EnabledPermissions>,
    compacted: bool,
    dies_at_session_started: bool,
}

/// A session opened in a test, and what the test reads beside it.
struct Opened {
    handle: SessionHandle,
    store: Store,
    provider: Arc<MockProvider>,
    /// The session's row, when it was written ahead of the first turn.
    row: Option<Uuid>,
    /// What the sink reads to know whether reasoning is shown.
    shows_reasoning: Arc<AtomicBool>,
    /// The engine, whose cells a turn reads.
    agent: Arc<Agent>,
}

/// How long a held turn runs on with nobody attached, in every test.
const GRACE: Duration = Duration::from_secs(30);

/// The profiles a test's installation configures: these names, each on the scripted provider.
struct Configured {
    provider: Arc<MockProvider>,
    names: Vec<String>,
}

#[async_trait]
impl Profiles for Configured {
    async fn resolve(&self, name: &str) -> Result<ResolvedProfile> {
        if !self.names.iter().any(|known| known == name) {
            return Err(MekaError::ProfileNotConfigured {
                name: name.to_string(),
                known: self.names.clone(),
            });
        }
        Ok(ResolvedProfile {
            provider: self.provider.clone(),
            profile: name.to_string(),
            context_window: 0,
            vision: true,
            max_output_tokens: None,
        })
    }
}

impl Setup {
    fn new(rounds: Vec<Vec<MockEvent>>) -> Self {
        Self {
            rounds,
            tools: Vec::new(),
            written: true,
            seed: Vec::new(),
            slots: Arc::new(Unlimited),
            bound: None,
            journal: None,
            blind: false,
            occupancy: None,
            checklist: false,
            enabled: None,
            compacted: false,
            dies_at_session_started: false,
        }
    }

    /// With the seed compacted away: the conversation the session opens on is a summary that
    /// holds no words of a person's, while the log behind it still has the seed.
    fn compacted(mut self) -> Self {
        self.compacted = true;
        self
    }

    /// An engine whose turn's task dies as it says the session started, once the journal has
    /// reported the session's row and the engine has set its own cell.
    fn dying_at_session_started(mut self) -> Self {
        self.dies_at_session_started = true;
        self
    }

    /// In an installation that enables only `enabled` of the levels.
    fn enabling(mut self, enabled: EnabledPermissions) -> Self {
        self.enabled = Some(enabled);
        self
    }

    /// With the checklist tools.
    fn checklist(mut self) -> Self {
        self.checklist = true;
        self
    }

    fn tools(mut self, tools: Vec<Arc<dyn meka_tools::Tool>>) -> Self {
        self.tools = tools;
        self
    }

    /// A session whose row its first turn writes.
    fn unwritten(mut self) -> Self {
        self.written = false;
        self
    }

    fn seeded(mut self, seed: Vec<Message>) -> Self {
        self.seed = seed;
        self
    }

    fn slots(mut self, slots: Arc<dyn TurnSlots>) -> Self {
        self.slots = slots;
        self
    }

    /// A sink whose channel holds `reports`.
    fn holding(mut self, reports: usize) -> Self {
        self.bound = Some(reports);
        self
    }

    /// The engine's journal with `trap` in it.
    fn trapped(mut self, trap: Arc<Trap>) -> Self {
        self.journal = Some(trap);
        self
    }

    /// On a profile that reads no images.
    fn blind(mut self) -> Self {
        self.blind = true;
        self
    }

    /// An engine that compacts on its own, its context `occupancy` tokens full.
    fn compacting_at(mut self, occupancy: u64) -> Self {
        self.occupancy = Some(occupancy);
        self
    }

    async fn parts(self) -> (SessionParts, Store, Arc<MockProvider>, Option<Uuid>) {
        let store = store().await;
        let row = if self.written {
            Some(
                store
                    .create_session(None, "test-profile".to_string())
                    .await
                    .expect("a session"),
            )
        } else {
            None
        };
        if let Some(row) = row
            && !self.seed.is_empty()
        {
            store
                .save_events_atomic(
                    row,
                    self.seed
                        .into_iter()
                        .map(LogEvent::Append)
                        .collect::<Vec<_>>(),
                    None,
                )
                .await
                .expect("seeded");
        }
        if let Some(row) = row
            && self.compacted
        {
            let summary = Message {
                role: Role::User,
                content: vec![ContentBlock::Summary {
                    text: "what was said".to_string(),
                }],
                provider_fields: None,
            };
            let boundary = LogEvent::CompactBoundary {
                summary,
                replaced_count: store
                    .load_conversation(row)
                    .await
                    .expect("the conversation")
                    .len(),
                record: meka_base::conversation::CompactionRecord::for_test(),
                loaded_tools_snapshot: Default::default(),
                checklist_snapshot: Default::default(),
            };
            store
                .save_compaction(row, &boundary, &[], None)
                .await
                .expect("compacted");
        }
        let conversation = match row {
            Some(row) => store
                .load_conversation(row)
                .await
                .expect("the conversation"),
            None => Conversation::new(),
        };
        let provider = Arc::new(MockProvider::from_rounds(self.rounds));
        let registry = meka_tools::ToolRegistry::new();
        for tool in self.tools {
            registry.register(tool).expect("the tool registers");
        }
        let mut agent = build_test_agent(provider.clone(), registry, &store);
        if let Some(row) = row {
            agent.cells().session_id.set(row);
        }
        if self.blind {
            agent.set_provider(ResolvedProfile {
                provider: provider.clone(),
                profile: "test-profile".to_string(),
                context_window: 0,
                vision: false,
                max_output_tokens: None,
            });
        }
        if self.checklist {
            meka_agent::testing::register_checklist_tools(&agent, &store);
        }
        if let Some(occupancy) = self.occupancy {
            agent = agent.compacting_for_test();
            agent.cells().record_context_tokens(occupancy);
        }
        if let Some(enabled) = self.enabled {
            agent.set_permission_for_test(SharedPermission::new(Permission::Read, enabled));
        }
        let settings = SessionSettings {
            level: agent.cells().permission.get(),
            approvals: agent.cells().permission.approvals(),
            profile: agent.profile(),
            project: agent.project(),
            directory: agent.cells().cwd.get(),
            roots: agent.cells().roots.get(),
            title: None,
            pinned: false,
        };
        let shows_reasoning = Arc::new(AtomicBool::new(false));
        let (sink, reports) = match self.bound {
            Some(bound) => Sink::holding_for_test(
                store.clone(),
                Arc::new(AllowingAsks),
                Arc::clone(&shows_reasoning),
                bound,
            ),
            None => Sink::new(
                store.clone(),
                Arc::new(AllowingAsks),
                Arc::clone(&shows_reasoning),
            ),
        };
        if self.dies_at_session_started {
            agent.set_frontend_for_test(Arc::new(DiesAtSessionStarted(sink.clone())));
        } else {
            agent.set_frontend_for_test(sink.clone());
        }
        let journal: Arc<dyn Journal> = match self.journal {
            Some(trap) => Arc::new(Trapped {
                sink,
                store: store.clone(),
                trap,
            }),
            None => sink,
        };
        let agent = Arc::new(agent.with_journal(journal));
        let intake = Intake::open(store.clone(), row)
            .await
            .expect("the intake opens");
        let parts = SessionParts {
            agent,
            store: store.clone(),
            conversation,
            settings,
            profiles: Arc::new(Configured {
                provider: provider.clone(),
                names: vec!["test-profile".to_string(), "other-profile".to_string()],
            }),
            reattach_grace: GRACE,
            intake,
            reports,
            shows_reasoning,
            slots: self.slots,
            mark: HighWaterMark::default(),
            replay_events: 256,
        };
        (parts, store, provider, row)
    }

    async fn open(self) -> Opened {
        let (parts, store, provider, row) = self.parts().await;
        let shows_reasoning = Arc::clone(&parts.shows_reasoning);
        let agent = Arc::clone(&parts.agent);
        Opened {
            handle: spawn(async move { parts }),
            store,
            provider,
            row,
            shows_reasoning,
            agent,
        }
    }
}

/// The sink as a frontend, but for the session's start, which kills the turn's task.
struct DiesAtSessionStarted(Arc<Sink>);

#[async_trait]
impl meka_base::frontend::Frontend for DiesAtSessionStarted {
    async fn emit(&self, event: meka_base::frontend::FrontendEvent) {
        if matches!(
            event,
            meka_base::frontend::FrontendEvent::SessionStarted { .. }
        ) {
            die();
        }
        meka_base::frontend::Frontend::emit(&*self.0, event).await;
    }

    async fn request_permission(
        &self,
        request: meka_base::frontend::PermissionRequest,
    ) -> meka_base::frontend::PermissionOutcome {
        meka_base::frontend::Frontend::request_permission(&*self.0, request).await
    }
}

/// Slots without a limit that say when one is given back: how a test knows that a turn nobody
/// watches has ended.
struct GivenBack(Arc<Notify>);

impl TurnSlots for GivenBack {
    fn take(&self) -> Result<TurnSlot> {
        let given_back = Arc::clone(&self.0);
        Ok(TurnSlot::new(move || given_back.notify_one()))
    }
}

/// Slots for `free` turns at once, which every session built on one clone shares.
struct Capped(Arc<std::sync::Mutex<usize>>);

impl Capped {
    fn at(free: usize) -> Arc<Self> {
        Arc::new(Self(Arc::new(std::sync::Mutex::new(free))))
    }
}

impl TurnSlots for Capped {
    fn take(&self) -> Result<TurnSlot> {
        let mut free = meka_base::sync::lock(&self.0);
        let Some(left) = free.checked_sub(1) else {
            return Err(MekaError::TooManyTurns {
                retry_after: Duration::from_secs(1),
            });
        };
        *free = left;
        let slots = Arc::clone(&self.0);
        Ok(TurnSlot::new(move || *meka_base::sync::lock(&slots) += 1))
    }
}

/// A process that is leaving.
struct Leaving;

impl TurnSlots for Leaving {
    fn take(&self) -> Result<TurnSlot> {
        Err(MekaError::Leaving)
    }
}

/// Where in the engine's journal a [`Trap`] is set.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spot {
    /// The session's row, written at the first turn, before the turn's.
    SessionsRow,
    /// The turn's row, written before the engine announces the turn.
    TurnsRow,
    /// The close of the turn's row.
    RowsClose,
    /// A round's save.
    RoundsSave,
}

/// What a [`Trap`] does where it is set.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    /// Kill the turn's task, with a panic: once its spot's write is done, or ahead of the session's
    /// row.
    Die,
    /// Refuse the write, which leaves the store as it was.
    Refuse,
    /// Say it was reached, and wait to be let go.
    Hold,
    /// Write straight to the store, past the sink, and then kill the turn's task: the store took
    /// the write, and no report of it came.
    WriteThenDie,
}

/// Traps in the engine's journal, each sprung the first time the engine passes its spot: a turn
/// whose task dies, whose write is refused or that waits, where nothing outside the engine can
/// reach it.
struct Trap {
    sets: Vec<(Spot, Act, AtomicBool)>,
    reached: Notify,
    open: Notify,
}

impl Trap {
    fn at(spot: Spot, act: Act) -> Arc<Self> {
        Self::all(&[(spot, act)])
    }

    fn all(sets: &[(Spot, Act)]) -> Arc<Self> {
        Arc::new(Self {
            sets: sets
                .iter()
                .map(|(spot, act)| (*spot, *act, AtomicBool::new(true)))
                .collect(),
            reached: Notify::new(),
            open: Notify::new(),
        })
    }

    /// What the trap does at `here`, the first time the engine passes it.
    fn sprung(&self, here: Spot) -> Option<Act> {
        self.sets
            .iter()
            .find(|(spot, _, armed)| *spot == here && armed.load(Ordering::SeqCst))
            .and_then(|(_, act, armed)| armed.swap(false, Ordering::SeqCst).then_some(*act))
    }
}

fn die() -> ! {
    panic!("the turn's task dies where the test put the trap");
}

/// The sink's journal, with traps in it.
struct Trapped {
    sink: Arc<Sink>,
    store: Store,
    trap: Arc<Trap>,
}

#[async_trait]
impl Journal for Trapped {
    async fn ensure_session(
        &self,
        row: NewSessionRow,
    ) -> Result<(CreatedSession, std::result::Result<FileLock, MekaError>)> {
        if self.trap.sprung(Spot::SessionsRow) == Some(Act::Die) {
            die();
        }
        self.sink.ensure_session(row).await
    }

    async fn open_turn(
        &self,
        session_id: Uuid,
        turn_id: Uuid,
        source: TurnSource,
        permission: Permission,
        started_at: DateTime<Utc>,
    ) -> Result<()> {
        let act = self.trap.sprung(Spot::TurnsRow);
        if act == Some(Act::Refuse) {
            return Err(MekaError::Database(
                "the test refuses the turn's row".to_string(),
            ));
        }
        self.sink
            .open_turn(session_id, turn_id, source, permission, started_at)
            .await?;
        if act == Some(Act::Die) {
            die();
        }
        Ok(())
    }

    async fn close_turn(&self, turn_id: Uuid, ending: &TurnEnding) -> Result<()> {
        match self.trap.sprung(Spot::RowsClose) {
            Some(Act::Die) => die(),
            Some(Act::Hold) => {
                self.trap.reached.notify_one();
                self.trap.open.notified().await;
            }
            _ => {}
        }
        self.sink.close_turn(turn_id, ending).await
    }

    async fn save_event(
        &self,
        session_id: Uuid,
        event: &LogEvent,
        marking: &[Uuid],
        turn: Option<Uuid>,
    ) -> Result<i64> {
        self.sink.save_event(session_id, event, marking, turn).await
    }

    async fn save_event_resetting_inbox(
        &self,
        session_id: Uuid,
        event: &LogEvent,
        resetting: &[Uuid],
        not_before: DateTime<Utc>,
        turn: Option<Uuid>,
    ) -> Result<i64> {
        self.sink
            .save_event_resetting_inbox(session_id, event, resetting, not_before, turn)
            .await
    }

    async fn save_events(
        &self,
        session_id: Uuid,
        events: Vec<RecordedEvent>,
        marking: &[Uuid],
        turn: Option<Uuid>,
    ) -> Result<Vec<i64>> {
        if self.trap.sprung(Spot::RoundsSave) == Some(Act::WriteThenDie) {
            self.store
                .save_events_atomic_marking_inbox(session_id, events, marking, turn)
                .await
                .expect("the store takes the round");
            die();
        }
        self.sink
            .save_events(session_id, events, marking, turn)
            .await
    }

    async fn save_compaction(
        &self,
        session_id: Uuid,
        boundary: &LogEvent,
        kept: &[Message],
        turn: Option<Uuid>,
    ) -> Result<Vec<i64>> {
        self.sink
            .save_compaction(session_id, boundary, kept, turn)
            .await
    }

    async fn save_rewind(&self, session_id: Uuid, event: &LogEvent) -> Result<i64> {
        self.sink.save_rewind(session_id, event).await
    }

    async fn sweep_expired_turns(
        &self,
        session_id: Uuid,
        cutoff: DateTime<Utc>,
    ) -> Result<TurnSweep> {
        self.sink.sweep_expired_turns(session_id, cutoff).await
    }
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

/// A tool that says it was reached, and then runs until its turn is stopped.
struct Waits(Arc<Notify>);

#[async_trait]
impl meka_tools::Tool for Waits {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "wait".to_string(),
            description: "Wait.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.0.notify_one();
        context.cancellation.cancelled().await;
        Err(MekaError::Interrupted)
    }
}

/// A tool that says it was reached, runs until its turn is stopped, and says it was stopped: what a
/// test keys on when nobody is attached to see the turn end.
struct WaitsToBeStopped {
    reached: Arc<Notify>,
    stopped: Arc<Notify>,
}

#[async_trait]
impl meka_tools::Tool for WaitsToBeStopped {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "wait".to_string(),
            description: "Wait.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.reached.notify_one();
        context.cancellation.cancelled().await;
        self.stopped.notify_one();
        Err(MekaError::Interrupted)
    }
}

/// A tool any level may call that says it was reached and finishes once it is let go.
struct Gate {
    reached: Arc<Notify>,
    open: Arc<Notify>,
}

#[async_trait]
impl meka_tools::Tool for Gate {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "gate".to_string(),
            description: "Pass.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::None
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.reached.notify_one();
        self.open.notified().await;
        Ok(meka_tools::ToolOutput::text("passed".to_string(), false))
    }
}

// Turns and what is seen of them.

fn says(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), Vec::new()).expect("words"),
        origin: TurnOrigin::Person,
        if_unanswered: PromptRetention::Keep,
        held: false,
    }
}

/// A prompt whose turn its caller holds: stopped once nobody has been attached for the grace.
fn holding_on(words: &str) -> NewTurn {
    NewTurn {
        held: true,
        ..says(words)
    }
}

/// A prompt taken back if its turn produces nothing.
fn withdrawing(words: &str) -> NewTurn {
    NewTurn {
        if_unanswered: PromptRetention::Withdraw,
        ..says(words)
    }
}

/// A prompt with an image in it.
fn showing(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), vec![ImageSource::Base64 {
            media_type: "image/png".to_string(),
            data: "QUJD".to_string(),
        }])
        .expect("words and an image"),
        ..says(words)
    }
}

/// A round that streams the start of a reply and then holds the rest until `gate`.
fn held(gate: &CancellationToken) -> Vec<MockEvent> {
    vec![
        MockEvent::Text {
            text: "partial".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]
}

/// A round that holds before anything streams, until `gate`.
fn holding(gate: &CancellationToken) -> Vec<MockEvent> {
    vec![MockEvent::Hold { gate: gate.clone() }]
}

/// Wait until the provider has been sent `count` requests.
async fn requests_reach(provider: &MockProvider, count: usize) {
    within(provider.streams_reach(count)).await;
}

/// Attach with `observer`: the subscription and the snapshot it was handed first.
async fn attach(handle: &SessionHandle, observer: Observer) -> (Subscription, Snapshot) {
    let mut subscription = within(handle.attach(observer)).await.expect("attached");
    let first = within(subscription.next())
        .await
        .expect("the subscription's first event");
    assert_eq!(first.id, None, "the snapshot is said to one observer");
    let Event::Attached(snapshot) = &*first.event else {
        panic!("the first event is the snapshot: {:?}", first.event);
    };
    (subscription, (**snapshot).clone())
}

/// A subscription from now on, its snapshot set aside.
async fn watch(handle: &SessionHandle) -> Subscription {
    attach(handle, Observer::default()).await.0
}

async fn next(subscription: &mut Subscription) -> Published {
    within(subscription.next())
        .await
        .expect("the subscription goes on")
}

/// What the subscription is handed up to the next turn's end, that end included, and the end.
async fn until_ended(subscription: &mut Subscription) -> (Vec<Arc<Event>>, TurnClosing) {
    let mut seen = Vec::new();
    loop {
        let event = next(subscription).await.event;
        if let Event::Turn(TurnEvent::Ended(closing)) = &*event {
            let closing = closing.clone();
            seen.push(event);
            return (seen, closing);
        }
        seen.push(event);
    }
}

/// What the subscription holds now, without waiting.
fn waiting(subscription: &mut Subscription) -> Vec<Arc<Event>> {
    let mut held = Vec::new();
    while let Some(Some(published)) = subscription.next().now_or_never() {
        held.push(published.event);
    }
    held
}

/// The turn an event is of, when it is of one.
fn turn_of(event: &Event) -> Option<Uuid> {
    match event {
        Event::Turn(TurnEvent::Started(opening)) => Some(opening.turn_id),
        Event::Turn(TurnEvent::Ended(closing)) => Some(closing.turn_id),
        Event::Part(part) => part_ref(part).turn_id,
        Event::Recorded(recorded) => recorded.turn_id,
        _ => None,
    }
}

/// Whether `event` says something of a turn: its start or end, a part, a row.
fn of_a_turn(event: &Event) -> bool {
    matches!(event, Event::Turn(_) | Event::Part(_) | Event::Recorded(_))
}

fn is_started(event: &Event) -> bool {
    matches!(event, Event::Turn(TurnEvent::Started(_)))
}

fn is_ended(event: &Event) -> bool {
    matches!(event, Event::Turn(TurnEvent::Ended(_)))
}

async fn row_of(session: &Opened, turn: Uuid) -> Option<meka_base::turn::TurnRecord> {
    session
        .store
        .turn_store()
        .get_turn(session.row.expect("the session's row"), turn)
        .await
        .expect("the turns read")
}

async fn rows(session: &Opened) -> usize {
    match session.row {
        Some(row) => session
            .store
            .turn_store()
            .load_turns(row)
            .await
            .expect("the turns read")
            .len(),
        None => 0,
    }
}

// The store's clock.

/// A store whose clock follows tokio's counts its calls as work, so a paused clock does not jump
/// to its next timer while the store answers: what makes [`within`] a bound only a deadlock
/// reaches.
#[tokio::test(start_paused = true)]
async fn a_paused_clock_stands_still_while_the_store_answers() {
    let store = store().await;
    let session = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let sleeper = tokio::spawn(tokio::time::sleep(Duration::from_secs(3600)));
    tokio::task::yield_now().await;
    let before = tokio::time::Instant::now();
    store.last_log_row(session).await.expect("the log reads");
    assert_eq!(
        tokio::time::Instant::now(),
        before,
        "the clock stood still while the store answered"
    );
    sleeper.abort();
}

// The reported defect.

/// A start called the moment a stopped turn's end is seen is admitted. The stopped turn takes its
/// unanswered prompt back, which the engine writes after its own end: a session that said the
/// turn had ended when the engine did would still be busy here.
#[tokio::test(start_paused = true)]
async fn a_start_called_on_seeing_a_stopped_turns_end_is_admitted() {
    for attempt in 0..20 {
        let gate = CancellationToken::new();
        let session = Setup::new(vec![holding(&gate), text_round("the next turn's reply")])
            .open()
            .await;
        let mut events = watch(&session.handle).await;
        let turn = within(session.handle.start(withdrawing("stop me")))
            .await
            .expect("admitted")
            .turn_id;
        requests_reach(&session.provider, 1).await;
        within(session.handle.stop(None, CancelReason::Client))
            .await
            .expect("stopped");
        let (_, ended) = until_ended(&mut events).await;
        assert_eq!(
            (ended.turn_id, ended.ending.status),
            (turn, TurnStatus::Canceled)
        );
        assert!(
            ended.prompt_withdrawn,
            "the engine had its prompt to take back after its own end"
        );
        let next = within(session.handle.start(says("at once"))).await;
        assert!(next.is_ok(), "attempt {attempt}: {next:?}");
        let (_, ended) = until_ended(&mut events).await;
        assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    }
}

/// Two sessions share one slot: a start on the second, called on seeing the first's end, is
/// admitted, since the first gave its slot back before it said it had ended.
#[tokio::test(start_paused = true)]
async fn a_start_on_another_session_called_on_seeing_a_turns_end_finds_its_slot_free() {
    for attempt in 0..20 {
        let gate = CancellationToken::new();
        let slots = Capped::at(1);
        let first = Setup::new(vec![holding(&gate)])
            .slots(slots.clone())
            .open()
            .await;
        let second = Setup::new(vec![text_round("the second's reply")])
            .slots(slots)
            .open()
            .await;
        let mut events = watch(&first.handle).await;
        within(first.handle.start(withdrawing("stop me")))
            .await
            .expect("admitted");
        requests_reach(&first.provider, 1).await;
        within(first.handle.stop(None, CancelReason::Client))
            .await
            .expect("stopped");
        until_ended(&mut events).await;
        let next = within(second.handle.start(says("at once"))).await;
        assert!(next.is_ok(), "attempt {attempt}: {next:?}");
    }
}

// Admission.

/// A start while a turn runs is refused as in flight, which is asked before the slots: the cap
/// here would refuse it too. The running turn is the only one announced.
#[tokio::test(start_paused = true)]
async fn a_start_while_a_turn_runs_is_refused_as_in_flight_before_the_cap_is_asked() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)])
        .slots(Capped::at(1))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    let refused = within(session.handle.start(says("two"))).await;
    assert!(
        matches!(refused, Err(MekaError::TurnInFlight { .. })),
        "{refused:?}"
    );
    gate.cancel();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.turn_id, turn);
    assert_eq!(
        seen.iter().filter(|event| is_started(event)).count(),
        1,
        "one turn was announced"
    );
    assert_eq!(rows(&session).await, 1, "one turn has a row");
}

/// A start refused by the session's own admission is told to its caller and to nobody else: no
/// event, no row, and the session idle.
async fn assert_told_to_nobody(session: &Opened, events: &mut Subscription) {
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    assert!(waiting(events).is_empty(), "nothing was published");
    assert_eq!(rows(session).await, 0, "no turn has a row");
    assert!(session.provider.streams().is_empty(), "nothing was sent");
}

#[tokio::test(start_paused = true)]
async fn a_start_while_the_process_leaves_is_refused_and_told_to_nobody() {
    let session = Setup::new(vec![text_round("never")])
        .slots(Arc::new(Leaving))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(says("one"))).await;
    assert!(matches!(refused, Err(MekaError::Leaving)), "{refused:?}");
    assert_told_to_nobody(&session, &mut events).await;
}

#[tokio::test(start_paused = true)]
async fn a_start_at_the_cap_is_refused_and_told_to_nobody() {
    let session = Setup::new(vec![text_round("never")])
        .slots(Capped::at(0))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(says("one"))).await;
    assert!(
        matches!(refused, Err(MekaError::TooManyTurns { retry_after })
            if retry_after == Duration::from_secs(1)),
        "{refused:?}"
    );
    assert_told_to_nobody(&session, &mut events).await;
}

/// The engine's own admission is the turn's first act: a prompt's image on a profile that reads
/// none is refused there, told to its caller alone, and the session takes the next start.
#[tokio::test(start_paused = true)]
async fn a_start_the_engine_refuses_is_told_to_nobody() {
    let session = Setup::new(vec![text_round("the words alone")])
        .blind()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(showing("look"))).await;
    assert!(
        matches!(&refused, Err(MekaError::Config(message))
            if message.contains("does not read images")),
        "{refused:?}"
    );
    assert_told_to_nobody(&session, &mut events).await;
    within(session.handle.start(says("then read this")))
        .await
        .expect("the words alone are admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// Commands called while the engine admits a turn are served once it has answered, so nobody is
/// shown a turn the engine then refuses: a status and a snapshot called right after the start see
/// the session idle.
#[tokio::test(start_paused = true)]
async fn a_status_called_while_the_engine_admits_a_turn_it_refuses_sees_the_session_idle() {
    let session = Setup::new(vec![text_round("never")]).blind().open().await;
    let start = session.handle.start(showing("look"));
    let status = session.handle.status();
    let attached = session.handle.attach(Observer::default());
    let status = within(status).await.expect("status");
    let mut subscription = within(attached).await.expect("attached");
    assert!(within(start).await.is_err(), "the engine refused it");
    assert_eq!(status.state, SessionState::Idle);
    let first = next(&mut subscription).await;
    let Event::Attached(snapshot) = &*first.event else {
        panic!("the snapshot first: {:?}", first.event);
    };
    assert_eq!(snapshot.state, SessionState::Idle);
    assert!(snapshot.turn.is_none());
}

// What a turn publishes, and in what order.

/// `Turn(Started)` is the turn's first event and comes once its row is written; `Turn(Ended)` is
/// its last, and each comes once. Nothing follows the end: the next event, once the session is let
/// go, is `Closed`.
async fn assert_framed(session: &Opened, events: &mut Subscription, turn: Uuid) -> Vec<Arc<Event>> {
    let mut seen = Vec::new();
    loop {
        let event = next(events).await.event;
        if is_started(&event) {
            assert!(
                row_of(session, turn).await.is_some(),
                "the turn's row is written by the time it is announced"
            );
        }
        let ended = is_ended(&event);
        seen.push(event);
        if ended {
            break;
        }
    }
    let of_the_turn: Vec<&Arc<Event>> = seen
        .iter()
        .filter(|event| turn_of(event) == Some(turn))
        .collect();
    assert!(
        of_the_turn.first().is_some_and(|event| is_started(event)),
        "the start comes before anything else of the turn: {seen:?}"
    );
    assert_eq!(seen.iter().filter(|event| is_started(event)).count(), 1);
    assert_eq!(seen.iter().filter(|event| is_ended(event)).count(), 1);
    assert!(waiting(events).is_empty(), "nothing follows the turn's end");
    within(session.handle.release()).await.expect("released");
    let last = next(events).await;
    assert!(
        matches!(*last.event, Event::Closed(ClosedBecause::Released)),
        "nothing of the turn follows its end: {:?}",
        last.event
    );
    seen
}

#[tokio::test(start_paused = true)]
async fn a_turn_with_a_tool_round_is_framed_by_its_start_and_its_end() {
    let session = Setup::new(vec![
        tool_round(vec![echo("call-1", "hi")]),
        text_round("done"),
    ])
    .tools(vec![Arc::new(Echo)])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("echo it")))
        .await
        .expect("admitted")
        .turn_id;
    let seen = assert_framed(&session, &mut events, turn).await;
    assert!(
        seen.iter().any(|event| matches!(&**event,
            Event::Part(PartEvent::Completed { block, .. })
                if matches!(**block, ContentBlock::ToolResult { .. }))),
        "the call's result was published within the turn"
    );
}

/// A reply whose stream failed with a thought and no words has no row: its parts are dropped before
/// its turn's end.
#[tokio::test(start_paused = true)]
async fn a_turn_that_fails_mid_stream_has_its_parts_dropped_before_its_end() {
    let session = Setup::new(vec![vec![
        MockEvent::ThinkingProgress {
            estimated_tokens: Some(3),
        },
        MockEvent::Fail {
            message: "the provider fell over".to_string(),
        },
    ]])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("go on")))
        .await
        .expect("admitted")
        .turn_id;
    let seen = assert_framed(&session, &mut events, turn).await;
    let dropped = seen
        .iter()
        .position(|event| matches!(**event, Event::Part(PartEvent::Dropped { .. })))
        .expect("the reply's parts are dropped");
    assert!(dropped < seen.len() - 1, "before the end");
    let Some(Event::Turn(TurnEvent::Ended(closing))) = seen.last().map(|event| &**event) else {
        panic!("the end is last");
    };
    assert_eq!(closing.ending.status, TurnStatus::Failed);
    assert!(
        closing.failure.is_some(),
        "the error itself is told live: {closing:?}"
    );
}

/// A stopped turn, which takes its prompt back after the engine's own end.
#[tokio::test(start_paused = true)]
async fn a_stopped_turn_is_framed_by_its_start_and_its_end() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate)]).open().await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(withdrawing("stop me")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 1).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    within(session.handle.stop(Some(turn), CancelReason::Client))
        .await
        .expect("stopped");
    let seen = assert_framed(&session, &mut events, turn).await;
    let Some(Event::Turn(TurnEvent::Ended(closing))) = seen.last().map(|event| &**event) else {
        panic!("the end is last");
    };
    let Some(Event::Turn(TurnEvent::Started(opening))) = seen.first().map(|event| &**event) else {
        panic!("the start is first");
    };
    assert!(closing.prompt_withdrawn);
    assert!(
        closing.failure.is_none(),
        "a stop is no failure: {closing:?}"
    );
    assert_eq!(
        closing.ended_at,
        session.store.clock().now(),
        "the end is stamped by the clock"
    );
    assert!(closing.ended_at > opening.started_at);
}

// The mailbox.

/// Commands called while the session opens wait, and are served in the order called, not the
/// order awaited.
#[tokio::test(start_paused = true)]
async fn commands_called_while_the_session_opens_are_served_in_the_order_called() {
    let gate = CancellationToken::new();
    let (parts, _store, _provider, _row) = Setup::new(vec![holding(&gate)]).parts().await;
    let opening = Arc::new(Notify::new());
    let handle = spawn({
        let opening = Arc::clone(&opening);
        async move {
            opening.notified().await;
            parts
        }
    });
    let attached = handle.attach(Observer::default());
    let first = handle.start(says("first"));
    let mut status = handle.status();
    let second = handle.start(says("second"));
    let stop = handle.stop(None, CancelReason::Client);
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        (&mut status).now_or_never().is_none(),
        "nothing is answered before the session has opened"
    );
    opening.notify_one();
    let stopped = within(stop).await.expect("stopped");
    let second = within(second).await;
    let status = within(status).await.expect("status");
    let first = within(first).await.expect("the first start is admitted");
    let mut events = within(attached).await.expect("attached");
    assert_eq!(
        stopped.turn,
        Some(first.turn_id),
        "the stop found the first"
    );
    assert!(
        matches!(second, Err(MekaError::TurnInFlight { .. })),
        "{second:?}"
    );
    assert_eq!(
        status.state,
        SessionState::Busy(Work::Turn {
            turn_id: first.turn_id,
            source: TurnSource::Client,
        })
    );
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (first.turn_id, TurnStatus::Canceled)
    );
}

/// A stop called right after a start, neither awaited, finds the start ahead of it and stops that
/// turn before its request is sent.
#[tokio::test(start_paused = true)]
async fn a_stop_called_right_after_a_start_stops_that_turn_before_its_request() {
    let session = Setup::new(vec![text_round("never asked")]).open().await;
    let mut events = watch(&session.handle).await;
    let start = session.handle.start(says("stop me"));
    let stop = session.handle.stop(None, CancelReason::Client);
    let stopped = within(stop).await.expect("stopped");
    let admitted = within(start).await.expect("admitted");
    assert_eq!(stopped.turn, Some(admitted.turn_id));
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::Client))
    );
    assert!(session.provider.streams().is_empty(), "no request was sent");
}

// Stops.

#[tokio::test(start_paused = true)]
async fn a_stop_during_the_request_ends_the_turn_as_canceled() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![holding(&gate), text_round("after")])
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 1).await;
    let stopped = within(session.handle.stop(Some(turn), CancelReason::Client))
        .await
        .expect("stopped");
    assert_eq!(stopped.turn, Some(turn));
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::Client))
    );
    let row = row_of(&session, turn).await.expect("the row");
    assert_eq!(row.status, Some(TurnStatus::Canceled));
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_a_tool_round_ends_the_turn_as_canceled() {
    let reached = Arc::new(Notify::new());
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "wait", serde_json::json!({}))]),
        text_round("never"),
    ])
    .tools(vec![Arc::new(Waits(Arc::clone(&reached)))])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("wait")))
        .await
        .expect("admitted")
        .turn_id;
    within(reached.notified()).await;
    within(session.handle.stop(None, CancelReason::Client))
        .await
        .expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status, ended.ending.reason),
        (turn, TurnStatus::Canceled, Some(CancelReason::Client))
    );
    let row = row_of(&session, turn).await.expect("the row");
    assert_eq!(row.status, Some(TurnStatus::Canceled));
}

/// A stop that names another turn than the one running is refused; one that names a turn when
/// none runs finds nothing running.
#[tokio::test(start_paused = true)]
async fn a_stop_naming_another_turn_is_refused_and_one_naming_a_turn_when_none_runs_is_not() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)]).open().await;
    let elsewhere = Uuid::new_v4();
    let idle = within(session.handle.stop(Some(elsewhere), CancelReason::Client))
        .await
        .expect("nothing was running");
    assert_eq!(idle.turn, None);
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    let refused = within(session.handle.stop(Some(elsewhere), CancelReason::Client)).await;
    assert!(
        matches!(refused, Err(MekaError::TurnMismatch { named, running })
            if named == elsewhere && running == turn),
        "{refused:?}"
    );
}

// A turn whose task dies.

/// A turn whose task is aborted mid-request, after a round that finished, has one end, as failed;
/// its row is closed with what that round spent, and the next turn runs on the conversation read
/// again from the store.
#[tokio::test(start_paused = true)]
async fn a_turn_whose_task_is_aborted_ends_once_and_the_next_runs_on_the_conversation_read_again() {
    let gate = CancellationToken::new();
    let mut finished = vec![MockEvent::Usage { input_tokens: 120 }];
    finished.extend(tool_round(vec![echo("call-1", "hi")]));
    let session = Setup::new(vec![
        finished,
        held(&gate),
        text_round("on the conversation read again"),
    ])
    .tools(vec![Arc::new(Echo)])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("run it")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 2).await;
    session.handle.abort_turn_for_test();
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (turn, TurnStatus::Failed)
    );
    assert_eq!(ended.ending.usage.input_tokens, 120);
    assert!(
        matches!(ended.failure.as_deref(),
            Some(MekaError::Internal(failure)) if failure == TASK_DIED),
        "the death is told live, in one fixed sentence: {:?}",
        ended.failure
    );
    assert_eq!(seen.iter().filter(|event| is_ended(event)).count(), 1);
    let row = row_of(&session, turn).await.expect("the row");
    assert_eq!(
        (row.status, row.usage.input_tokens, row.ended_at.is_some()),
        (Some(TurnStatus::Failed), 120, true)
    );
    within(session.handle.start(says("go on")))
        .await
        .expect("the next turn is admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let request = session
        .provider
        .streams()
        .last()
        .expect("asked")
        .messages
        .clone();
    assert_eq!(
        request.len(),
        4,
        "the first prompt, its round, and the next prompt: {request:?}"
    );
}

/// A turn whose task dies once its row is written, before the engine announces it, has a row: it
/// is announced, its start answered with its id, and it ends as failed with its row closed.
#[tokio::test(start_paused = true)]
async fn a_turn_whose_task_dies_between_its_row_and_its_start_has_both_events_and_a_closed_row() {
    let session = Setup::new(vec![text_round("after")])
        .trapped(Trap::at(Spot::TurnsRow, Act::Die))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("a turn with a row is admitted")
        .turn_id;
    let (seen, ended) = until_ended(&mut events).await;
    assert!(
        seen.iter()
            .find(|event| turn_of(event) == Some(turn))
            .is_some_and(|event| is_started(event)),
        "the turn's start comes first of it: {seen:?}"
    );
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (turn, TurnStatus::Failed)
    );
    let row = row_of(&session, turn).await.expect("the row");
    assert_eq!(row.status, Some(TurnStatus::Failed));
    within(session.handle.start(says("again")))
        .await
        .expect("the next turn is admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// A turn whose task dies before its row is begun was never admitted: the start is refused with
/// the failure, nothing is published, and the session takes the next start.
#[tokio::test(start_paused = true)]
async fn a_turn_whose_task_dies_before_its_row_is_a_refusal_told_to_nobody() {
    let session = Setup::new(vec![text_round("after")])
        .unwritten()
        .trapped(Trap::at(Spot::SessionsRow, Act::Die))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(says("one"))).await;
    assert!(
        matches!(&refused, Err(MekaError::Internal(failure)) if failure == TASK_DIED),
        "one fixed sentence, nothing of how the task died: {refused:?}"
    );
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    assert!(status.record.row.is_none(), "no row was written");
    let published = waiting(&mut events);
    assert!(
        !published.iter().any(|event| of_a_turn(event)),
        "nothing of a turn was published: {published:?}"
    );
    within(session.handle.start(says("again")))
        .await
        .expect("the next turn is admitted");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert!(
        seen.iter()
            .any(|event| matches!(**event, Event::Session(_))),
        "its row was written then"
    );
}

// The channel.

/// A turn that sends more reports than the sink's channel holds is served, and so is a command
/// called while it streams.
#[tokio::test(start_paused = true)]
async fn a_turn_sending_more_reports_than_the_channel_holds_is_served_while_a_command_waits() {
    let mut words: Vec<MockEvent> = (0..64)
        .map(|word| MockEvent::Text {
            text: format!("{word} "),
        })
        .collect();
    words.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    });
    let session = Setup::new(vec![words]).holding(4).open().await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("talk")))
        .await
        .expect("admitted");
    within(session.handle.status()).await.expect("a status");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let deltas = seen
        .iter()
        .filter(|event| {
            matches!(
                ***event,
                Event::Part(PartEvent::Delta {
                    delta: PartDelta::Text(_),
                    ..
                })
            )
        })
        .count();
    assert_eq!(deltas, 64, "every word was published");
}

/// The settle of a dead turn writes and emits through the sink, whose channel is full: it runs
/// off the session's task, which goes on reading the channel.
#[tokio::test(start_paused = true)]
async fn the_settle_of_a_dead_turn_runs_with_the_channel_full() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)]).holding(1).open().await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    session.handle.abort_turn_for_test();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
}

// Observers.

/// The first event of a subscription is the snapshot, also ahead of what is replayed to an
/// observer that resumes after an event.
#[tokio::test(start_paused = true)]
async fn the_first_event_of_a_subscription_is_the_snapshot() {
    let session = Setup::new(vec![text_round("hello")]).open().await;
    let (mut early, snapshot) = attach(&session.handle, Observer::default()).await;
    assert_eq!(snapshot.state, SessionState::Idle);
    assert_eq!(snapshot.session.id(), session.row);
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    let started = next(&mut early).await;
    assert!(is_started(&started.event));
    until_ended(&mut early).await;
    let (_, snapshot) = attach(&session.handle, Observer {
        after: started.id,
        ..Observer::default()
    })
    .await;
    assert!(snapshot.last_turn.is_some(), "the snapshot holds the end");
}

/// An observer that resumes after an event is handed what followed it, in order, then live
/// events.
#[tokio::test(start_paused = true)]
async fn an_observer_resuming_after_an_event_is_handed_what_followed_it() {
    let session = Setup::new(vec![text_round("hello there")]).open().await;
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    let mut ids = Vec::new();
    loop {
        let published = next(&mut early).await;
        let ended = is_ended(&published.event);
        ids.push(published.id);
        if ended {
            break;
        }
    }
    let after = ids.first().copied().flatten();
    let (mut late, snapshot) = attach(&session.handle, Observer {
        after,
        ..Observer::default()
    })
    .await;
    assert_eq!(Some(snapshot.event), ids.last().copied().flatten());
    let replayed: Vec<Option<EventId>> =
        std::iter::from_fn(|| late.next().now_or_never().flatten())
            .map(|published| published.id)
            .collect();
    let followed: Vec<Option<EventId>> = ids
        .iter()
        .skip(1)
        .copied()
        .filter(Option::is_some)
        .collect();
    assert_eq!(replayed, followed, "what followed the event, in order");
}

/// A late joiner draws the turn in flight from its snapshot: its opening, its opening message, and
/// the reply so far, each part's words joined; the live parts continue it.
#[tokio::test(start_paused = true)]
async fn a_late_joiner_draws_the_turn_in_flight_from_its_snapshot() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![vec![
        MockEvent::Text {
            text: "one ".to_string(),
        },
        MockEvent::Text {
            text: "two ".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::Text {
            text: "three".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]])
    .open()
    .await;
    let mut early = watch(&session.handle).await;
    let turn = within(session.handle.start(says("count")))
        .await
        .expect("admitted")
        .turn_id;
    let mut seen = Vec::new();
    loop {
        let event = next(&mut early).await.event;
        let second = matches!(&*event,
            Event::Part(PartEvent::Delta { delta: PartDelta::Text(text), .. }) if text == "two ");
        seen.push(event);
        if second {
            break;
        }
    }
    let (mut late, snapshot) = attach(&session.handle, Observer::default()).await;
    let in_flight = snapshot.turn.expect("a turn is in flight");
    let Some(Event::Turn(TurnEvent::Started(opening))) = seen.first().map(|event| &**event) else {
        panic!("the start first: {seen:?}");
    };
    assert_eq!(in_flight.opening.turn_id, opening.turn_id);
    assert_eq!(in_flight.opening.started_at, opening.started_at);
    let message = in_flight.message.expect("the opening message");
    let Row::Message { body, .. } = &message.row else {
        panic!("a message: {message:?}");
    };
    assert!(body.text_paragraphs().contains("count"), "{body:?}");
    assert_eq!(message.turn_id, Some(turn));
    assert!(
        matches!(in_flight.reply.as_slice(), [
            PartEvent::Started { kind: PartKind::Text, .. },
            PartEvent::Delta { delta: PartDelta::Text(words), .. },
        ] if words == "one two "),
        "the reply so far, its words joined: {:?}",
        in_flight.reply
    );
    gate.cancel();
    let (live, ended) = until_ended(&mut late).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let more: String = live
        .iter()
        .filter_map(|event| match &**event {
            Event::Part(PartEvent::Delta {
                delta: PartDelta::Text(text),
                ..
            }) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(more, "three", "the live parts continue the snapshot's");
}

/// A turn that compacts ahead of its opening writes rows of its own before its prompt: the
/// snapshot's opening message is the prompt.
#[tokio::test(start_paused = true)]
async fn the_snapshot_of_a_turn_that_compacted_ahead_of_its_opening_names_its_prompt() {
    let gate = CancellationToken::new();
    let seed = (0..4)
        .flat_map(|round| {
            [
                Message::user(format!("question {round}")),
                Message::assistant_text(format!("answer {round}")),
            ]
        })
        .collect();
    let session = Setup::new(vec![text_round("the summary"), held(&gate)])
        .seeded(seed)
        .compacting_at(170_000)
        .open()
        .await;
    let mut early = watch(&session.handle).await;
    let turn = within(session.handle.start(says("the prompt itself")))
        .await
        .expect("admitted")
        .turn_id;
    let mut seen = Vec::new();
    loop {
        let event = next(&mut early).await.event;
        let streaming = matches!(&*event, Event::Part(PartEvent::Delta { .. }));
        seen.push(event);
        if streaming {
            break;
        }
    }
    assert!(
        seen.iter().any(|event| matches!(&**event,
            Event::Recorded(Recorded { row: Row::Compaction { .. }, turn_id, .. })
                if *turn_id == Some(turn))),
        "the turn compacted ahead of its opening: {seen:?}"
    );
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let message = snapshot
        .turn
        .and_then(|in_flight| in_flight.message)
        .expect("the opening message");
    let Row::Message { body, .. } = &message.row else {
        panic!("a message: {message:?}");
    };
    assert!(
        body.text_paragraphs().contains("the prompt itself"),
        "the prompt, not a copy: {body:?}"
    );
}

/// A release while a turn runs stops it and sees it to its end: meanwhile the session is closing
/// and starts nothing; `Closed` is the last event, after the turn's end; and the release says
/// what it stopped.
#[tokio::test(start_paused = true)]
async fn closed_is_the_last_event_of_a_subscription_on_a_release() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)]).open().await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 1).await;
    let release = session.handle.release();
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Closing);
    let refused = within(session.handle.start(says("two"))).await;
    assert!(
        matches!(refused, Err(MekaError::SessionClosed)),
        "{refused:?}"
    );
    let again = session.handle.release();
    let released = within(release).await.expect("released");
    assert_eq!(released.stopped, Some(turn));
    let again = within(again).await.expect("released again");
    assert_eq!(
        again.stopped,
        Some(turn),
        "a release while closing is answered too"
    );
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Canceled);
    let last = next(&mut events).await;
    assert!(
        matches!(*last.event, Event::Closed(ClosedBecause::Released)),
        "{:?}",
        last.event
    );
    assert!(within(events.next()).await.is_none(), "nothing after it");
    let after = within(session.handle.status()).await;
    assert!(matches!(after, Err(MekaError::SessionClosed)), "{after:?}");
    let gone = within(session.handle.release()).await;
    assert!(
        matches!(gone, Ok(Released { stopped: None })),
        "a release is never refused: {gone:?}"
    );
}

/// Dropping every handle does not end the session: the turn ends and its observer is told, and
/// the session then waits on what is left without spinning, so a paused clock can move.
#[tokio::test(start_paused = true)]
async fn every_handle_dropped_mid_turn_leaves_the_turn_to_end_and_its_observer_told() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![vec![
        MockEvent::Text {
            text: "partial".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let Opened { handle, .. } = session;
    drop(handle);
    gate.cancel();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(waiting(&mut events).is_empty());
}

/// The sink is told to keep reasoning shown while an attached observer shows it, and no longer
/// once that observer has gone.
#[tokio::test(start_paused = true)]
async fn the_sink_shows_reasoning_while_an_observer_that_shows_it_is_attached() {
    let session = Setup::new(Vec::new()).open().await;
    let plain = watch(&session.handle).await;
    assert!(!session.shows_reasoning.load(Ordering::SeqCst));
    let (showing, _) = attach(&session.handle, Observer {
        shows_reasoning: true,
        ..Observer::default()
    })
    .await;
    assert!(session.shows_reasoning.load(Ordering::SeqCst));
    drop(showing);
    within(session.handle.status()).await.expect("status");
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        !session.shows_reasoning.load(Ordering::SeqCst),
        "the observer that showed it left"
    );
    drop(plain);
}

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

/// A conversation that could not be read again after its turn's task died is read by the next
/// turn's task, first: a start while the store still refuses is answered with the store's error and
/// leaves the session idle, and the next runs on the conversation read then.
#[tokio::test(start_paused = true)]
async fn a_conversation_the_settle_could_not_read_is_read_first_by_the_next_turn() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![
        held(&gate),
        text_round("on the conversation read at last"),
    ])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    break_reads(&session.store).await;
    session.handle.abort_turn_for_test();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    let refused = within(session.handle.start(says("two"))).await;
    assert!(
        matches!(refused, Err(MekaError::Database(_))),
        "{refused:?}"
    );
    // Restored first: a status reads the row, which reads the log.
    restore_reads(&session.store).await;
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.state, SessionState::Idle);
    within(session.handle.start(says("three")))
        .await
        .expect("admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let request = session
        .provider
        .streams()
        .last()
        .expect("asked")
        .messages
        .clone();
    assert_eq!(
        request.len(),
        2,
        "the first prompt, read from the store, and this one: {request:?}"
    );
}

// The turn's end, the snapshot, and the turns that die in odd places.

/// An interrupt for `row`'s session, as a peer sends one.
async fn interrupt(store: &Store, row: Uuid) {
    store
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                row,
                meka_base::conversation::InboxClass::Interrupt,
                Some("test".to_string()),
                "stop and read this",
            )
            .expect("an item"),
        )
        .await
        .expect("enqueued");
}

/// What the subscription is handed up to the first event `until` is true of, that one included.
async fn seen_until(
    subscription: &mut Subscription,
    until: impl Fn(&Event) -> bool,
) -> Vec<Arc<Event>> {
    let mut seen = Vec::new();
    loop {
        let event = next(subscription).await.event;
        let done = until(&event);
        seen.push(event);
        if done {
            return seen;
        }
    }
}

/// A text part's delta saying `words`.
fn says_words(event: &Event, words: &str) -> bool {
    matches!(event,
        Event::Part(PartEvent::Delta { delta: PartDelta::Text(text), .. }) if text == words)
}

/// The rows of `row`'s session that history shows, by position.
async fn shown(store: &Store, row: Uuid) -> Vec<RowPosition> {
    crate::runtime::history::history(
        store,
        row,
        crate::runtime::history::HistoryEdge::After(RowPosition(0)),
        1000,
    )
    .await
    .expect("history reads")
    .entries
    .iter()
    .map(|entry| entry.position)
    .collect()
}

fn positions(seen: &[Arc<Event>]) -> Vec<RowPosition> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Recorded(recorded) => Some(recorded.position),
            _ => None,
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_turns_end_names_the_logs_end() {
    let session = Setup::new(vec![text_round("hello")]).open().await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    let (_, ended) = until_ended(&mut events).await;
    let end = session
        .store
        .last_log_row(session.row.expect("the row"))
        .await
        .expect("the log reads")
        .expect("rows");
    assert_eq!(ended.position, RowPosition(end));
}

#[tokio::test(start_paused = true)]
async fn a_turns_end_carries_the_models_refusal() {
    let session = Setup::new(vec![vec![
        MockEvent::Text {
            text: "I will not help with that.".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::Refusal,
        },
    ]])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("do the thing")))
        .await
        .expect("admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        ended.refusal_text.as_deref(),
        Some("I will not help with that.")
    );
}

/// An observer that attaches mid-turn reads history up to its snapshot's position and is handed,
/// as events, exactly the rows above it: every row once.
#[tokio::test(start_paused = true)]
async fn the_snapshots_position_parts_history_from_the_rows_handed_as_events() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![text_round("first"), held(&gate)])
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    until_ended(&mut early).await;
    within(session.handle.start(says("two")))
        .await
        .expect("admitted");
    seen_until(&mut early, |event| says_words(event, "partial")).await;
    let (mut late, snapshot) = attach(&session.handle, Observer::default()).await;
    let drawn: Vec<RowPosition> = shown(&session.store, row)
        .await
        .into_iter()
        .filter(|position| *position <= snapshot.position)
        .collect();
    gate.cancel();
    let (live, _) = until_ended(&mut late).await;
    let handed = positions(&live);
    assert!(
        !drawn.is_empty() && !handed.is_empty(),
        "{drawn:?} {handed:?}"
    );
    let mut both = drawn;
    both.extend(handed);
    assert_eq!(
        both,
        shown(&session.store, row).await,
        "every row once: from history up to the position, as an event above it"
    );
}

/// A late joiner in a turn's second round is told nothing of the first's parts: their rows hold
/// them.
#[tokio::test(start_paused = true)]
async fn a_row_takes_its_parts_out_of_the_snapshot() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![tool_round(vec![echo("call-1", "hi")]), held(&gate)])
        .tools(vec![Arc::new(Echo)])
        .open()
        .await;
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("echo it")))
        .await
        .expect("admitted");
    seen_until(&mut early, |event| says_words(event, "partial")).await;
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let reply = snapshot.turn.expect("a turn in flight").reply;
    assert!(
        matches!(reply.as_slice(), [
            PartEvent::Started { kind: PartKind::Text, .. },
            PartEvent::Delta { delta: PartDelta::Text(words), .. },
        ] if words == "partial"),
        "the second round's reply alone: {reply:?}"
    );
}

/// A session opened before its row is written keeps the record its first turn announces.
#[tokio::test(start_paused = true)]
async fn the_sessions_record_is_kept_once_its_row_is_announced() {
    let session = Setup::new(vec![text_round("hello")])
        .unwritten()
        .open()
        .await;
    assert_eq!(session.handle.id(), None);
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    let status = within(session.handle.status()).await.expect("status");
    let id = status.record.id().expect("the record its row announced");
    assert_eq!(session.handle.id(), Some(id));
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    assert_eq!(snapshot.session.id(), Some(id));
}

/// The snapshot holds the context and the checklist as last published.
#[tokio::test(start_paused = true)]
async fn the_snapshot_holds_the_last_context_and_checklist_published() {
    let mut adding = vec![MockEvent::Usage { input_tokens: 4321 }];
    adding.extend(meka_agent::testing::checklist_call_round(
        "add-1",
        "checklist_add",
        serde_json::json!({"items": ["finish the report"]}),
    ));
    let session = Setup::new(vec![adding, text_round("done")])
        .checklist()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("plan it")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let context = seen
        .iter()
        .rev()
        .find_map(|event| match **event {
            Event::Context { used, window } => Some((used, window)),
            _ => None,
        })
        .expect("the context was published");
    let checklist = seen
        .iter()
        .rev()
        .find_map(|event| match &**event {
            Event::Checklist(items) => Some(items.clone()),
            _ => None,
        })
        .expect("the checklist was published");
    assert_eq!(checklist.len(), 1, "{checklist:?}");
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    assert_eq!(snapshot.context, Some(context));
    assert_eq!(snapshot.checklist, checklist);
}

/// An interrupt that joins the prompt takes its row back: the snapshot's opening message is the
/// message it joined.
#[tokio::test(start_paused = true)]
async fn a_join_hands_the_opening_messages_place_to_the_message_it_joined() {
    let first = CancellationToken::new();
    let second = CancellationToken::new();
    let session = Setup::new(vec![holding(&first), held(&second)])
        .open()
        .await;
    let row = session.row.expect("the row");
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("start")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    interrupt(&session.store, row).await;
    let seen = seen_until(&mut early, |event| says_words(event, "partial")).await;
    let joined = seen
        .iter()
        .skip_while(|event| {
            !matches!(
                &***event,
                Event::Recorded(Recorded {
                    row: Row::Join { .. },
                    ..
                })
            )
        })
        .find_map(|event| match &**event {
            Event::Recorded(recorded) if matches!(&recorded.row, Row::Message { .. }) => {
                Some(recorded.position)
            }
            _ => None,
        })
        .expect("the prompt was joined");
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let message = snapshot
        .turn
        .and_then(|in_flight| in_flight.message)
        .expect("the opening message");
    assert_eq!(message.position, joined, "the message the join made");
}

/// A stop while a dead turn's settle runs answers the turn that was running: it is in flight
/// until its end is published.
#[tokio::test(start_paused = true)]
async fn a_stop_while_a_dead_turn_is_settled_answers_that_turn() {
    let gate = CancellationToken::new();
    let trap = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![held(&gate)])
        .trapped(Arc::clone(&trap))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    requests_reach(&session.provider, 1).await;
    session.handle.abort_turn_for_test();
    within(trap.reached.notified()).await;
    let stopped = within(session.handle.stop(None, CancelReason::Client))
        .await
        .expect("stopped");
    assert_eq!(stopped.turn, Some(turn));
    trap.open.notify_one();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (turn, TurnStatus::Failed)
    );
}

/// A turn whose row the store refused is announced all the same, from the ledger's opening.
#[tokio::test(start_paused = true)]
async fn a_turn_whose_row_the_store_refused_is_announced_from_its_ledger() {
    let session = Setup::new(vec![text_round("hello")])
        .trapped(Trap::at(Spot::TurnsRow, Act::Refuse))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("hi")))
        .await
        .expect("admitted")
        .turn_id;
    let (seen, ended) = until_ended(&mut events).await;
    let Some(Event::Turn(TurnEvent::Started(opening))) = seen.first().map(|event| &**event) else {
        panic!("the start first: {seen:?}");
    };
    assert_eq!(
        (opening.turn_id, opening.source, opening.permission),
        (turn, TurnSource::Client, Permission::Read)
    );
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    assert_eq!(rows(&session).await, 0, "the store has no row for it");
}

/// A turn that dies once its row is written, whose settle dies too, ends once as failed, and the
/// next start is admitted on the conversation read then.
#[tokio::test(start_paused = true)]
async fn a_dead_turn_whose_settle_dies_too_ends_once_and_the_next_is_admitted() {
    let session = Setup::new(vec![text_round("after")])
        .trapped(Trap::all(&[
            (Spot::TurnsRow, Act::Die),
            (Spot::RowsClose, Act::Die),
        ]))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("a turn with a row is admitted")
        .turn_id;
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(
        (ended.turn_id, ended.ending.status),
        (turn, TurnStatus::Failed)
    );
    assert_eq!(seen.iter().filter(|event| is_started(event)).count(), 1);
    within(session.handle.start(says("again")))
        .await
        .expect("the next turn is admitted");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// The snapshot of a reasoning part that got estimates and words in turn holds one of each.
#[tokio::test(start_paused = true)]
async fn a_reasoning_parts_estimates_and_words_are_each_kept_once() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![vec![
        MockEvent::ThinkingProgress {
            estimated_tokens: Some(1),
        },
        MockEvent::ThinkingDelta {
            text: "a".to_string(),
        },
        MockEvent::ThinkingProgress {
            estimated_tokens: Some(2),
        },
        MockEvent::ThinkingDelta {
            text: "b".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::ThinkingComplete { opaque: None },
        MockEvent::Text {
            text: "done".to_string(),
        },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]])
    .open()
    .await;
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("think")))
        .await
        .expect("admitted");
    seen_until(&mut early, |event| {
        matches!(event,
            Event::Part(PartEvent::Delta { delta: PartDelta::Reasoning(text), .. }) if text == "b")
    })
    .await;
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let reply = snapshot.turn.expect("a turn in flight").reply;
    let deltas: Vec<&PartDelta> = reply
        .iter()
        .filter_map(|event| match event {
            PartEvent::Delta { delta, .. } => Some(delta),
            _ => None,
        })
        .collect();
    assert_eq!(
        deltas,
        vec![
            &PartDelta::ReasoningEstimate(Some(2)),
            &PartDelta::Reasoning("ab".to_string())
        ],
        "{reply:?}"
    );
}

/// A turn whose task dies inside a round's save, after the store took it and before its report
/// came: the row is published before the turn's end, and nothing of the dead turn after it.
#[tokio::test(start_paused = true)]
async fn a_row_a_dead_turn_left_unreported_is_published_before_its_end() {
    let session = Setup::new(vec![
        text_round("the reply the store took"),
        text_round("the next reply"),
    ])
    .trapped(Trap::at(Spot::RoundsSave, Act::WriteThenDie))
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    let turn = within(session.handle.start(says("one")))
        .await
        .expect("admitted")
        .turn_id;
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed);
    assert!(
        seen.iter().any(|event| matches!(&**event,
            Event::Recorded(Recorded { row: Row::Message { body, .. }, turn_id, .. })
                if *turn_id == Some(turn)
                    && body.role == meka_base::conversation::Role::Assistant)),
        "the reply's row is published before the turn's end: {seen:?}"
    );
    within(session.handle.start(says("two")))
        .await
        .expect("admitted");
    let (next_seen, _) = until_ended(&mut events).await;
    assert!(
        !next_seen.iter().any(
            |event| matches!(&**event, Event::Recorded(recorded) if recorded.turn_id == Some(turn))
        ),
        "nothing of the dead turn is published in the next: {next_seen:?}"
    );
}

/// A call nothing will run has its parts dropped while its turn goes on: a snapshot taken after
/// holds nothing of it.
#[tokio::test(start_paused = true)]
async fn a_dropped_part_leaves_the_snapshot() {
    let first = CancellationToken::new();
    let second = CancellationToken::new();
    let session = Setup::new(vec![
        vec![
            MockEvent::ToolUseStart {
                id: "call-1".to_string(),
                name: "echo".to_string(),
            },
            MockEvent::ToolUseEnd {
                input: serde_json::json!({"text": "never"}),
            },
            MockEvent::Hold { gate: first },
        ],
        held(&second),
    ])
    .tools(vec![Arc::new(Echo)])
    .open()
    .await;
    let row = session.row.expect("the row");
    let mut early = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    interrupt(&session.store, row).await;
    let seen = seen_until(&mut early, |event| says_words(event, "partial")).await;
    let dropped: Vec<PartRef> = seen
        .iter()
        .filter_map(|event| match **event {
            Event::Part(PartEvent::Dropped { part }) => Some(part),
            _ => None,
        })
        .collect();
    assert!(
        !dropped.is_empty(),
        "the call's parts were dropped: {seen:?}"
    );
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    let reply = snapshot.turn.expect("a turn in flight").reply;
    assert!(
        reply
            .iter()
            .all(|event| !dropped.contains(&part_ref(event))),
        "nothing of a dropped part: {reply:?}"
    );
}

// Settings.

/// The records published since the subscription was last read.
fn records(seen: &[Arc<Event>]) -> Vec<SessionRecord> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Session(record) => Some((**record).clone()),
            _ => None,
        })
        .collect()
}

/// Have the store refuse every write of a session's row.
async fn refuse_session_writes(store: &Store) {
    store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_session_writes BEFORE UPDATE ON sessions \
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        )
        .await;
}

async fn stored_row(session: &Opened) -> meka_store::SessionSummary {
    session
        .store
        .session_info(session.row.expect("the session's row"))
        .await
        .expect("the row reads")
        .expect("the row is there")
}

/// Each change that may come any time is written to the row before it is answered and published,
/// the record both carry is the row as the store has it after the write, and what a turn reads of
/// it holds it. The profile, the project and the directory are the test of the idle settings'.
#[tokio::test(start_paused = true)]
async fn each_change_is_answered_and_published_with_the_row_as_written() {
    let session = Setup::new(Vec::new()).open().await;
    let mut events = watch(&session.handle).await;
    type Holds = fn(&meka_store::SessionSummary) -> bool;
    let changes: [(SettingChange, Holds); 4] = [
        (SettingChange::Level(Permission::Workspace), |row| {
            row.permission == Some(Permission::Workspace)
        }),
        (SettingChange::Approvals(true), |row| row.approvals),
        (SettingChange::Title(Some("named".to_string())), |row| {
            row.title == "named"
        }),
        (SettingChange::Pinned(true), |row| row.pinned_at.is_some()),
    ];
    for (change, holds) in changes {
        let record = within(session.handle.set(change.clone()))
            .await
            .expect("set");
        assert!(
            record.row.as_ref().is_some_and(holds),
            "answered with it written: {change:?}: {record:?}"
        );
        let published = records(&waiting(&mut events));
        assert!(
            matches!(published.as_slice(), [record] if record.row.as_ref().is_some_and(holds)),
            "one change, one event, with it written: {change:?}: {published:?}"
        );
        assert!(holds(&stored_row(&session).await), "{change:?}");
    }
    let held = within(session.handle.status())
        .await
        .expect("status")
        .record
        .settings;
    assert_eq!(
        (
            held.level,
            held.approvals,
            held.title.as_deref(),
            held.pinned
        ),
        (Permission::Workspace, true, Some("named"), true)
    );
    let cell = &session.agent.cells().permission;
    assert_eq!(
        (cell.get(), cell.approvals()),
        (Permission::Workspace, true)
    );
}

/// A level changed while a turn runs is what the turn's next call is judged by.
#[tokio::test(start_paused = true)]
async fn a_level_set_mid_turn_is_what_the_next_tool_call_is_judged_by() {
    let reached = Arc::new(Notify::new());
    let open = Arc::new(Notify::new());
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "gate", serde_json::json!({}))]),
        tool_round(vec![echo("call-2", "said back")]),
        text_round("done"),
    ])
    .tools(vec![
        Arc::new(Gate {
            reached: Arc::clone(&reached),
            open: Arc::clone(&open),
        }),
        Arc::new(Echo),
    ])
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    within(reached.notified()).await;
    let record = within(session.handle.set(SettingChange::Level(Permission::None)))
        .await
        .expect("a level changes any time");
    assert_eq!(record.settings.level, Permission::None);
    open.notify_one();
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let last = session.provider.streams().last().expect("asked").clone();
    let result = last
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error,
                content,
                ..
            } if tool_use_id == "call-2" => Some((*is_error, format!("{content:?}"))),
            _ => None,
        })
        .expect("the second call's result");
    assert!(
        result.0 && !result.1.contains("said back"),
        "the call is refused at the new level: {result:?}"
    );
}

/// The profile, the project and the directory are refused while a turn runs, and nothing of them
/// moves.
#[tokio::test(start_paused = true)]
async fn a_when_idle_setting_mid_turn_is_refused_as_in_flight_and_changes_nothing() {
    let gate = CancellationToken::new();
    let session = Setup::new(vec![held(&gate)]).open().await;
    session.store.add_project("work").await.expect("a project");
    let directory = tempfile::tempdir().expect("a directory");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("go")))
        .await
        .expect("admitted");
    for change in [
        SettingChange::Profile("other-profile".to_string()),
        SettingChange::Project(Some("work".to_string())),
        SettingChange::Directory(directory.path().to_path_buf()),
    ] {
        let refused = within(session.handle.set(change.clone())).await;
        assert!(
            matches!(refused, Err(MekaError::TurnInFlight { .. })),
            "{change:?}: {refused:?}"
        );
    }
    gate.cancel();
    let (seen, _) = until_ended(&mut events).await;
    // The one record is the title the first prompt gave the session.
    assert!(
        records(&seen).iter().all(|record| {
            record.settings.profile == "test-profile" && record.settings.project.is_none()
        }),
        "nothing of a refused change was published: {seen:?}"
    );
    assert_eq!(session.agent.profile(), "test-profile");
    assert_eq!(session.agent.project(), None);
    assert_ne!(session.agent.cells().cwd.get(), directory.path());
    let row = stored_row(&session).await;
    assert_eq!(
        (row.profile.as_str(), row.project.as_str()),
        ("test-profile", "")
    );
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.record.settings.profile, "test-profile");
}

/// While no turn runs, the profile, the project and the directory move what a turn reads and the
/// row, and the record says so.
#[tokio::test(start_paused = true)]
async fn the_settings_changed_while_idle_reach_what_a_turn_reads_and_the_row() {
    let session = Setup::new(Vec::new()).open().await;
    session.store.add_project("work").await.expect("a project");
    let directory = tempfile::tempdir().expect("a directory");
    within(
        session
            .handle
            .set(SettingChange::Profile("other-profile".to_string())),
    )
    .await
    .expect("the profile");
    within(
        session
            .handle
            .set(SettingChange::Project(Some("work".to_string()))),
    )
    .await
    .expect("the project");
    let record = within(
        session
            .handle
            .set(SettingChange::Directory(directory.path().to_path_buf())),
    )
    .await
    .expect("the directory");
    assert_eq!(session.agent.profile(), "other-profile");
    assert_eq!(session.agent.project().as_deref(), Some("work"));
    assert_eq!(session.agent.cells().cwd.get(), record.settings.directory);
    let row = record.row.expect("the row");
    assert_eq!(
        (row.profile.as_str(), row.project.as_str(), row.cwd),
        (
            "other-profile",
            "work",
            Some(record.settings.directory.clone())
        )
    );
    assert_eq!(
        (
            record.settings.profile.as_str(),
            record.settings.project.as_deref()
        ),
        ("other-profile", Some("work"))
    );
}

/// A write the store refuses is a refused change: answered with the store's error, nothing a turn
/// reads moved, the session holds what it held, and nothing is published.
#[tokio::test(start_paused = true)]
async fn a_failed_write_answers_the_stores_error_and_applies_and_publishes_nothing() {
    let session = Setup::new(Vec::new()).open().await;
    let mut events = watch(&session.handle).await;
    refuse_session_writes(&session.store).await;
    let refused = within(
        session
            .handle
            .set(SettingChange::Level(Permission::Workspace)),
    )
    .await;
    assert!(
        matches!(refused, Err(MekaError::Database(_))),
        "{refused:?}"
    );
    assert_eq!(session.agent.cells().permission.get(), Permission::Read);
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(status.record.settings.level, Permission::Read);
    assert!(records(&waiting(&mut events)).is_empty());
}

/// A change to what the session already holds is answered with the record and writes and
/// publishes nothing: a store that would refuse the write is never asked.
#[tokio::test(start_paused = true)]
async fn a_change_to_the_value_held_writes_and_publishes_nothing() {
    let session = Setup::new(Vec::new()).open().await;
    let mut events = watch(&session.handle).await;
    refuse_session_writes(&session.store).await;
    let record = within(session.handle.set(SettingChange::Level(Permission::Read)))
        .await
        .expect("answered, nothing written");
    assert_eq!(record.settings.level, Permission::Read);
    assert!(records(&waiting(&mut events)).is_empty());
}

/// On a session whose row its first turn writes, a level, a title and a pin set before then are
/// answered and published with a record that has no row; the row the turn writes carries each, and
/// its record is published before the turn's start.
#[tokio::test(start_paused = true)]
async fn settings_set_before_the_row_are_published_without_one_and_written_with_it() {
    let session = Setup::new(vec![text_round("hello")])
        .unwritten()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let level = within(
        session
            .handle
            .set(SettingChange::Level(Permission::Workspace)),
    )
    .await
    .expect("the level");
    assert!(level.row.is_none(), "no row yet");
    assert_eq!(level.settings.level, Permission::Workspace);
    let titled = within(
        session
            .handle
            .set(SettingChange::Title(Some("named".to_string()))),
    )
    .await
    .expect("the title");
    assert_eq!(titled.settings.title.as_deref(), Some("named"));
    let pinned = within(session.handle.set(SettingChange::Pinned(true)))
        .await
        .expect("the pin");
    assert!(pinned.settings.pinned);
    let published = records(&waiting(&mut events));
    assert_eq!(published.len(), 3, "{published:?}");
    assert!(published.iter().all(|record| record.row.is_none()));
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let announced = seen
        .iter()
        .position(|event| matches!(&**event, Event::Session(record) if record.row.is_some()))
        .expect("the row is announced");
    let started = seen
        .iter()
        .position(|event| is_started(event))
        .expect("started");
    assert!(announced < started, "the row ahead of the turn: {seen:?}");
    let Event::Session(record) = &*seen[announced] else {
        panic!("a record");
    };
    let row = record.row.as_ref().expect("the row");
    assert_eq!(
        (row.permission, row.title.as_str(), row.pinned_at.is_some()),
        (Some(Permission::Workspace), "named", true)
    );
    assert_eq!(session.handle.id(), Some(row.id));
}

/// A status and a snapshot hold the row as the store has it when they are answered, a change
/// another writer made included.
#[tokio::test(start_paused = true)]
async fn the_record_in_a_status_and_a_snapshot_holds_the_row_as_the_store_has_it() {
    let session = Setup::new(Vec::new()).open().await;
    session
        .store
        .update_session(session.row.expect("the row"), meka_store::SessionPatch {
            title: Some(Some("from elsewhere".to_string())),
            ..meka_store::SessionPatch::default()
        })
        .await
        .expect("written");
    let status = within(session.handle.status()).await.expect("status");
    assert_eq!(
        status.record.row.map(|row| row.title),
        Some("from elsewhere".to_string())
    );
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    assert_eq!(
        snapshot.session.row.map(|row| row.title),
        Some("from elsewhere".to_string())
    );
}

/// The store titles an untitled session by its first prompt once that row is written: one record
/// is published after it, and none in the turns after.
#[tokio::test(start_paused = true)]
async fn the_derived_title_is_published_once_after_the_first_prompts_row() {
    let session = Setup::new(vec![text_round("one"), text_round("two")])
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("hello there")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let after_prompt: Vec<Arc<Event>> = seen
        .iter()
        .skip_while(|event| !matches!(&***event, Event::Recorded(_)))
        .cloned()
        .collect();
    let titled = records(&after_prompt);
    assert_eq!(titled.len(), 1, "{seen:?}");
    assert_eq!(
        titled[0].row.as_ref().map(|row| row.title.as_str()),
        Some("hello there")
    );
    within(session.handle.start(says("and again")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    assert!(records(&seen).is_empty(), "{seen:?}");
}

/// A level the cell's own set does not admit is refused by that rule, the one every call is
/// judged by, and nothing moves.
#[tokio::test(start_paused = true)]
async fn a_disabled_level_is_refused_by_the_cells_own_set() {
    let session = Setup::new(Vec::new())
        .enabling(
            EnabledPermissions::from_levels([Permission::None, Permission::Read]).expect("a set"),
        )
        .open()
        .await;
    let refused = within(
        session
            .handle
            .set(SettingChange::Level(Permission::Unrestricted)),
    )
    .await;
    assert!(
        matches!(&refused, Err(MekaError::DisabledLevel { level, .. }) if level == "unrestricted"),
        "{refused:?}"
    );
    assert_eq!(session.agent.cells().permission.get(), Permission::Read);
}

/// A profile the installation does not configure and a project the store does not have are
/// refused by their own rules, and nothing moves.
#[tokio::test(start_paused = true)]
async fn an_unknown_profile_and_an_unknown_project_are_refused() {
    let session = Setup::new(Vec::new()).open().await;
    let profile = within(
        session
            .handle
            .set(SettingChange::Profile("missing".to_string())),
    )
    .await;
    assert!(
        matches!(&profile, Err(MekaError::ProfileNotConfigured { name, .. }) if name == "missing"),
        "{profile:?}"
    );
    let project = within(
        session
            .handle
            .set(SettingChange::Project(Some("missing".to_string()))),
    )
    .await;
    assert!(
        matches!(&project, Err(MekaError::UnknownProject { name, .. }) if name == "missing"),
        "{project:?}"
    );
    assert_eq!(session.agent.profile(), "test-profile");
    assert_eq!(session.agent.project(), None);
}

/// The tools a session's turns may call, as its registry lists them.
#[tokio::test(start_paused = true)]
async fn the_tools_are_what_the_turns_may_call() {
    let session = Setup::new(Vec::new())
        .tools(vec![Arc::new(Echo)])
        .open()
        .await;
    let tools = within(session.handle.tools()).await.expect("the tools");
    let echo = tools
        .iter()
        .find(|tool| tool.name == "echo")
        .expect("the echo tool");
    assert_eq!(
        (echo.description.as_str(), echo.permission, echo.deferred),
        ("Say it back.", Permission::Read, false)
    );
}

// Absence.

/// Start `turn` on a session nobody is attached to and see it reach the tool it waits in, with the
/// clock where the turn started: nothing was waited out yet.
async fn started_with_nobody_attached(session: &Opened, reached: &Notify, turn: NewTurn) {
    let start = tokio::time::Instant::now();
    within(session.handle.start(turn)).await.expect("admitted");
    within(reached.notified()).await;
    assert_eq!(
        tokio::time::Instant::now(),
        start,
        "the clock has stood still"
    );
}

/// A session whose turn waits in a tool until it is stopped, and the tool's two signals.
async fn waiting_in_a_tool() -> (Opened, Arc<Notify>, Arc<Notify>) {
    let reached = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "wait", serde_json::json!({}))]),
        text_round("never"),
    ])
    .tools(vec![Arc::new(WaitsToBeStopped {
        reached: Arc::clone(&reached),
        stopped: Arc::clone(&stopped),
    })])
    .open()
    .await;
    (session, reached, stopped)
}

/// How the turn of a session an observer attaches to now ended: from the snapshot when it has,
/// else from the events that follow it.
async fn how_it_ended(session: &Opened) -> TurnClosing {
    let (mut events, snapshot) = attach(&session.handle, Observer::default()).await;
    match snapshot.last_turn {
        Some(closing) if snapshot.turn.is_none() => closing,
        _ => until_ended(&mut events).await.1,
    }
}

/// A held turn nobody has been attached to for the grace is stopped as abandoned.
#[tokio::test(start_paused = true)]
async fn a_held_turn_with_nobody_attached_past_the_grace_is_stopped_as_abandoned() {
    let (session, reached, stopped) = waiting_in_a_tool().await;
    started_with_nobody_attached(&session, &reached, holding_on("wait")).await;
    tokio::time::advance(GRACE + Duration::from_millis(1)).await;
    within(stopped.notified()).await;
    let ended = how_it_ended(&session).await;
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::Abandoned))
    );
}

/// A held turn nobody has been attached to for just short of the grace runs on; an observer that
/// attaches then clears the grace.
#[tokio::test(start_paused = true)]
async fn a_held_turn_with_nobody_attached_just_short_of_the_grace_runs_on() {
    let (session, reached, stopped) = waiting_in_a_tool().await;
    started_with_nobody_attached(&session, &reached, holding_on("wait")).await;
    // The clock runs on by itself while nothing else can, up to just short of the grace.
    let short = GRACE - Duration::from_millis(1);
    assert!(
        tokio::time::timeout(short, stopped.notified())
            .await
            .is_err(),
        "nothing stopped it"
    );
    let (mut events, snapshot) = attach(&session.handle, Observer::default()).await;
    assert!(
        matches!(snapshot.state, SessionState::Busy(_)),
        "{:?}",
        snapshot.state
    );
    tokio::time::advance(GRACE * 2).await;
    within(session.handle.stop(None, CancelReason::Client))
        .await
        .expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.reason, Some(CancelReason::Client));
}

/// An observer that attaches in time clears the grace, and the absence that follows its leaving
/// starts a grace of its own, from then.
#[tokio::test(start_paused = true)]
async fn an_observer_attaching_in_time_clears_the_grace_and_a_later_absence_starts_a_new_one() {
    let (session, reached, stopped) = waiting_in_a_tool().await;
    started_with_nobody_attached(&session, &reached, holding_on("wait")).await;
    tokio::time::advance(GRACE - Duration::from_millis(1)).await;
    let left = tokio::time::Instant::now();
    drop(watch(&session.handle).await);
    // Waited out by the clock alone: the stop comes when the grace that began as the observer
    // left runs out, not when the first would have.
    within(stopped.notified()).await;
    assert_eq!(tokio::time::Instant::now() - left, GRACE);
    let ended = how_it_ended(&session).await;
    assert_eq!(ended.ending.reason, Some(CancelReason::Abandoned));
}

/// A turn that is not held runs on with nobody attached, however long.
#[tokio::test(start_paused = true)]
async fn a_turn_that_is_not_held_runs_on_with_nobody_attached() {
    let (session, reached, stopped) = waiting_in_a_tool().await;
    started_with_nobody_attached(&session, &reached, says("wait")).await;
    assert!(
        tokio::time::timeout(GRACE * 10, stopped.notified())
            .await
            .is_err(),
        "nothing stopped it"
    );
    let (mut events, snapshot) = attach(&session.handle, Observer::default()).await;
    assert!(
        matches!(snapshot.state, SessionState::Busy(_)),
        "{:?}",
        snapshot.state
    );
    within(session.handle.stop(None, CancelReason::Client))
        .await
        .expect("stopped");
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.reason, Some(CancelReason::Client));
}

// Lag.

/// A round that streams `words` words, one part delta each, then holds until `gate` when there is
/// one, and ends.
fn streaming(words: std::ops::Range<usize>, gate: Option<&CancellationToken>) -> Vec<MockEvent> {
    let mut round: Vec<MockEvent> = words
        .map(|n| MockEvent::Text {
            text: format!("{n} "),
        })
        .collect();
    if let Some(gate) = gate {
        round.push(MockEvent::Hold { gate: gate.clone() });
    }
    round.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    });
    round
}

/// More events than an observer's buffer holds, streamed in one round.
const FLOOD: usize = 300;

/// The only observer of a held turn falling behind has the turn stopped at once, as lagging.
#[tokio::test(start_paused = true)]
async fn the_only_observer_of_a_held_turn_falling_behind_stops_it_at_once() {
    let never = CancellationToken::new();
    let closing = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![streaming(0..FLOOD, Some(&never))])
        .trapped(Arc::clone(&closing))
        .open()
        .await;
    let (mut slow, _) = attach(&session.handle, Observer::default()).await;
    let start = tokio::time::Instant::now();
    within(session.handle.start(holding_on("flood")))
        .await
        .expect("admitted");
    // The turn reaches its end without anyone reading: only a stop lets the round go on.
    within(closing.reached.notified()).await;
    closing.open.notify_one();
    let (seen, ended) = until_ended(&mut slow).await;
    assert!(
        seen.iter()
            .any(|event| matches!(**event, Event::Gap { .. })),
        "it fell behind"
    );
    assert_eq!(
        (ended.ending.status, ended.ending.reason),
        (TurnStatus::Canceled, Some(CancelReason::SseLag))
    );
    assert_eq!(
        tokio::time::Instant::now(),
        start,
        "stopped at once, on no timer"
    );
}

/// One of two observers of a held turn falling behind stops nothing: it goes on from its gap.
#[tokio::test(start_paused = true)]
async fn one_of_two_observers_falling_behind_stops_nothing() {
    let between = CancellationToken::new();
    let mut round = streaming(0..200, Some(&between));
    round.pop();
    round.extend(streaming(200..FLOOD, None));
    let session = Setup::new(vec![round]).open().await;
    let (mut slow, _) = attach(&session.handle, Observer::default()).await;
    let (mut reading, _) = attach(&session.handle, Observer::default()).await;
    within(session.handle.start(holding_on("flood")))
        .await
        .expect("admitted");
    seen_until(&mut reading, |event| says_words(event, "199 ")).await;
    between.cancel();
    let (_, ended) = until_ended(&mut reading).await;
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
    let (seen, _) = until_ended(&mut slow).await;
    assert!(
        seen.iter()
            .any(|event| matches!(**event, Event::Gap { .. })),
        "the other fell behind"
    );
}

/// A turn that is not held is not stopped when its only observer falls behind.
#[tokio::test(start_paused = true)]
async fn a_turn_that_is_not_held_is_not_stopped_when_its_observer_falls_behind() {
    let reached = Arc::new(Notify::new());
    let open = Arc::new(Notify::new());
    let mut flood = streaming(0..FLOOD, None);
    flood.pop();
    flood.extend(tool_round(vec![call(
        "call-1",
        "gate",
        serde_json::json!({}),
    )]));
    // A channel of one report keeps the engine a report ahead of the session at most, so the
    // flood has been published by the time the call after it runs.
    let session = Setup::new(vec![flood, text_round("done")])
        .holding(1)
        .tools(vec![Arc::new(Gate {
            reached: Arc::clone(&reached),
            open: Arc::clone(&open),
        })])
        .open()
        .await;
    let (mut slow, _) = attach(&session.handle, Observer::default()).await;
    within(session.handle.start(says("flood")))
        .await
        .expect("admitted");
    within(reached.notified()).await;
    open.notify_one();
    let (seen, ended) = until_ended(&mut slow).await;
    assert!(
        seen.iter()
            .any(|event| matches!(**event, Event::Gap { .. })),
        "it fell behind"
    );
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

// What the audit of the settings and the absence rules added.

/// The deadline of a held turn that ended within its grace does not stop the next turn: a turn
/// that is not held runs on past the moment the first would have been abandoned.
#[tokio::test(start_paused = true)]
async fn the_deadline_a_held_turn_left_does_not_stop_the_next_turn() {
    let reached = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let given_back = Arc::new(Notify::new());
    let session = Setup::new(vec![
        text_round("quick"),
        tool_round(vec![call("call-1", "wait", serde_json::json!({}))]),
        text_round("never"),
    ])
    .tools(vec![Arc::new(WaitsToBeStopped {
        reached: Arc::clone(&reached),
        stopped: Arc::clone(&stopped),
    })])
    .slots(Arc::new(GivenBack(Arc::clone(&given_back))))
    .open()
    .await;
    let start = tokio::time::Instant::now();
    within(session.handle.start(holding_on("quick")))
        .await
        .expect("admitted");
    within(given_back.notified()).await;
    assert_eq!(
        tokio::time::Instant::now(),
        start,
        "the held turn ended within its grace"
    );
    started_with_nobody_attached(&session, &reached, says("wait")).await;
    assert!(
        tokio::time::timeout(GRACE * 2, stopped.notified())
            .await
            .is_err(),
        "nothing stopped it"
    );
}

/// A setting and the tools asked of a session that is closing are answered that it is closed.
#[tokio::test(start_paused = true)]
async fn a_set_and_the_tools_asked_while_the_session_closes_are_answered_that_it_is_closed() {
    let gate = CancellationToken::new();
    let closing = Trap::at(Spot::RowsClose, Act::Hold);
    let session = Setup::new(vec![held(&gate)])
        .trapped(Arc::clone(&closing))
        .open()
        .await;
    within(session.handle.start(says("one")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 1).await;
    let released = session.handle.release();
    // The stopped turn is held at its end, so the session is closing and still serving.
    within(closing.reached.notified()).await;
    let set = within(
        session
            .handle
            .set(SettingChange::Level(Permission::Workspace)),
    )
    .await;
    assert!(matches!(set, Err(MekaError::SessionClosed)), "{set:?}");
    let tools = within(session.handle.tools()).await;
    assert!(matches!(tools, Err(MekaError::SessionClosed)), "{tools:?}");
    closing.open.notify_one();
    within(released).await.expect("released");
}

/// A row read between the store taking the first prompt and the session publishing that row does
/// not take the title's record from those attached: what is owed follows what they were told, not
/// what a read found. Driven through the session's own steps in that order, which the handle
/// cannot pace: the loop's `select` is free to serve a read ahead of the row's report.
#[tokio::test(start_paused = true)]
async fn a_row_read_ahead_of_the_first_prompts_row_does_not_swallow_its_title() {
    let (parts, store, _provider, row) = Setup::new(Vec::new()).parts().await;
    let row = row.expect("the row");
    let (_mailbox, received) = mpsc::unbounded_channel::<Command>();
    let mut session = Session::new(parts, received, Arc::new(OnceLock::new()));
    session.read_the_title_told().await;
    let mut reader = session.publisher.attach(None);
    // The store takes the turn's opening message.
    store
        .save_events_atomic(
            row,
            vec![LogEvent::Append(Message::user("hello there"))],
            None,
        )
        .await
        .expect("the prompt");
    // A read is served first, and finds the title.
    let status = session.status().await.expect("status");
    assert_eq!(
        status.record.row.map(|row| row.title).as_deref(),
        Some("hello there")
    );
    // Then the row is published, the opening message of the turn in flight.
    let turn = Uuid::new_v4();
    let recorded = crate::runtime::history::history(
        &store,
        row,
        crate::runtime::history::HistoryEdge::After(RowPosition(0)),
        10,
    )
    .await
    .expect("history reads")
    .entries
    .pop()
    .expect("the prompt's row");
    session.in_flight = Some(InFlight::new(TurnOpening {
        turn_id: turn,
        source: TurnSource::Client,
        started_at: store.clock().now(),
        permission: Permission::Read,
        opened_on: OpenedOn::Nothing,
    }));
    session.publish(Event::Recorded(Recorded {
        turn_id: Some(turn),
        ..recorded
    }));
    session.title_if_owed().await;
    let told: Vec<String> = std::iter::from_fn(|| reader.next().now_or_never().flatten())
        .filter_map(|published| match &*published.event {
            Event::Session(record) => record.row.as_ref().map(|row| row.title.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(told, ["hello there"]);
}

/// A session opened on a compacted conversation, which holds no words of a person's while its row
/// has a title, tells no title at its next turn's opening: what was told starts from the row.
#[tokio::test(start_paused = true)]
async fn a_session_opened_on_a_compacted_conversation_tells_no_title_at_its_next_turn() {
    let session = Setup::new(vec![text_round("again")])
        .seeded(vec![
            Message::user("earlier words"),
            Message::assistant_text("Earlier."),
        ])
        .compacted()
        .open()
        .await;
    let conversation = session
        .store
        .load_conversation(session.row.expect("the row"))
        .await
        .expect("the conversation");
    assert!(
        conversation.title().is_empty(),
        "the conversation holds no words of a person's"
    );
    assert_eq!(stored_row(&session).await.title, "earlier words");
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("and now")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    assert!(records(&seen).is_empty(), "{seen:?}");
}

/// A title held before the row whose write the store refuses is let go: the record published with
/// the row has none, and the same title set again is a change, written.
#[tokio::test(start_paused = true)]
async fn a_held_title_the_store_refuses_is_let_go_and_written_when_set_again() {
    let session = Setup::new(vec![text_round("hello")])
        .unwritten()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(
        session
            .handle
            .set(SettingChange::Title(Some("named".to_string()))),
    )
    .await
    .expect("held");
    session
        .store
        .run_sql_for_test(
            "CREATE TRIGGER refuse_titles BEFORE UPDATE OF title, pinned_at ON sessions \
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        )
        .await;
    within(session.handle.start(says("hi")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let announced = records(&seen)
        .into_iter()
        .find(|record| record.row.is_some())
        .expect("the row is announced");
    assert_eq!(announced.settings.title, None, "{announced:?}");
    session
        .store
        .run_sql_for_test("DROP TRIGGER refuse_titles")
        .await;
    let record = within(
        session
            .handle
            .set(SettingChange::Title(Some("named".to_string()))),
    )
    .await
    .expect("written");
    assert_eq!(record.row.map(|row| row.title).as_deref(), Some("named"));
}

/// A turn whose task dies as the engine says the session started, after the journal reported the
/// session's row and the engine set its own cell, leaves the session knowing its row: the first
/// record with a row was published, and a change after it writes the row.
#[tokio::test(start_paused = true)]
async fn a_turn_dying_as_it_says_the_session_started_leaves_the_session_knowing_its_row() {
    let session = Setup::new(vec![text_round("after")])
        .unwritten()
        .dying_at_session_started()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let refused = within(session.handle.start(says("one"))).await;
    assert!(
        matches!(&refused, Err(MekaError::Internal(failure)) if failure == TASK_DIED),
        "{refused:?}"
    );
    let id = session.handle.id().expect("the session knows its id");
    let announced = records(&waiting(&mut events));
    assert!(
        announced.iter().any(|record| record.id() == Some(id)),
        "{announced:?}"
    );
    let record = within(
        session
            .handle
            .set(SettingChange::Title(Some("named".to_string()))),
    )
    .await
    .expect("set");
    assert_eq!(record.row.map(|row| row.title).as_deref(), Some("named"));
    let stored = session
        .store
        .session_info(id)
        .await
        .expect("the row reads")
        .expect("the row");
    assert_eq!(stored.title, "named");
}

/// A directory is held as `accept_cwd` answers it and one it refuses is refused; a title is held
/// as `normalize_title` answers it and one it refuses is refused.
#[tokio::test(start_paused = true)]
async fn a_directory_and_a_title_are_held_as_their_acceptors_answer_them() {
    let session = Setup::new(Vec::new()).open().await;
    let directory = tempfile::tempdir().expect("a directory");
    let file = directory.path().join("a file");
    std::fs::write(&file, "").expect("a file");
    let refused = within(session.handle.set(SettingChange::Directory(file))).await;
    assert!(matches!(refused, Err(MekaError::Usage(_))), "{refused:?}");
    std::fs::create_dir(directory.path().join("inner")).expect("a directory within");
    let record = within(session.handle.set(SettingChange::Directory(
        directory.path().join("inner").join(".."),
    )))
    .await
    .expect("the directory");
    assert_eq!(
        record.settings.directory,
        std::fs::canonicalize(directory.path()).expect("its canonical spelling")
    );
    let record = within(session.handle.set(SettingChange::Title(Some(
        "  a \u{7}named\n title ".to_string(),
    ))))
    .await
    .expect("the title");
    assert_eq!(record.settings.title.as_deref(), Some("a named title"));
    let refused = within(session.handle.set(SettingChange::Title(Some(
        "x".repeat(meka_base::conversation::TITLE_CHARS + 1),
    ))))
    .await;
    assert!(matches!(refused, Err(MekaError::Usage(_))), "{refused:?}");
}
