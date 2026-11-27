//! The live half held to the stored half and to the old: each turn run through a runtime over a
//! temporary installation and drawn by `take` from the session's events; read back through the
//! catalog and drawn by `load_history_above`; and drawn by `apply` from the engine's events the
//! session's sink was handed, the two live drawings held equal, whole.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use meka_agent::testing::{answer_round, call, checklist_call_round, complete_round, tool_round};
use meka_base::{
    clock::Clock,
    config::{PromptPadding, TurnEndFact},
    conversation::{ContentBlock, InboxClass, PromptRetention},
    error::Result,
    frontend::FrontendEvent,
    image::ImageSource,
    permission::Permission,
};
use meka_provider::{
    ToolDefinition,
    mock::{MockEvent, MockProvider, MockStopReason, text_round},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::super::{Entry, HISTORY_PAGE_ROWS, Item, RanUnder, Settings, Transcript};
use crate::{
    host::tui::view::Activity,
    runtime::{
        event::{Event, PartEvent, PartKind, Recorded, Row, RowPosition, TurnClosing, TurnEvent},
        handle::{NewInboxItem, NewTurn, SessionHandle, TurnInput, TurnOrigin},
        history::HistoryEdge,
        observer::{Observer, Subscription},
        process::{NewSession, Runtime, Serves, WriteRow},
        prompt::ClientAnswers,
        tree::TaskFilter,
    },
};

/// The installation's `config.toml`: one profile, which the script answers for, at the read level,
/// with work in the background.
const CONFIG: &str = "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                      \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                      [profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n\n[permissions]\n\
                      default = \"read\"\nenabled = [\"read\"]\n\n[background]\nenabled = true\n";

fn clock() -> Clock {
    Clock::following_tokio_for_test("2030-01-01T00:00:00Z".parse().expect("a time"))
}

/// `future`, which must end: under a paused clock the bound is reached only when nothing else can
/// run, which is a deadlock.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3600), future)
        .await
        .expect("nothing waits forever")
}

/// The screen's settings, its turns closed by what they spent, which the two clocks say alike.
fn settings() -> Settings {
    Settings {
        show_session_id_on_create: false,
        turn_end_summary: vec![TurnEndFact::Usage],
        fold_steps: true,
        expand_streaming_thinking: false,
        prompt_padding: PromptPadding::Full,
    }
}

/// The screen's prompt for words typed while nothing runs, drawn as Enter draws it.
fn typed(text: &str) -> Item {
    Item::Prompt {
        text: text.to_string(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Pending,
    }
}

/// The screen's prompt for an item it enqueued while a turn runs, drawn waiting.
fn waiting(text: &str, class: InboxClass, id: Uuid) -> Item {
    Item::Prompt {
        text: text.to_string(),
        class: Some(class),
        inbox_id: Some(id),
        delivered: false,
        ran_under: RanUnder::Pending,
    }
}

/// The screen over a session of a runtime whose sessions run `rounds`: drawn by `take` from the
/// session's events, and by `apply` from the engine's events the session's sink was handed.
struct Screen {
    _root: tempfile::TempDir,
    runtime: Runtime,
    handle: SessionHandle,
    id: Uuid,
    events: Subscription,
    provider: Arc<MockProvider>,
    /// Drawn from the session's events.
    new: Transcript,
    /// The working row's word after each event of the session's that moved it.
    activity: Vec<Activity>,
    /// Drawn from the engine's events.
    old: Arc<Mutex<Transcript>>,
    old_activity: Arc<Mutex<Vec<Activity>>>,
    /// The compactions run between turns, which the screen's loop answers as a command.
    compactions: Vec<Uuid>,
    /// Every event taken, in order.
    seen: Vec<Arc<Event>>,
}

impl Screen {
    async fn open(rounds: Vec<Vec<MockEvent>>, tools: Vec<Arc<dyn meka_tools::Tool>>) -> Self {
        Self::with(rounds, tools, settings(), WriteRow::Now).await
    }

    async fn with(
        rounds: Vec<Vec<MockEvent>>,
        tools: Vec<Arc<dyn meka_tools::Tool>>,
        settings: Settings,
        write_row: WriteRow,
    ) -> Self {
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let factory: meka_provider::ProviderFactory = {
            let provider = Arc::clone(&provider);
            Arc::new(move |_| Arc::clone(&provider) as Arc<dyn meka_provider::Provider>)
        };
        let (root, runtime) = super::super::rows::runtime_for_test(
            CONFIG,
            clock(),
            Serves::Held,
            Some(factory),
            tools,
        )
        .await;
        let old = Arc::new(Mutex::new(Transcript::new(settings.clone())));
        let old_activity = Arc::new(Mutex::new(vec![Activity::Working]));
        runtime.tap_frontends_for_test(Arc::new({
            let old = Arc::clone(&old);
            let old_activity = Arc::clone(&old_activity);
            move |event: &FrontendEvent| {
                old.lock().expect("the old screen").apply(event.clone());
                let mut moved = old_activity.lock().expect("the old working row");
                let mut now = moved.last().copied().unwrap_or(Activity::Working);
                now.note(event);
                if moved.last() != Some(&now) {
                    moved.push(now);
                }
            }
        }));
        let handle = within(runtime.create(NewSession {
            level: Permission::Read,
            approvals: false,
            profile: None,
            project: None,
            directory: root.path().to_path_buf(),
            roots: Vec::new(),
            run_roots: Vec::new(),
            readable_roots: Vec::new(),
            answers: ClientAnswers::default(),
            write_row,
            token_id: None,
        }))
        .await
        .expect("the session");
        let events = within(handle.attach(Observer {
            attends: Some(None),
            keeps_loaded: true,
            misses_nothing: true,
            ..Observer::default()
        }))
        .await
        .expect("attached");
        let mut screen = Self {
            _root: root,
            runtime,
            id: Uuid::nil(),
            handle,
            events,
            provider,
            new: Transcript::new(settings),
            activity: vec![Activity::Working],
            old,
            old_activity,
            compactions: Vec::new(),
            seen: Vec::new(),
        };
        screen.next().await;
        screen.id = screen.handle.id().unwrap_or_default();
        screen
    }

    /// The session's next event, taken.
    async fn next(&mut self) -> Arc<Event> {
        let published = within(self.events.next())
            .await
            .expect("the session goes on");
        self.new.take(&published.event);
        if let Event::Turn(TurnEvent::Started(opening)) = &*published.event
            && opening.source == meka_base::turn::TurnSource::Compaction
        {
            self.compactions.push(opening.turn_id);
        }
        let mut now = self.activity.last().copied().unwrap_or(Activity::Working);
        now.take(&published.event);
        if self.activity.last() != Some(&now) {
            self.activity.push(now);
        }
        self.seen.push(Arc::clone(&published.event));
        published.event
    }

    /// The events up to and including the first `seen` holds for, taken.
    async fn until(&mut self, seen: impl Fn(&Event) -> bool) -> Arc<Event> {
        loop {
            let event = self.next().await;
            if seen(&event) {
                return event;
            }
        }
    }

    /// The events up to the end of the next turn, taken, and what the screen's loop does as a turn
    /// ends: on the old screen it says how a turn that did not succeed ended, a compaction's being
    /// a command's answer; on both it is done.
    async fn ended(&mut self) -> TurnClosing {
        let event = self
            .until(|event| matches!(event, Event::Turn(TurnEvent::Ended(_))))
            .await;
        let Event::Turn(TurnEvent::Ended(closing)) = &*event else {
            unreachable!("the event waited for");
        };
        if !self.compactions.contains(&closing.turn_id) {
            let mut old = self.old.lock().expect("the old screen");
            match closing.ending.status {
                meka_base::turn::TurnStatus::Failed => {
                    if let Some(failure) = &closing.failure {
                        old.push(Item::Error(failure.to_string()));
                    }
                }
                meka_base::turn::TurnStatus::Canceled => {
                    old.push(Item::interrupted());
                }
                meka_base::turn::TurnStatus::Succeeded => {}
            }
        }
        self.both(|screen| {
            screen.flush_turn_end();
            screen.settle_unopened_prompts();
        });
        closing.clone()
    }

    /// Draw on both screens.
    fn both(&mut self, draw: impl Fn(&mut Transcript)) {
        draw(&mut self.new);
        draw(&mut self.old.lock().expect("the old screen"));
    }

    /// Start a turn on `input`, the screen having drawn what was sent.
    async fn start(&mut self, input: TurnInput) {
        within(self.handle.start(NewTurn {
            input,
            origin: TurnOrigin::Person,
            if_unanswered: PromptRetention::Keep,
            held: true,
        }))
        .await
        .expect("the turn is admitted");
    }

    /// Run `words` as a turn the screen sends, typed while nothing runs, to its end.
    async fn typed(&mut self, words: &str) -> TurnClosing {
        self.both(|screen| {
            screen.push(typed(words));
        });
        self.start(TurnInput::words(words.to_string(), Vec::new()).expect("words"))
            .await;
        self.ended().await
    }

    /// Enqueue `body` as the screen does while a turn runs, drawn waiting where it was typed.
    async fn send(&mut self, class: InboxClass, body: &str) -> Uuid {
        let enqueued = within(self.handle.enqueue(NewInboxItem {
            class,
            source: None,
            body: body.to_string(),
            key: None,
        }))
        .await
        .expect("enqueued");
        let id = enqueued.item.id;
        self.both(|screen| {
            screen.push(waiting(body, class, id));
        });
        id
    }

    /// The new screen and the old drew the same items, whole, and moved the working row alike.
    #[track_caller]
    fn assert_paired(&self) {
        self.assert_drawn_alike();
        let old_activity = self
            .old_activity
            .lock()
            .expect("the old working row")
            .clone();
        assert_eq!(
            self.activity, old_activity,
            "the working row moves alike on both"
        );
    }

    /// The new screen and the old drew the same items, whole.
    #[track_caller]
    fn assert_drawn_alike(&self) {
        let new = whole(&self.new);
        let old = whole(&self.old.lock().expect("the old screen"));
        assert!(!new.is_empty(), "nothing was drawn");
        assert_eq!(
            new, old,
            "the session's events draw what the engine's did\nnew: {new:#?}\nold: {old:#?}"
        );
    }

    /// Read the newest page of history into `screen` as the screen does when it opens the session
    /// or reads it again: its turns, its tasks and its pictures, then the page.
    async fn read_back(&self, screen: &mut Transcript) {
        self.read_back_through(screen, self.log_end().await).await;
    }

    /// [`Self::read_back`], the page ending at `end`.
    async fn read_back_through(&self, screen: &mut Transcript, end: Option<i64>) {
        let catalog = self.runtime.catalog();
        screen.set_turn_records(
            within(catalog.turns(self.id, None, usize::MAX))
                .await
                .expect("the turns")
                .turns,
        );
        screen.remember_background_tasks(
            within(self.runtime.tasks().list(TaskFilter {
                session: Some(self.id),
                status: None,
            }))
            .await
            .expect("the tasks"),
        );
        let page = within(catalog.history(
            self.id,
            HistoryEdge::Before(end.map(|end| RowPosition(end + 1))),
            HISTORY_PAGE_ROWS,
        ))
        .await
        .expect("the last page");
        let mut pictures = HashMap::new();
        for entry in &page.entries {
            if let Row::Message { body, .. } = &entry.row {
                for block in &body.content {
                    if let ContentBlock::Image {
                        source: ImageSource::Blob { hash, .. },
                    } = block
                    {
                        let blob = within(catalog.blob(self.id, hash)).await.expect("blob");
                        pictures.insert(
                            hash.clone(),
                            crate::render::tui::Picture::from_bytes(&blob.bytes),
                        );
                    }
                }
            }
        }
        screen.set_pictures(pictures);
        screen.load_history_above(page);
    }

    async fn log_end(&self) -> Option<i64> {
        self.runtime
            .store_for_test()
            .last_log_row(self.id)
            .await
            .expect("the log's end")
    }

    /// The session read back as the screen reads it when it opens it.
    async fn replayed(&self) -> Transcript {
        let mut screen = Transcript::new(settings());
        screen.set_log_end(self.log_end().await);
        self.read_back(&mut screen).await;
        screen
    }

    /// What the live screen drew is what a replay draws, but for the news only the live screen
    /// says, and the live screen read again in place, as a rewind or a fork reads it, draws exactly
    /// what a replay does.
    async fn assert_replays_as_drawn(&mut self) {
        let drawn = without_live_news(shape(&self.new));
        let replay = shape(&self.replayed().await);
        assert!(!drawn.is_empty(), "the run drew nothing");
        assert_eq!(
            drawn, replay,
            "a resumed session reads as the live one did\nlive: {drawn:#?}\nreplay: {replay:#?}"
        );
        let log_end = self.log_end().await;
        let mut screen = std::mem::replace(&mut self.new, Transcript::new(settings()));
        screen.reset(log_end);
        self.read_back(&mut screen).await;
        let reloaded = shape(&screen);
        self.new = screen;
        assert_eq!(
            reloaded, replay,
            "a reload draws the log once, as a replay does\nreloaded: {reloaded:#?}"
        );
    }

    async fn done(self) {
        drop(self.events);
        self.runtime.shutdown().await;
    }
}

/// What a transcript draws, whole: each item, the place of the compaction it is part of, whether
/// it shows open, and whether a reload lets it go for what the replay says in its place.
fn whole(transcript: &Transcript) -> Vec<(Item, Option<usize>, bool, bool)> {
    let entries: Vec<&Entry> = transcript.drawn().collect();
    entries
        .iter()
        .map(|entry| {
            let compaction = entry
                .compaction
                .and_then(|head| entries.iter().position(|other| other.id == head));
            (
                entry.item.clone(),
                compaction,
                entry.expanded,
                entry.left_to_replay,
            )
        })
        .collect()
}

/// What a transcript shows, an item to a line, in the terms the live screen and a replay must
/// agree on: what was said and by whom, how each call ended and what it recorded, and what runs
/// under what. Left out is what the host says on its own account, a call's streamed output, a
/// closing row's facts, and the counts a nudge's row carries, which the log does not record and
/// the replay says in the words it can.
fn shape(transcript: &Transcript) -> Vec<String> {
    transcript
        .drawn()
        .filter_map(|entry| {
            let within = if entry.compaction.is_some() { "  " } else { "" };
            let line = match &entry.item {
                Item::Prompt {
                    text,
                    class,
                    delivered,
                    ran_under,
                    ..
                } => format!("prompt {text:?} {class:?} delivered={delivered} {ran_under:?}"),
                Item::Text { text, .. } => format!("text {text:?}"),
                Item::Thinking { text, ended, .. } => format!("thinking {text:?} ended={ended}"),
                Item::ToolCall {
                    name,
                    input,
                    state,
                    result,
                    result_images,
                    change,
                    exit_code,
                    ..
                } => format!(
                    "call {name} {input:?} {state:?} {result:?} images={result_images} {change:?} \
                     exit={exit_code:?}"
                ),
                Item::Notice { text, .. }
                    if text.starts_with("Checklist: ") && text.contains("continuing") =>
                {
                    "nudge".to_string()
                }
                Item::Notice { level, text } => format!("notice {level:?} {text}"),
                Item::Checklist { items } => format!("checklist {items:?}"),
                Item::Compaction {
                    headline,
                    departures,
                } => format!("compaction {headline} {departures:?}"),
                Item::CompactionSummary { text } => format!("summary {text:?}"),
                Item::TurnEnd(text) => format!(
                    "turn end {}",
                    text.split_whitespace().next().unwrap_or_default()
                ),
                Item::Image(_) => "image".to_string(),
                Item::Banner { .. }
                | Item::SessionId { .. }
                | Item::Log { .. }
                | Item::Error(_)
                | Item::ShellOutput(_) => return None,
            };
            Some(format!("{within}{line}"))
        })
        .collect()
}

/// `shape` without the rows only the live screen says: the cut of an answer an interrupt made.
fn without_live_news(shape: Vec<String>) -> Vec<String> {
    shape
        .into_iter()
        .filter(|line| !line.starts_with("notice Info Interrupted the answer"))
        .collect()
}

/// A tool that returns what it was given, for a round that only has to complete.
struct Echo;

#[async_trait::async_trait]
impl meka_tools::Tool for Echo {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo".to_string(),
            description: "test".to_string(),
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
        Ok(meka_tools::ToolOutput::text(
            format!("echoed {}", input["text"]),
            false,
        ))
    }
}

/// A tool that waits for its gate, standing in for a call a person types beside: it says it was
/// reached, and returns once the test has done what it does meanwhile.
struct Gated {
    name: &'static str,
    reached: Arc<Notify>,
    gate: Arc<Notify>,
}

impl Gated {
    fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            reached: Arc::new(Notify::new()),
            gate: Arc::new(Notify::new()),
        })
    }
}

#[async_trait::async_trait]
impl meka_tools::Tool for Gated {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.to_string(),
            description: "test".to_string(),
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
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.reached.notify_one();
        self.gate.notified().await;
        Ok(meka_tools::ToolOutput::text("ran".to_string(), false))
    }
}

/// Whether `event` starts the result of call `id`: the call runs.
fn runs(event: &Event, id: &str) -> bool {
    matches!(event, Event::Part(PartEvent::Started { kind: PartKind::ToolResult { call }, .. }) if call == id)
}

/// Whether `event` is a row of the person's side carrying a call's result.
fn answers_a_round(event: &Event) -> bool {
    matches!(event, Event::Recorded(Recorded { row: Row::Message { body, .. }, .. }) if body.carries_tool_results())
}

/// Thinking, a round of calls, an answer, over two turns: drawn live as a replay draws them, and
/// as the engine's events drew them.
#[tokio::test(start_paused = true)]
async fn thinking_calls_and_answers_replay_as_drawn_through_the_runtime() {
    let mut thinking_round = vec![
        MockEvent::ThinkingDelta {
            text: "Looking first.".to_string(),
        },
        MockEvent::ThinkingComplete { opaque: None },
        MockEvent::Text {
            text: "Let me look.".to_string(),
        },
    ];
    thinking_round.extend(tool_round(vec![
        call("c1", "echo", serde_json::json!({"text": "one"})),
        call("c2", "echo", serde_json::json!({"text": "two"})),
    ]));
    let mut screen = Screen::open(
        vec![
            thinking_round,
            text_round("Both said."),
            text_round("Second answer."),
        ],
        vec![Arc::new(Echo)],
    )
    .await;
    screen.typed("look at both").await;
    screen.typed("and again").await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A tool that runs in the background until its gate opens, standing in for a long build.
struct Build(Arc<Notify>);

#[async_trait::async_trait]
impl meka_tools::Tool for Build {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "build".to_string(),
            description: "test".to_string(),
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
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.0.notified().await;
        Ok(meka_tools::ToolOutput::text("42 passed".to_string(), false))
    }
}

/// A call that sends `build` to the background.
fn building() -> Vec<MockEvent> {
    tool_round(vec![call(
        "b1",
        "build",
        serde_json::json!({"background": true}),
    )])
}

/// What arrives at a round boundary, a background task's report and a steer another client
/// posted, is drawn where it lands and in the order it is stored.
#[tokio::test(start_paused = true)]
async fn a_report_and_a_steer_at_a_boundary_replay_as_drawn_through_the_runtime() {
    let built = Arc::new(Notify::new());
    let posted = Gated::new("post");
    let finished = Gated::new("await_finished");
    let mut screen = Screen::open(
        vec![
            building(),
            tool_round(vec![
                call("c2", "post", serde_json::json!({})),
                call("c3", "await_finished", serde_json::json!({})),
            ]),
            text_round("Both in."),
        ],
        vec![
            Arc::new(meka_tools::DetachableForTest(Arc::new(Build(Arc::clone(
                &built,
            ))))),
            posted.clone(),
            finished.clone(),
        ],
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("run the suite"));
    });
    screen
        .start(TurnInput::words("run the suite".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| runs(event, "c2")).await;
    within(screen.handle.enqueue(NewInboxItem {
        class: InboxClass::Steer,
        source: Some("test".to_string()),
        body: "also this".to_string(),
        key: None,
    }))
    .await
    .expect("enqueued");
    posted.gate.notify_one();
    screen.until(|event| runs(event, "c3")).await;
    built.notify_one();
    screen
        .until(|event| matches!(event, Event::Task(task) if task.status.is_terminal()))
        .await;
    finished.gate.notify_one();
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A steer the screen drew when it was typed is the turn's once the turn takes it, and reads as
/// the replay draws it, delivered under the turn's level.
#[tokio::test(start_paused = true)]
async fn a_steer_typed_on_the_screen_replays_as_drawn_through_the_runtime() {
    let steered = Gated::new("screen_steer");
    let mut screen = Screen::open(
        vec![
            tool_round(vec![call("c1", "screen_steer", serde_json::json!({}))]),
            text_round("With the tests."),
        ],
        vec![steered.clone()],
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("write it"));
    });
    screen
        .start(TurnInput::words("write it".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| runs(event, "c1")).await;
    screen.send(InboxClass::Steer, "and the tests").await;
    steered.gate.notify_one();
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A checklist built, a reply that leaves it open, the nudge, the edit that closes it: the lists
/// and the nudge are drawn where a replay draws them.
#[tokio::test(start_paused = true)]
async fn a_checklist_and_its_nudge_replay_as_drawn_through_the_runtime() {
    let mut screen = Screen::open(
        vec![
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
        ],
        Vec::new(),
    )
    .await;
    screen.typed("plan and do it").await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A followup typed while a turn runs waits on the screen, and once its turn opens is drawn where
/// a replay draws that turn's opening.
#[tokio::test(start_paused = true)]
async fn a_followup_replays_as_drawn_through_the_runtime() {
    let ran = Gated::new("wait");
    let mut screen = Screen::open(
        vec![
            tool_round(vec![call("c1", "wait", serde_json::json!({}))]),
            text_round("First."),
            text_round("Second."),
        ],
        vec![ran.clone()],
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("first"));
    });
    screen
        .start(TurnInput::words("first".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| runs(event, "c1")).await;
    screen.send(InboxClass::Followup, "then this").await;
    ran.gate.notify_one();
    screen.ended().await;
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A compaction between turns is drawn where a replay draws its boundary, in the same words, with
/// the turns it replaced still above it.
#[tokio::test(start_paused = true)]
async fn a_compaction_between_turns_replays_as_drawn_through_the_runtime() {
    let mut screen = Screen::open(
        vec![
            text_round("First answer."),
            text_round("Second answer."),
            text_round("Nothing to keep."),
            text_round("A summary of both."),
            text_round("After it."),
        ],
        Vec::new(),
    )
    .await;
    screen.typed("one").await;
    screen.typed("two").await;
    let compacting = screen
        .handle
        .compact(crate::runtime::edits::Compact::default());
    screen.ended().await;
    within(compacting).await.expect("compacted");
    screen.typed("three").await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A scheduled fire and an invocation open turns nobody typed: each is said as the stage
/// direction a replay says, the invocation's words under it.
#[tokio::test(start_paused = true)]
async fn a_fire_and_an_invocation_replay_as_drawn_through_the_runtime() {
    let mut screen = Screen::open(
        vec![text_round("Checked."), text_round("Ran the skill.")],
        Vec::new(),
    )
    .await;
    fire(&screen, "check the build", chrono::Duration::zero(), 1).await;
    screen.handle.wake();
    screen.ended().await;
    screen
        .start(
            TurnInput::sent(
                vec![ContentBlock::Invocation {
                    kind: meka_base::conversation::InvocationKind::Skill,
                    name: "release".to_string(),
                    directive: "for 0.88".to_string(),
                    text: "[Skill: release]\nsteps\n\nfor 0.88".to_string(),
                }],
                Vec::new(),
            )
            .expect("an invocation"),
        )
        .await;
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// Queue a fire of `prompt` for the screen's session, `late` past when it was due and standing for
/// `occurrences`.
async fn fire(screen: &Screen, prompt: &str, late: chrono::Duration, occurrences: u32) {
    let now = screen.runtime.store_for_test().clock().now();
    screen
        .runtime
        .store_for_test()
        .schedule_store()
        .queue_fire_for_test(screen.id, prompt, meka_base::inbox::Fire {
            schedule_id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
            gate_output: None,
            occurrences,
            due_at: now - late,
            fired_at: now,
        })
        .await
        .expect("queue the fire");
}

/// A checklist call and a steer in one batch: the list the batch left is drawn after its results
/// and ahead of the steer that rode them, as a replay draws the message.
#[tokio::test(start_paused = true)]
async fn a_batch_s_checklist_and_a_steer_behind_it_replay_as_drawn_through_the_runtime() {
    let posted = Gated::new("post");
    let mut screen = Screen::open(
        vec![
            tool_round(vec![
                call(
                    "add-1",
                    "checklist_add",
                    serde_json::json!({"items": ["write the tests"]}),
                ),
                call("c2", "post", serde_json::json!({})),
            ]),
            complete_round("edit-1", 1),
            text_round("Done, docs too."),
        ],
        vec![posted.clone()],
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("plan it"));
    });
    screen
        .start(TurnInput::words("plan it".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| runs(event, "c2")).await;
    within(screen.handle.enqueue(NewInboxItem {
        class: InboxClass::Steer,
        source: Some("test".to_string()),
        body: "and the docs".to_string(),
        key: None,
    }))
    .await
    .expect("enqueued");
    posted.gate.notify_one();
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A steer that arrives while the nudged reply is written rides the nudge: the nudge is said,
/// then the steer, as a replay of the nudge's message draws them.
#[tokio::test(start_paused = true)]
async fn a_steer_riding_a_nudge_replays_as_drawn_through_the_runtime() {
    let gate = CancellationToken::new();
    let mut screen = Screen::open(
        vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["write the tests"]}),
            ),
            vec![
                MockEvent::Hold { gate: gate.clone() },
                MockEvent::Text {
                    text: "I have planned it.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            complete_round("edit-1", 1),
            answer_round("done", MockStopReason::EndTurn),
        ],
        Vec::new(),
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(answers_a_round).await;
    within(screen.provider.streams_reach(2)).await;
    within(screen.handle.enqueue(NewInboxItem {
        class: InboxClass::Steer,
        source: Some("test".to_string()),
        body: "and name the file".to_string(),
        key: None,
    }))
    .await
    .expect("enqueued");
    gate.cancel();
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// Whether `event` streams `words` into the answer.
fn streams(event: &Event, words: &str) -> bool {
    matches!(event, Event::Part(PartEvent::Delta { delta: crate::runtime::event::PartDelta::Text(text), .. }) if text == words)
}

/// An interrupt that cuts an answer mid-stream: what had streamed stays as the answer so far, the
/// message follows it, and the turn answers it, live as on a replay, and its notice where the
/// engine's events drew it.
#[tokio::test(start_paused = true)]
async fn an_interrupt_that_cuts_an_answer_replays_as_drawn_through_the_runtime() {
    let gate = CancellationToken::new();
    let mut screen = Screen::open(
        vec![
            vec![
                MockEvent::Text {
                    text: "the first half".to_string(),
                },
                MockEvent::Hold { gate: gate.clone() },
                MockEvent::Text {
                    text: " and the rest, never sent".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("carrying on with your message"),
        ],
        Vec::new(),
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| streams(event, "the first half")).await;
    within(screen.handle.enqueue(NewInboxItem {
        class: InboxClass::Interrupt,
        source: Some("test".to_string()),
        body: "stop, do this instead".to_string(),
        key: None,
    }))
    .await
    .expect("enqueued");
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// An interrupt that lands before anything streamed joins the prompt it cut, which the log then
/// holds once, with the message behind it.
#[tokio::test(start_paused = true)]
async fn an_interrupt_that_joins_its_prompt_replays_as_drawn_through_the_runtime() {
    let gate = CancellationToken::new();
    let mut screen = Screen::open(
        vec![
            vec![
                MockEvent::Hold { gate: gate.clone() },
                MockEvent::Text {
                    text: "late".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("carrying on"),
        ],
        Vec::new(),
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    within(screen.provider.streams_reach(1)).await;
    within(screen.handle.enqueue(NewInboxItem {
        class: InboxClass::Interrupt,
        source: Some("test".to_string()),
        body: "actually, this".to_string(),
        key: None,
    }))
    .await
    .expect("enqueued");
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A steer typed on the screen while the model still writes the reply before a round of calls
/// lands after the round's results: drawn where it was typed while it waits, then where it
/// landed, as a replay of the log draws it.
#[tokio::test(start_paused = true)]
async fn a_steer_typed_during_a_reply_replays_where_it_landed_through_the_runtime() {
    let gate = CancellationToken::new();
    let mut reply = vec![
        MockEvent::Text {
            text: "Let me look.".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
    ];
    reply.extend(tool_round(vec![call(
        "c1",
        "echo",
        serde_json::json!({"text": "one"}),
    )]));
    let mut screen = Screen::open(vec![reply, text_round("With the tests.")], vec![Arc::new(
        Echo,
    )])
    .await;
    screen.both(|screen| {
        screen.push(typed("write it"));
    });
    screen
        .start(TurnInput::words("write it".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| streams(event, "Let me look.")).await;
    screen.send(InboxClass::Steer, "and the tests").await;
    gate.cancel();
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A turn the provider fails says its error as the screen's loop says one, then its closing row,
/// on both screens.
#[tokio::test(start_paused = true)]
async fn a_failed_turn_says_its_error_then_its_end_through_the_runtime() {
    let mut screen = Screen::open(
        vec![vec![
            MockEvent::Text {
                text: "Half of it".to_string(),
            },
            MockEvent::Fail {
                message: "the provider is down".to_string(),
            },
        ]],
        Vec::new(),
    )
    .await;
    let closing = screen.typed("work").await;
    assert_eq!(closing.ending.status, meka_base::turn::TurnStatus::Failed);
    assert!(
        matches!(
            screen
                .new
                .tail()
                .iter()
                .rev()
                .nth(1)
                .map(|entry| &entry.item),
            Some(Item::Error(_))
        ),
        "{:#?}",
        shape(&screen.new)
    );
    screen.assert_drawn_alike();
    // The engine ends a stream that failed as a thought, which the old working row reads as work;
    // the runtime tells no thought that showed nothing, so the new one keeps the answer's word.
    assert_eq!(screen.activity, [Activity::Working, Activity::Answering]);
    assert_eq!(*screen.old_activity.lock().expect("the old working row"), [
        Activity::Working,
        Activity::Answering,
        Activity::Working
    ]);
    screen.done().await;
}

/// A turn the person stops says it was interrupted, then its closing row, on both screens.
#[tokio::test(start_paused = true)]
async fn a_stopped_turn_says_it_was_interrupted_then_its_end_through_the_runtime() {
    let gate = CancellationToken::new();
    let mut screen = Screen::open(
        vec![vec![
            MockEvent::Text {
                text: "Half".to_string(),
            },
            MockEvent::Hold { gate: gate.clone() },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]],
        Vec::new(),
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| streams(event, "Half")).await;
    within(
        screen
            .handle
            .stop(None, meka_base::turn::CancelReason::Client),
    )
    .await
    .expect("stopped");
    let closing = screen.ended().await;
    assert_eq!(closing.ending.status, meka_base::turn::TurnStatus::Canceled);
    screen.assert_paired();
    screen.done().await;
}

/// A call a stream announced on an attempt it then retried, which did not come again, goes: the
/// round runs what its message holds.
#[tokio::test(start_paused = true)]
async fn a_call_a_retried_stream_left_behind_goes_through_the_runtime() {
    let mut screen = Screen::open(
        vec![
            vec![
                MockEvent::ToolUseStart {
                    id: "c1".to_string(),
                    name: "echo".to_string(),
                },
                MockEvent::FailStream {
                    message: "the stream broke".to_string(),
                },
            ],
            text_round("Fine after all."),
        ],
        vec![Arc::new(Echo)],
    )
    .await;
    screen.typed("work").await;
    assert!(
        !shape(&screen.new)
            .iter()
            .any(|line| line.starts_with("call ")),
        "{:#?}",
        shape(&screen.new)
    );
    screen.assert_drawn_alike();
    // Nothing is told as the attempt fails: no part of it is dropped ahead of the retry's words.
    let at = |found: &dyn Fn(&Event) -> bool| screen.seen.iter().position(|event| found(event));
    let retried = at(&|event| streams(event, "Fine after all.")).expect("the retry's words");
    assert!(
        !screen.seen[..retried]
            .iter()
            .any(|event| matches!(&**event, Event::Part(PartEvent::Dropped { .. }))),
        "{:#?}",
        screen.seen
    );
    // The engine ends a failed attempt as a thought, which the old working row reads as work;
    // the runtime tells nothing of an attempt it retries, so the new one names the call until the
    // retry's first words.
    assert_eq!(screen.activity, [
        Activity::Working,
        Activity::UsingTool,
        Activity::Answering,
        Activity::Working
    ]);
    assert_eq!(*screen.old_activity.lock().expect("the old working row"), [
        Activity::Working,
        Activity::UsingTool,
        Activity::Working,
        Activity::Answering,
        Activity::Working
    ]);
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A thought the provider redacted, a thought counted and never shown, a reply with nothing in
/// it, and a round a reply cut short at its token limit are said as the engine's events said them
/// and as a replay says them.
#[tokio::test(start_paused = true)]
async fn a_redacted_thought_no_answer_and_a_stop_after_calls_replay_as_drawn_through_the_runtime() {
    let mut screen = Screen::open(
        vec![
            vec![
                MockEvent::RedactedThinking {
                    data: "sealed".to_string(),
                },
                MockEvent::ToolUseStart {
                    id: "c1".to_string(),
                    name: "echo".to_string(),
                },
                MockEvent::ToolUseEnd {
                    input: serde_json::json!({"text": "one"}),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::MaxTokens,
                },
            ],
            text_round("Cut, then done."),
            vec![
                MockEvent::ThinkingProgress {
                    estimated_tokens: Some(5),
                },
                MockEvent::ThinkingComplete { opaque: None },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("Now it says something."),
        ],
        vec![Arc::new(Echo)],
    )
    .await;
    screen.typed("work").await;
    screen.typed("and say nothing").await;
    let drawn = shape(&screen.new);
    for said in [
        "thinking",
        "notice Info The model returned no answer",
        "call echo",
        "notice Info Reply ",
    ] {
        assert!(
            drawn.iter().any(|line| line.starts_with(said)),
            "{said}: {drawn:#?}"
        );
    }
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A fire that ran late is said with how late it ran, which only the live screen knows: from the
/// fire's item the session told before the row that carries it.
#[tokio::test(start_paused = true)]
async fn a_late_fire_says_how_late_it_ran_through_the_runtime() {
    let mut screen = Screen::open(vec![text_round("Checked.")], Vec::new()).await;
    fire(&screen, "check the build", chrono::Duration::hours(2), 3).await;
    screen.handle.wake();
    screen.ended().await;
    screen.assert_paired();
    let drawn = shape(&screen.new);
    let replay = shape(&screen.replayed().await);
    assert_ne!(
        drawn.first(),
        replay.first(),
        "only the live screen says how late a fire ran"
    );
    screen.done().await;
}

/// The pictures the composer drew of an invocation's images are what its opening shows, the row
/// holding the images by the hash they rest under.
#[tokio::test(start_paused = true)]
async fn an_invocation_s_images_show_the_pictures_offered_through_the_runtime() {
    use base64::Engine as _;
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        4,
        4,
        image::Rgba([9, 9, 9, 255]),
    ))
    .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
    .expect("encode");
    let image = ImageSource::Base64 {
        media_type: "image/png".to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(&png),
    };
    let mut screen = Screen::open(vec![text_round("Looked.")], Vec::new()).await;
    let offered = crate::render::tui::Picture::from_source(&image);
    screen.both(|screen| screen.offer_pictures(vec![offered.clone()]));
    screen
        .start(
            TurnInput::sent(
                vec![ContentBlock::Invocation {
                    kind: meka_base::conversation::InvocationKind::Skill,
                    name: "look".to_string(),
                    directive: String::new(),
                    text: "[Skill: look]".to_string(),
                }],
                vec![image],
            )
            .expect("an invocation"),
        )
        .await;
    screen.ended().await;
    assert!(
        screen
            .new
            .tail()
            .iter()
            .any(|entry| entry.item == Item::Image(offered.clone())),
        "{:#?}",
        shape(&screen.new)
    );
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A session whose row its first turn writes is announced once, as the engine announced it.
#[tokio::test(start_paused = true)]
async fn a_session_written_by_its_first_turn_is_announced_once_through_the_runtime() {
    let mut screen = Screen::with(
        vec![text_round("One."), text_round("Two.")],
        Vec::new(),
        Settings {
            show_session_id_on_create: true,
            ..settings()
        },
        WriteRow::AtFirstTurn,
    )
    .await;
    screen.typed("one").await;
    screen.typed("two").await;
    let announced = screen
        .new
        .tail()
        .iter()
        .filter(|entry| matches!(entry.item, Item::SessionId { .. }))
        .count();
    assert_eq!(announced, 1, "{:#?}", whole(&screen.new));
    screen.assert_paired();
    screen.done().await;
}

/// A prompt whose opening row never lands, its save refused, and whose turn ends before anything
/// streamed, takes the level its turn opened under as the turn ends, as the engine's opening gave
/// it.
#[tokio::test(start_paused = true)]
async fn a_prompt_whose_opening_never_lands_takes_its_turn_s_level_through_the_runtime() {
    let mut screen = Screen::open(
        vec![vec![MockEvent::Fail {
            message: "the provider is down".to_string(),
        }]],
        Vec::new(),
    )
    .await;
    screen
        .runtime
        .store_for_test()
        .run_sql_for_test(
            "CREATE TRIGGER refused BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT, 'refused'); \
             END",
        )
        .await;
    screen.typed("work").await;
    assert!(
        screen
            .new
            .tail()
            .iter()
            .any(|entry| matches!(entry.item, Item::Prompt {
                ran_under: RanUnder::Level(Permission::Read),
                ..
            })),
        "{:#?}",
        whole(&screen.new)
    );
    screen.assert_paired();
    screen.done().await;
}

/// A compaction between turns that fails draws nothing of its end: the command that asked for it
/// answers.
#[tokio::test(start_paused = true)]
async fn a_compaction_that_fails_draws_nothing_of_its_end_through_the_runtime() {
    let mut screen = Screen::open(
        vec![
            text_round("First answer."),
            vec![MockEvent::Fail {
                message: "the provider is down".to_string(),
            }],
            vec![MockEvent::Fail {
                message: "the provider is down".to_string(),
            }],
        ],
        Vec::new(),
    )
    .await;
    screen.typed("one").await;
    let before = whole(&screen.new);
    let compacting = screen
        .handle
        .compact(crate::runtime::edits::Compact::default());
    let closing = screen.ended().await;
    assert_ne!(
        closing.ending.status,
        meka_base::turn::TurnStatus::Succeeded
    );
    assert!(within(compacting).await.is_err(), "the compaction failed");
    assert_eq!(whole(&screen.new), before, "nothing of the end is drawn");
    screen.assert_paired();
    screen.done().await;
}

/// The items a failed inbox turn put off are one notice, said after the failure's row and the
/// turn's closing row, as the screen's loop says them; the rest is drawn as the engine's events
/// drew it.
#[tokio::test(start_paused = true)]
async fn a_failed_inbox_turn_says_when_its_items_are_tried_again_after_its_end_through_the_runtime()
{
    let mut screen = Screen::open(
        vec![vec![MockEvent::FailExhausted {
            message: "out of credit".to_string(),
            resets_after_secs: None,
        }]],
        Vec::new(),
    )
    .await;
    within(screen.handle.enqueue(NewInboxItem {
        class: InboxClass::Followup,
        source: Some("test".to_string()),
        body: "when you can".to_string(),
        key: None,
    }))
    .await
    .expect("enqueued");
    screen.ended().await;
    let drawn = whole(&screen.new);
    let (said, rest) = drawn.split_last().expect("something drawn");
    assert!(
        matches!(&said.0, Item::Notice { text, .. } if text.starts_with("Trying the message again at")),
        "{drawn:#?}"
    );
    assert!(
        matches!(
            rest.iter()
                .rev()
                .take(2)
                .map(|row| &row.0)
                .collect::<Vec<_>>()[..],
            [Item::TurnEnd(_), Item::Error(_)]
        ),
        "{drawn:#?}"
    );
    assert_eq!(rest, whole(&screen.old.lock().expect("the old screen")));
    screen.done().await;
}

/// An item a failed inbox turn gave up on is said, after the failure's row and the turn's closing
/// row, as the screen's loop says it.
#[tokio::test(start_paused = true)]
async fn a_failed_inbox_turn_says_what_it_gave_up_on_after_its_end_through_the_runtime() {
    let mut screen = Screen::open(
        vec![vec![MockEvent::Fail {
            message: "the request is wrong".to_string(),
        }]],
        Vec::new(),
    )
    .await;
    let item = within(screen.handle.enqueue(NewInboxItem {
        class: InboxClass::Followup,
        source: Some("test".to_string()),
        body: "when you can".to_string(),
        key: None,
    }))
    .await
    .expect("enqueued")
    .item
    .id;
    screen.ended().await;
    // What the screen's loop does with an item given up on before it says so.
    screen
        .old
        .lock()
        .expect("the old screen")
        .mark_withdrawn(&[item]);
    let drawn = whole(&screen.new);
    let (said, rest) = drawn.split_last().expect("something drawn");
    assert!(
        matches!(&said.0, Item::Notice { level: meka_base::frontend::NoticeLevel::Warn, text } if text.starts_with("Gave up on a message: ")),
        "{drawn:#?}"
    );
    assert_eq!(rest, whole(&screen.old.lock().expect("the old screen")));
    screen.done().await;
}

/// After a turn, what the stream has handed over reaches the log's end: what a reload reads
/// history again up to.
#[tokio::test(start_paused = true)]
async fn what_the_stream_handed_over_reaches_the_log_s_end_through_the_runtime() {
    let mut screen = Screen::open(vec![text_round("One.")], Vec::new()).await;
    screen.typed("one").await;
    assert_eq!(
        screen.new.handed_through(),
        screen.log_end().await.map(RowPosition)
    );
    screen.done().await;
}

// The events of a turn built by hand, for the rules a script cannot reach, each held against what
// `apply` draws of the engine's events that stand for them where it draws them.

fn turn_id() -> Uuid {
    Uuid::from_u128(7)
}

fn opened() -> Event {
    Event::Turn(TurnEvent::Started(crate::runtime::event::TurnOpening {
        turn_id: turn_id(),
        source: meka_base::turn::TurnSource::Client,
        started_at: "2030-01-01T00:00:00Z".parse().expect("a time"),
        permission: Permission::Read,
        opened_on: crate::runtime::event::OpenedOn::Nothing,
    }))
}

/// A turn's end as the session tells it, built in one place.
fn closing(status: meka_base::turn::TurnStatus) -> TurnClosing {
    let usage = meka_base::turn::TurnUsage::default();
    TurnClosing {
        turn_id: turn_id(),
        source: meka_base::turn::TurnSource::Client,
        ended_at: "2030-01-01T00:01:00Z".parse().expect("a time"),
        ending: match status {
            meka_base::turn::TurnStatus::Succeeded => meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                usage,
            ),
            meka_base::turn::TurnStatus::Failed => meka_base::turn::TurnEnding::failed(
                &meka_base::error::MekaError::Provider("down".to_string()),
                usage,
            ),
            meka_base::turn::TurnStatus::Canceled => {
                meka_base::turn::TurnEnding::canceled(usage, meka_base::turn::CancelReason::Client)
            }
        },
        tree_usage: usage,
        refusal_text: None,
        prompt_withdrawn: false,
        position: RowPosition(0),
        failure: None,
    }
}

/// A row of the turn at `position`: what `turn` said, written by `written_in`.
fn row_of(position: i64, turn: Uuid, written_in: Uuid, row: Row) -> Event {
    Event::Recorded(Recorded {
        position: RowPosition(position),
        turn_id: Some(turn),
        written_in: Some(written_in),
        at: "2030-01-01T00:00:00Z".parse().expect("a time"),
        row,
        preview: None,
    })
}

fn said(position: i64, role: meka_base::conversation::Role, content: Vec<ContentBlock>) -> Event {
    said_with(position, role, content, None)
}

fn said_with(
    position: i64,
    role: meka_base::conversation::Role,
    content: Vec<ContentBlock>,
    reply: Option<meka_base::conversation::ReplyRecord>,
) -> Event {
    row_of(position, turn_id(), turn_id(), Row::Message {
        body: Arc::new(meka_base::conversation::Message {
            role,
            content,
            provider_fields: None,
        }),
        reply,
    })
}

fn inbox_block(id: u128, body: &str) -> ContentBlock {
    ContentBlock::Inbox {
        item_id: Some(Uuid::from_u128(id)),
        class: Some(InboxClass::Interrupt),
        source: None,
        body: body.to_string(),
        text: body.to_string(),
    }
}

fn words(text: &str) -> ContentBlock {
    ContentBlock::Text {
        text: text.to_string(),
        provider_fields: None,
    }
}

fn context() -> ContentBlock {
    ContentBlock::TurnContext {
        text: "context".to_string(),
    }
}

fn notice(kind: crate::runtime::event::NoticeKind) -> Event {
    Event::Notice(crate::runtime::event::Notice {
        level: meka_base::frontend::NoticeLevel::Info,
        text: "Said behind it".to_string(),
        kind,
    })
}

/// A screen that took `events`, after the person typed `typed_words`.
fn taken(typed_words: &str, events: &[Event]) -> Transcript {
    let mut screen = Transcript::new(settings());
    screen.push(typed(typed_words));
    for event in events {
        screen.take(event);
    }
    screen
}

/// A screen that applied `events`, after the person typed `typed_words`.
fn applied(typed_words: &str, events: Vec<FrontendEvent>) -> Transcript {
    let mut screen = Transcript::new(settings());
    screen.push(typed(typed_words));
    for event in events {
        screen.apply(event);
    }
    screen
}

/// The last text of the notices `screen` drew, in order, with what is drawn around them.
fn lines(screen: &Transcript) -> Vec<String> {
    shape(screen)
}

/// A nudge that asks for a visible reply has no notice of its own, so it holds no place: a notice
/// told after it is drawn after what rode on it.
#[test]
fn a_visible_reply_nudge_holds_no_place() {
    use meka_base::conversation::{NudgeKind, Role};
    let nudge = |kind| {
        said(3, Role::User, vec![
            ContentBlock::Nudge {
                kind,
                text: "go on".to_string(),
            },
            inbox_block(1, "and this"),
        ])
    };
    let held = |kind| {
        lines(&taken("work", &[
            opened(),
            said(1, Role::User, vec![context(), words("work")]),
            said(2, Role::Assistant, vec![words("thinking aloud")]),
            nudge(kind),
            notice(crate::runtime::event::NoticeKind::StageDirection),
        ]))
    };
    let checklist = held(NudgeKind::Checklist);
    let visible = held(NudgeKind::VisibleReply);
    let at = |drawn: &[String]| {
        drawn
            .iter()
            .position(|line| line.ends_with("Said behind it"))
            .expect("the notice is drawn")
    };
    assert!(
        at(&checklist) < checklist.len() - 1,
        "a checklist nudge holds its place: {checklist:#?}"
    );
    assert_eq!(
        at(&visible),
        visible.len() - 1,
        "a visible-reply nudge holds none: {visible:#?}"
    );
}

/// What arrives at an ordinary round's end holds no place, and a place nobody took is given up by
/// the turn's next part: a notice after either lands at the end.
#[test]
fn a_place_is_held_only_behind_an_interrupt_and_given_up_by_the_next_part() {
    use meka_base::conversation::{ReplyCut, ReplyRecord, Role};
    let record = |cut| ReplyRecord {
        stop: None,
        cut,
        model: None,
        profile: None,
        usage: None,
        provider_fields: None,
    };
    let text_part = Event::Part(PartEvent::Delta {
        part: crate::runtime::event::PartRef {
            turn_id: Some(turn_id()),
            message: crate::runtime::event::MessageRef(9),
            index: 0,
        },
        delta: crate::runtime::event::PartDelta::Text("going on".to_string()),
    });
    let drawn = |cut, between: Option<Event>| {
        let mut events = vec![
            opened(),
            said(1, Role::User, vec![context(), words("work")]),
            said_with(2, Role::Assistant, vec![words("half")], Some(record(cut))),
            said(3, Role::User, vec![inbox_block(1, "and this")]),
        ];
        events.extend(between);
        events.push(notice(crate::runtime::event::NoticeKind::Advisory));
        lines(&taken("work", &events))
    };
    let at = |drawn: &[String]| {
        drawn
            .iter()
            .position(|line| line.ends_with("Said behind it"))
            .expect("the notice is drawn")
    };
    let interrupted = drawn(Some(ReplyCut::Interrupted), None);
    assert!(
        at(&interrupted) < interrupted.len() - 1,
        "behind an interrupt the place is held: {interrupted:#?}"
    );
    let ordinary = drawn(None, None);
    assert_eq!(
        at(&ordinary),
        ordinary.len() - 1,
        "an ordinary round's arrivals hold none: {ordinary:#?}"
    );
    let given_up = drawn(Some(ReplyCut::Interrupted), Some(text_part));
    assert_eq!(
        at(&given_up),
        given_up.len() - 1,
        "a place given up takes nothing: {given_up:#?}"
    );
}

/// A row a join wrote holds the row it took back with what joined it: only what joined is drawn,
/// where `apply` drew the blocks the engine added to the opening, its interrupt's notice ahead of
/// them.
#[test]
fn a_joined_row_draws_only_what_joined_it_as_apply_does() {
    use meka_base::conversation::Role;
    let opening = vec![context(), inbox_block(1, "first")];
    let mut joined = opening.clone();
    joined.push(inbox_block(2, "then this"));
    let new = taken("work", &[
        opened(),
        said(1, Role::User, opening.clone()),
        row_of(2, turn_id(), turn_id(), Row::Join {
            rows: vec![RowPosition(1)..=RowPosition(1)],
        }),
        said(3, Role::User, joined),
        notice(crate::runtime::event::NoticeKind::Advisory),
        Event::Turn(TurnEvent::Ended(closing(
            meka_base::turn::TurnStatus::Succeeded,
        ))),
    ]);
    let old = applied("work", vec![
        FrontendEvent::TurnStarted { turn_id: turn_id() },
        FrontendEvent::TurnOpened {
            permission: Permission::Read,
        },
        FrontendEvent::MessageAppended {
            message: meka_base::conversation::Message {
                role: Role::User,
                content: opening,
                provider_fields: None,
            },
            outcomes: Vec::new(),
            late: Vec::new(),
        },
        FrontendEvent::Notice(meka_base::frontend::Notice::info("Said behind it")),
        FrontendEvent::InboxAppended {
            blocks: vec![inbox_block(2, "then this")],
            late: Vec::new(),
        },
        FrontendEvent::TurnEnded {
            turn_id: turn_id(),
            ending: closing(meka_base::turn::TurnStatus::Succeeded).ending,
        },
    ]);
    assert_eq!(whole(&new), whole(&old));
}

/// A compaction ahead of the turn's opening stands ahead of the prompt the turn opens with, which
/// takes the turn's level only once the opening row lands, as `apply` draws it.
#[test]
fn a_compaction_ahead_of_the_opening_stands_above_its_prompt_as_apply_draws_it() {
    use meka_base::conversation::Role;
    let record = meka_base::conversation::CompactionRecord::for_test();
    let new = taken("work", &[
        opened(),
        row_of(1, turn_id(), turn_id(), Row::Compaction {
            record: record.clone(),
            generation: 1,
        }),
        said(2, Role::User, vec![context(), words("work")]),
    ]);
    let old = applied("work", vec![
        FrontendEvent::TurnStarted { turn_id: turn_id() },
        FrontendEvent::Compacted {
            id: "c".to_string(),
            record,
            generation: 1,
        },
        FrontendEvent::TurnOpened {
            permission: Permission::Read,
        },
    ]);
    assert!(
        matches!(
            whole(&new).first().map(|row| &row.0),
            Some(Item::Compaction { .. })
        ),
        "{:#?}",
        whole(&new)
    );
    assert_eq!(whole(&new), whole(&old));
}

/// A call whose result was drawn stays when a part of it is dropped: only a call still written or
/// running never ran.
#[test]
fn a_call_that_ran_stays_when_its_part_is_dropped_as_apply_draws_it() {
    use crate::runtime::event::{MessageRef, PartRef};
    let part = |message, index| PartRef {
        turn_id: Some(turn_id()),
        message: MessageRef(message),
        index,
    };
    let result = ContentBlock::ToolResult {
        tool_use_id: "c1".to_string(),
        content: vec![meka_base::conversation::ToolResultContent::Text {
            text: "ran".to_string(),
        }],
        is_error: false,
        display: None,
    };
    let new = taken("work", &[
        opened(),
        Event::Part(PartEvent::Started {
            part: part(1, 0),
            kind: PartKind::ToolUse {
                call: "c1".to_string(),
                name: "echo".to_string(),
            },
        }),
        Event::Part(PartEvent::Completed {
            part: part(1, 0),
            block: Box::new(ContentBlock::ToolUse {
                id: "c1".to_string(),
                name: "echo".to_string(),
                input: serde_json::json!({}),
                unparsed: None,
                provider_fields: None,
            }),
            live: None,
        }),
        Event::Part(PartEvent::Started {
            part: part(2, 0),
            kind: PartKind::ToolResult {
                call: "c1".to_string(),
            },
        }),
        Event::Part(PartEvent::Completed {
            part: part(2, 0),
            block: Box::new(result.clone()),
            live: None,
        }),
        Event::Part(PartEvent::Dropped { part: part(2, 0) }),
    ]);
    let old = applied("work", vec![
        FrontendEvent::TurnStarted { turn_id: turn_id() },
        FrontendEvent::TurnOpened {
            permission: Permission::Read,
        },
        FrontendEvent::ToolCallComposing {
            id: "c1".to_string(),
            name: "echo".to_string(),
        },
        FrontendEvent::ToolCallStarted {
            id: "c1".to_string(),
            name: "echo".to_string(),
            input: serde_json::json!({}),
            display_summary: None,
            unparsed: None,
        },
        FrontendEvent::ToolCallCompleted {
            id: "c1".to_string(),
            name: "echo".to_string(),
            is_error: false,
            content: vec![meka_base::conversation::ToolResultContent::Text {
                text: "ran".to_string(),
            }],
            metadata: None,
            display: None,
        },
    ]);
    assert!(
        whole(&new)
            .iter()
            .any(|row| matches!(row.0, Item::ToolCall { .. })),
        "{:#?}",
        whole(&new)
    );
    assert_eq!(whole(&new), whole(&old));
}

/// A copy a compaction kept that stands alone repeats a row said before, and draws nothing live,
/// where the same row written by the turn that said it is drawn.
#[test]
fn a_kept_copy_standing_alone_draws_nothing() {
    use meka_base::conversation::Role;
    let earlier = Uuid::from_u128(3);
    let reply = |written_in| {
        row_of(1, earlier, written_in, Row::Message {
            body: Arc::new(meka_base::conversation::Message {
                role: Role::Assistant,
                content: vec![words("said before")],
                provider_fields: None,
            }),
            reply: None,
        })
    };
    let kept = taken("work", &[opened(), reply(turn_id())]);
    assert!(
        !shape(&kept).iter().any(|line| line.contains("said before")),
        "{:#?}",
        shape(&kept)
    );
    let said_here = taken("work", &[opened(), reply(earlier)]);
    assert!(
        shape(&said_here)
            .iter()
            .any(|line| line.contains("said before")),
        "{:#?}",
        shape(&said_here)
    );
}

/// Items put off outside a turn, an opening the session refused, say the refusal once and when
/// they are tried again in one notice, as the screen's loop says a refused opening.
#[test]
fn items_put_off_outside_a_turn_say_the_refusal_then_one_notice() {
    let not_before: chrono::DateTime<chrono::Utc> = "2030-01-01T00:05:00Z".parse().expect("a time");
    let put_off = |id: u128| {
        Event::Inbox(crate::runtime::event::InboxChange {
            item: meka_base::inbox::InboxItem {
                id: Uuid::from_u128(id),
                session_id: Uuid::from_u128(1),
                class: InboxClass::Followup,
                origin: meka_base::inbox::InboxOrigin::Sent { source: None },
                body: "when you can".to_string(),
                created_at: "2030-01-01T00:00:00Z".parse().expect("a time"),
                attempts: 1,
                not_before: Some(not_before),
                last_error: None,
                appended_at: None,
                delivered_at: None,
                withdrawn_at: None,
                failure: None,
            },
            was: Some(meka_base::inbox::InboxState::Pending),
            replaces: None,
            withdrawal: None,
            failure: Some(Arc::new(meka_base::error::MekaError::Provider(
                "down".to_string(),
            ))),
        })
    };
    let mut screen = Transcript::new(settings());
    screen.take(&put_off(1));
    screen.take(&put_off(2));
    let drawn: Vec<Item> = whole(&screen).into_iter().map(|row| row.0).collect();
    assert!(
        matches!(&drawn[..], [Item::Error(error), Item::Notice { text, .. }]
            if error == "provider error: down" && text.starts_with("Trying the 2 messages again at")),
        "{drawn:#?}"
    );
}

/// Rows history holds that were never handed over raise the position a reload reads up to.
#[test]
fn rows_never_handed_over_raise_what_a_reload_reads_up_to() {
    let mut screen = Transcript::new(settings());
    screen.take(&said(4, meka_base::conversation::Role::Assistant, vec![
        words("one"),
    ]));
    screen.take(&Event::HistoryChanged {
        position: RowPosition(9),
        because: crate::runtime::event::HistoryChange::Unread,
    });
    assert_eq!(screen.handed_through(), Some(RowPosition(9)));
}

/// An observer that attaches while a turn runs reads history up to its snapshot's position, then
/// takes the snapshot and what follows, as the screen does: the opening history drew is not drawn
/// again and the rows after it are the turn's later ones, the call running at the attach is drawn
/// from the reply so far, and the whole reads as the screen that watched the turn from its start
/// drew it.
#[tokio::test(start_paused = true)]
async fn an_observer_attached_mid_turn_reads_history_then_its_snapshot_through_the_runtime() {
    let ran = Gated::new("wait");
    let mut stopped_short = call("c1", "wait", serde_json::json!({}));
    stopped_short.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::MaxTokens,
    });
    let mut screen = Screen::open(vec![stopped_short, text_round("Checked.")], vec![
        ran.clone(),
    ])
    .await;
    fire(&screen, "check the build", chrono::Duration::zero(), 1).await;
    screen.handle.wake();
    screen.until(|event| runs(event, "c1")).await;
    let mut late = within(screen.handle.attach(Observer {
        misses_nothing: true,
        ..Observer::default()
    }))
    .await
    .expect("attached");
    let attached = within(late.next()).await.expect("the snapshot");
    let Event::Attached(snapshot) = &*attached.event else {
        panic!("the snapshot comes first: {:?}", attached.event);
    };
    assert!(snapshot.turn.is_some(), "the turn is in flight");
    let through = Some(snapshot.position.0).filter(|position| *position > 0);
    let mut drawn = Transcript::new(settings());
    drawn.set_log_end(through);
    screen.read_back_through(&mut drawn, through).await;
    drawn.take(&attached.event);
    ran.gate.notify_one();
    screen.ended().await;
    loop {
        let published = within(late.next()).await.expect("the session goes on");
        drawn.take(&published.event);
        if matches!(&*published.event, Event::Turn(TurnEvent::Ended(_))) {
            break;
        }
    }
    let late_shape = without_live_news(shape(&drawn));
    for said_once in ["notice Info Schedule", "notice Info Reply "] {
        assert_eq!(
            late_shape
                .iter()
                .filter(|line| line.starts_with(said_once))
                .count(),
            1,
            "{said_once}: {late_shape:#?}"
        );
    }
    assert_eq!(late_shape, without_live_news(shape(&screen.new)));
    drop(late);
    screen.done().await;
}

/// A prompt whose opening row never lands takes the level its turn opened under at the turn's
/// first part, as the engine's opening gave it before anything streamed.
#[tokio::test(start_paused = true)]
async fn a_prompt_whose_opening_never_lands_takes_its_level_at_the_first_part_through_the_runtime()
{
    let gate = CancellationToken::new();
    let mut screen = Screen::open(
        vec![vec![
            MockEvent::Text {
                text: "Half".to_string(),
            },
            MockEvent::Hold { gate: gate.clone() },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::EndTurn,
            },
        ]],
        Vec::new(),
    )
    .await;
    screen
        .runtime
        .store_for_test()
        .run_sql_for_test(
            "CREATE TRIGGER refused BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT, 'refused'); \
             END",
        )
        .await;
    screen.both(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| streams(event, "Half")).await;
    screen.assert_drawn_alike();
    gate.cancel();
    screen.ended().await;
    screen.assert_paired();
    screen.done().await;
}

/// A call nothing will run goes as its part is dropped, while the turn still runs, as `apply`
/// takes it out when the engine drops it.
#[test]
fn a_call_nothing_will_run_goes_when_its_part_is_dropped_as_apply_draws_it() {
    let part = crate::runtime::event::PartRef {
        turn_id: Some(turn_id()),
        message: crate::runtime::event::MessageRef(1),
        index: 0,
    };
    let new = taken("work", &[
        opened(),
        Event::Part(PartEvent::Started {
            part,
            kind: PartKind::ToolUse {
                call: "c1".to_string(),
                name: "echo".to_string(),
            },
        }),
        Event::Part(PartEvent::Dropped { part }),
    ]);
    let old = applied("work", vec![
        FrontendEvent::TurnStarted { turn_id: turn_id() },
        FrontendEvent::TurnOpened {
            permission: Permission::Read,
        },
        FrontendEvent::ToolCallComposing {
            id: "c1".to_string(),
            name: "echo".to_string(),
        },
        FrontendEvent::ToolCallDropped {
            id: "c1".to_string(),
            started: false,
        },
    ]);
    assert_eq!(whole(&new), whole(&old));
    assert!(
        !whole(&new)
            .iter()
            .any(|row| matches!(row.0, Item::ToolCall { .. })),
        "{:#?}",
        whole(&new)
    );
}

/// What stopped a reply that made calls is its turn's: a turn whose rounds ended before their
/// results were written leaves nothing for the next turn's results to say.
#[test]
fn a_reply_s_stop_is_not_said_in_the_next_turn() {
    use meka_base::conversation::{ReplyRecord, Role, Stop, StopReason};
    let stopped = said_with(
        2,
        Role::Assistant,
        vec![ContentBlock::ToolUse {
            id: "c1".to_string(),
            name: "echo".to_string(),
            input: serde_json::json!({}),
            unparsed: None,
            provider_fields: None,
        }],
        Some(ReplyRecord {
            stop: Some(Stop::of(StopReason::MaxTokens)),
            cut: None,
            model: None,
            profile: None,
            usage: None,
            provider_fields: None,
        }),
    );
    let answered = said(5, Role::User, vec![ContentBlock::ToolResult {
        tool_use_id: "c2".to_string(),
        content: Vec::new(),
        is_error: false,
        display: None,
    }]);
    let drawn = shape(&taken("work", &[
        opened(),
        said(1, Role::User, vec![context(), words("work")]),
        stopped,
        Event::Turn(TurnEvent::Ended(closing(
            meka_base::turn::TurnStatus::Failed,
        ))),
        opened(),
        said(4, Role::User, vec![context(), words("again")]),
        answered,
    ]));
    assert!(
        !drawn
            .iter()
            .any(|line| line.starts_with("notice Info Reply ")),
        "{drawn:#?}"
    );
}

/// What an observer is handed as it attaches to a session at `position`, whose list is `checklist`
/// and which has no row and no turn in flight.
fn snapshot(position: i64, checklist: Vec<meka_base::checklist::ChecklistItem>) -> Event {
    use crate::runtime::event::{
        EventId, ProfileFit, SessionRecord, SessionSettings, SessionState, Snapshot,
    };
    Event::Attached(Box::new(Snapshot {
        session: SessionRecord {
            settings: SessionSettings {
                level: Permission::Read,
                approvals: false,
                profile: "mock".to_string(),
                project: None,
                directory: std::path::PathBuf::from("/"),
                roots: Vec::new(),
                title: None,
                pinned: false,
            },
            row: None,
            profile: ProfileFit {
                refused: None,
                reads_images: false,
            },
        },
        state: SessionState::Idle,
        turn: None,
        last_turn: None,
        prompts: Vec::new(),
        checklist,
        context: None,
        children_at_work: Vec::new(),
        position: RowPosition(position),
        event: EventId(0),
    }))
}

fn listed() -> Vec<meka_base::checklist::ChecklistItem> {
    vec![meka_base::checklist::ChecklistItem {
        id: 1,
        text: "write the tests".to_string(),
        status: meka_base::checklist::ChecklistStatus::Pending,
        reason: None,
        task: None,
    }]
}

/// An observer that attaches anew starts from nothing: the turn it watched before, what that
/// turn put off and where its rows reached are not its, and the snapshot says where history
/// reaches and the list the session holds, which is drawn as the agent announces it at launch.
#[test]
fn an_attach_starts_from_nothing_but_its_snapshot() {
    let mut screen = Transcript::new(settings());
    for event in [
        opened(),
        said(9, meka_base::conversation::Role::User, vec![
            context(),
            words("work"),
        ]),
        items_put_off(1),
        snapshot(4, listed()),
        Event::Turn(TurnEvent::Ended(closing(
            meka_base::turn::TurnStatus::Failed,
        ))),
    ] {
        screen.take(&event);
    }
    assert_eq!(screen.handed_through(), Some(RowPosition(4)));
    let drawn: Vec<Item> = whole(&screen).into_iter().map(|row| row.0).collect();
    assert!(
        matches!(&drawn[..], [Item::Checklist { items }] if *items == listed()),
        "{drawn:#?}"
    );
}

/// An inbox item put off for a failure, its turn's or a refused opening's.
fn items_put_off(id: u128) -> Event {
    Event::Inbox(crate::runtime::event::InboxChange {
        item: meka_base::inbox::InboxItem {
            id: Uuid::from_u128(id),
            session_id: Uuid::from_u128(1),
            class: InboxClass::Followup,
            origin: meka_base::inbox::InboxOrigin::Sent { source: None },
            body: "when you can".to_string(),
            created_at: "2030-01-01T00:00:00Z".parse().expect("a time"),
            attempts: 1,
            not_before: Some("2030-01-01T00:05:00Z".parse().expect("a time")),
            last_error: None,
            appended_at: None,
            delivered_at: None,
            withdrawn_at: None,
            failure: None,
        },
        was: Some(meka_base::inbox::InboxState::Pending),
        replaces: None,
        withdrawal: None,
        failure: Some(Arc::new(meka_base::error::MekaError::Provider(
            "down".to_string(),
        ))),
    })
}

/// A refusal is said once for its run of items put off, and again for the next run, which another
/// event ends.
#[test]
fn a_refusal_is_said_again_for_the_next_run_of_items_it_put_off() {
    let mut screen = Transcript::new(settings());
    for event in [
        items_put_off(1),
        items_put_off(2),
        Event::Context {
            used: 1,
            window: None,
        },
        items_put_off(3),
    ] {
        screen.take(&event);
    }
    let drawn: Vec<Item> = whole(&screen).into_iter().map(|row| row.0).collect();
    assert!(
        matches!(&drawn[..], [
            Item::Error(_),
            Item::Notice { text: first, .. },
            Item::Error(_),
            Item::Notice { text: second, .. },
        ] if first.starts_with("Trying the 2 messages again at")
            && second.starts_with("Trying the message again at")),
        "{drawn:#?}"
    );
}

/// A place is taken only by the notice its row waits for: an advisory told behind a checklist
/// nudge is drawn at the end, and the stage direction that follows still takes the place.
#[test]
fn a_place_is_taken_only_by_the_notice_its_row_waits_for() {
    use meka_base::conversation::{NudgeKind, Role};
    let advisory = Event::Notice(crate::runtime::event::Notice {
        level: meka_base::frontend::NoticeLevel::Info,
        text: "An advisory".to_string(),
        kind: crate::runtime::event::NoticeKind::Advisory,
    });
    let drawn = lines(&taken("work", &[
        opened(),
        said(1, Role::User, vec![context(), words("work")]),
        said(2, Role::Assistant, vec![words("thinking aloud")]),
        said(3, Role::User, vec![
            ContentBlock::Nudge {
                kind: NudgeKind::Checklist,
                text: "go on".to_string(),
            },
            inbox_block(1, "and this"),
        ]),
        advisory,
        notice(crate::runtime::event::NoticeKind::StageDirection),
    ]));
    let at = |text: &str| {
        drawn
            .iter()
            .position(|line| line.ends_with(text))
            .expect("the notice is drawn")
    };
    let rider = drawn
        .iter()
        .position(|line| line.starts_with("prompt \"and this\""))
        .expect("the rider");
    assert_eq!(at("An advisory"), drawn.len() - 1, "{drawn:#?}");
    assert!(at("Said behind it") < rider, "{drawn:#?}");
}

/// A failed turn whose end carries no failure, which the session closes with an ending of its own
/// when nothing recorded how the turn ended, draws its closing row with no error row ahead of it,
/// as the engine's end of a turn that returned with no error does.
#[test]
fn a_failed_turn_whose_end_carries_no_failure_draws_its_closing_row() {
    let closed = closing(meka_base::turn::TurnStatus::Failed);
    assert!(closed.failure.is_none());
    let new = taken("work", &[
        opened(),
        said(1, meka_base::conversation::Role::User, vec![
            context(),
            words("work"),
        ]),
        Event::Turn(TurnEvent::Ended(closed.clone())),
    ]);
    let mut old = applied("work", vec![
        FrontendEvent::TurnStarted { turn_id: turn_id() },
        FrontendEvent::TurnOpened {
            permission: Permission::Read,
        },
        FrontendEvent::TurnEnded {
            turn_id: turn_id(),
            ending: closed.ending,
        },
    ]);
    old.flush_turn_end();
    assert!(
        matches!(whole(&new).last().map(|row| &row.0), Some(Item::TurnEnd(_))),
        "{:#?}",
        whole(&new)
    );
    assert_eq!(whole(&new), whole(&old));
}

/// A session that has its row as the screen attaches is not announced when a record of it comes:
/// it was created before.
#[tokio::test(start_paused = true)]
async fn a_session_with_its_row_as_the_screen_attaches_is_not_announced_through_the_runtime() {
    let mut screen = Screen::with(
        Vec::new(),
        Vec::new(),
        Settings {
            show_session_id_on_create: true,
            ..settings()
        },
        WriteRow::Now,
    )
    .await;
    within(
        screen
            .handle
            .set(crate::runtime::handle::SettingChange::Title(Some(
                "named".to_string(),
            ))),
    )
    .await
    .expect("titled");
    screen
        .until(|event| matches!(event, Event::Session(record) if record.row.is_some()))
        .await;
    assert!(
        !screen
            .new
            .tail()
            .iter()
            .any(|entry| matches!(entry.item, Item::SessionId { .. })),
        "{:#?}",
        whole(&screen.new)
    );
    screen.done().await;
}

/// An interrupt typed on this screen that cuts an answer: the screen drew it waiting where it was
/// typed, and its notice stands ahead of it once the turn takes it, as the engine's events drew
/// them.
#[tokio::test(start_paused = true)]
async fn an_interrupt_typed_here_that_cuts_an_answer_replays_as_drawn_through_the_runtime() {
    let gate = CancellationToken::new();
    let mut screen = Screen::open(
        vec![
            vec![
                MockEvent::Text {
                    text: "the first half".to_string(),
                },
                MockEvent::Hold { gate: gate.clone() },
                MockEvent::Text {
                    text: " and the rest, never sent".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("carrying on with your message"),
        ],
        Vec::new(),
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| streams(event, "the first half")).await;
    screen
        .send(InboxClass::Interrupt, "stop, do this instead")
        .await;
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// An interrupt typed on this screen that joins the prompt it cut: its notice stands ahead of it.
#[tokio::test(start_paused = true)]
async fn an_interrupt_typed_here_that_joins_its_prompt_replays_as_drawn_through_the_runtime() {
    let gate = CancellationToken::new();
    let mut screen = Screen::open(
        vec![
            vec![
                MockEvent::Hold { gate: gate.clone() },
                MockEvent::Text {
                    text: "late".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            text_round("carrying on"),
        ],
        Vec::new(),
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    within(screen.provider.streams_reach(1)).await;
    screen.send(InboxClass::Interrupt, "actually, this").await;
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A steer typed on this screen that rides a checklist nudge: the nudge's direction stands ahead
/// of it.
#[tokio::test(start_paused = true)]
async fn a_steer_typed_here_riding_a_nudge_replays_as_drawn_through_the_runtime() {
    let gate = CancellationToken::new();
    let mut screen = Screen::open(
        vec![
            checklist_call_round(
                "add-1",
                "checklist_add",
                serde_json::json!({"items": ["write the tests"]}),
            ),
            vec![
                MockEvent::Hold { gate: gate.clone() },
                MockEvent::Text {
                    text: "I have planned it.".to_string(),
                },
                MockEvent::MessageEnd {
                    stop_reason: MockStopReason::EndTurn,
                },
            ],
            complete_round("edit-1", 1),
            answer_round("done", MockStopReason::EndTurn),
        ],
        Vec::new(),
    )
    .await;
    screen.both(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(answers_a_round).await;
    within(screen.provider.streams_reach(2)).await;
    screen.send(InboxClass::Steer, "and name the file").await;
    gate.cancel();
    screen.ended().await;
    screen.assert_paired();
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A place held for a notice stays where it was when an entry is put in ahead of it: the list the
/// agent announced while the first page was read, put in where it was announced once the page
/// lands, leaves the interrupt's notice ahead of what the interrupt brought in.
#[test]
fn a_held_place_moves_with_an_entry_put_in_ahead_of_it() {
    use meka_base::conversation::{ReplyCut, ReplyRecord, Role};
    let mut screen = Transcript::new(settings());
    screen.set_log_end(Some(5));
    screen.push(typed("work"));
    for event in [
        opened(),
        Event::Checklist(listed()),
        said(6, Role::User, vec![context(), words("work")]),
        said_with(
            7,
            Role::Assistant,
            vec![words("half")],
            Some(ReplyRecord {
                stop: None,
                cut: Some(ReplyCut::Interrupted),
                model: None,
                profile: None,
                usage: None,
                provider_fields: None,
            }),
        ),
        said(8, Role::User, vec![inbox_block(1, "and this")]),
    ] {
        screen.take(&event);
    }
    screen.load_history_above(crate::runtime::history::HistoryPage {
        entries: Vec::new(),
        more: false,
        position: RowPosition(5),
    });
    screen.take(&notice(crate::runtime::event::NoticeKind::Advisory));
    let drawn = lines(&screen);
    let notice_at = drawn
        .iter()
        .position(|line| line.ends_with("Said behind it"))
        .expect("the notice");
    assert!(
        drawn
            .get(notice_at + 1)
            .is_some_and(|line| line.starts_with("prompt \"and this\"")),
        "{drawn:#?}"
    );
    assert!(
        drawn.iter().any(|line| line.starts_with("checklist")),
        "{drawn:#?}"
    );
}
