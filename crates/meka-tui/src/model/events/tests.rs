//! The transcript drawn from a session's events: each turn run through a runtime over a temporary
//! installation and drawn by `take` from the session's events, then read back through the catalog
//! and drawn by `load_history_above`, live and resumed held equal; and the screen's rules on the
//! events a session publishes, built by hand.

use std::{collections::HashMap, sync::Arc, time::Duration};

use meka_agent::testing::{answer_round, call, checklist_call_round, complete_round, tool_round};
use meka_base::{
    clock::Clock,
    config::{PromptPadding, TurnEndFact},
    conversation::{ContentBlock, InboxClass, PromptRetention, ResultDisplay, ToolResultContent},
    error::Result,
    image::ImageSource,
    permission::Permission,
};
use meka_provider::{
    ToolDefinition,
    mock::{MockEvent, MockProvider, MockStopReason, text_round},
};
use meka_runtime::{
    event::{
        Event, LiveExtras, MessageRef, PartDelta, PartEvent, PartKind, PartRef, Recorded, Row,
        RowPosition, TurnClosing, TurnEvent,
    },
    handle::{NewInboxItem, NewTurn, SessionHandle, TurnInput, TurnOrigin},
    history::HistoryEdge,
    observer::{Observer, Subscription},
    process::{NewSession, Runtime, Serves, WriteRow},
    prompt::ClientAnswers,
    tree::TaskFilter,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::super::{Entry, HISTORY_PAGE_ROWS, Item, RanUnder, Settings, ToolState, Transcript};
use crate::view::Activity;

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

/// The screen over a session of a runtime whose sessions run `rounds`, drawn by `take` from the
/// session's events.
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
    /// ends: it is done.
    async fn ended(&mut self) -> TurnClosing {
        let event = self
            .until(|event| matches!(event, Event::Turn(TurnEvent::Ended(_))))
            .await;
        let Event::Turn(TurnEvent::Ended(closing)) = &*event else {
            unreachable!("the event waited for");
        };
        self.draw(|screen| {
            screen.flush_turn_end();
            screen.settle_unopened_prompts();
        });
        closing.clone()
    }

    /// Draw on the screen what the screen's loop draws of its own.
    fn draw(&mut self, draw: impl Fn(&mut Transcript)) {
        draw(&mut self.new);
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
        self.draw(|screen| {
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
        self.draw(|screen| {
            screen.push(waiting(body, class, id));
        });
        id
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
                            meka_host::render::tui::Picture::from_bytes(&blob.bytes),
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
    transcript.drawn().filter_map(line_of).collect()
}

/// What `transcript` draws, an item to a line: [`shape`]'s lines, with what the screen says of its
/// own that `shape` leaves out, an error and a session's announcement, in their places.
fn said_lines(transcript: &Transcript) -> Vec<String> {
    transcript
        .drawn()
        .filter_map(|entry| match &entry.item {
            Item::Error(text) => Some(format!("error {text}")),
            Item::SessionId { label, .. } => Some(format!("session {label}")),
            _ => line_of(entry),
        })
        .collect()
}

/// The line [`shape`] gives `entry`, if it gives one.
fn line_of(entry: &Entry) -> Option<String> {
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
}

/// Whether, among what `transcript` draws, the notice whose line ends with `notice` stands right
/// ahead of the prompt saying `prompt`; a checklist nudge's direction is the line `nudge`.
fn stands_ahead(transcript: &Transcript, notice: &str, prompt: &str) -> bool {
    let lines = said_lines(transcript);
    lines
        .iter()
        .position(|line| (line.starts_with("notice ") || line == "nudge") && line.ends_with(notice))
        .and_then(|at| lines.get(at + 1))
        .is_some_and(|next| next.starts_with(&format!("prompt {prompt:?}")))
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

/// Thinking, a round of calls, an answer, over two turns: drawn live as a replay draws them.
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
    screen.draw(|screen| {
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
    screen.draw(|screen| {
        screen.push(typed("write it"));
    });
    screen
        .start(TurnInput::words("write it".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| runs(event, "c1")).await;
    screen.send(InboxClass::Steer, "and the tests").await;
    steered.gate.notify_one();
    screen.ended().await;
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
    screen.draw(|screen| {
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
        .compact(meka_runtime::edits::Compact::default());
    screen.ended().await;
    within(compacting).await.expect("compacted");
    screen.typed("three").await;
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
    screen.handle.wake_for_test();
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
    screen.draw(|screen| {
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
    screen.draw(|screen| {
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
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// Whether `event` streams `words` into the answer.
fn streams(event: &Event, words: &str) -> bool {
    matches!(event, Event::Part(PartEvent::Delta { delta: meka_runtime::event::PartDelta::Text(text), .. }) if text == words)
}

/// An interrupt that cuts an answer mid-stream: what had streamed stays as the answer so far, the
/// message follows it, and the turn answers it, live as on a replay, its notice ahead of the
/// message.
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
    screen.draw(|screen| {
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
    assert!(
        stands_ahead(
            &screen.new,
            "Interrupted the answer to read a message from 'test'.",
            "stop, do this instead"
        ),
        "{:#?}",
        said_lines(&screen.new)
    );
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
    screen.draw(|screen| {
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
    assert!(
        stands_ahead(
            &screen.new,
            "Interrupted the answer to read a message from 'test'.",
            "actually, this"
        ),
        "{:#?}",
        said_lines(&screen.new)
    );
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
    screen.draw(|screen| {
        screen.push(typed("write it"));
    });
    screen
        .start(TurnInput::words("write it".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| streams(event, "Let me look.")).await;
    screen.send(InboxClass::Steer, "and the tests").await;
    gate.cancel();
    screen.ended().await;
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A turn the provider fails says its error in the words its record keeps, the provider's own text
/// under them, then its closing row.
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
    assert_eq!(said_lines(&screen.new), [
        "prompt \"work\" None delivered=true Level(Read)",
        "text \"Half of it\"",
        "error the provider rejected or failed this turn\nthe provider is down",
        "turn end Failed",
    ]);
    // The runtime tells no thought that showed nothing, so the working row keeps the answer's
    // word.
    assert_eq!(screen.activity, [Activity::Working, Activity::Answering]);
    screen.done().await;
}

/// A turn the person stops says it was interrupted, then its closing row.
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
    screen.draw(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| streams(event, "Half")).await;
    within(screen.handle.stop(None)).await.expect("stopped");
    let closing = screen.ended().await;
    assert_eq!(closing.ending.status, meka_base::turn::TurnStatus::Canceled);
    assert_eq!(said_lines(&screen.new), [
        "prompt \"work\" None delivered=true Level(Read)",
        "text \"Half\"",
        "notice Warn Interrupted",
        "turn end Interrupted",
    ]);
    screen.done().await;
}

/// A failed turn's error reads the same live and replayed: the sentence its record keeps, a
/// refusal with its remedy as the record words it, and under it, live alone, the provider's own
/// text, which the record leaves out.
#[tokio::test(start_paused = true)]
async fn a_failed_turn_s_error_reads_the_same_live_and_replayed_through_the_runtime() {
    let errors = |transcript: &Transcript| -> Vec<String> {
        transcript
            .drawn()
            .filter_map(|entry| match &entry.item {
                Item::Error(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    for (failing, provider_said) in [
        (
            MockEvent::FailLoginSpent {
                account: "mock".to_string(),
                message: "THE_TOKEN_WAS_REFUSED".to_string(),
            },
            "THE_TOKEN_WAS_REFUSED",
        ),
        (
            MockEvent::Fail {
                message: "THE_PROVIDER_IS_DOWN".to_string(),
            },
            "THE_PROVIDER_IS_DOWN",
        ),
    ] {
        let mut screen = Screen::open(vec![vec![failing]], Vec::new()).await;
        screen.typed("work").await;
        let replayed = errors(&screen.replayed().await);
        let [recorded] = replayed.as_slice() else {
            panic!("one error replayed: {replayed:?}");
        };
        assert!(!recorded.contains(provider_said), "{recorded}");
        assert_eq!(errors(&screen.new), [format!(
            "{recorded}\n{provider_said}"
        )]);
        screen.done().await;
    }
}

/// A failed turn's error is drawn where the live screen drew it on a replay and on a reload in
/// place, once, in the words the turn's record keeps, whether or not the summary draws a closing
/// row after it.
#[tokio::test(start_paused = true)]
async fn a_failed_turn_s_error_is_drawn_once_on_a_replay_and_a_reload_through_the_runtime() {
    for summary in [vec![TurnEndFact::Usage], Vec::new()] {
        let closes = !summary.is_empty();
        let mut screen = Screen::with(
            vec![vec![
                MockEvent::Text {
                    text: "Half of it".to_string(),
                },
                MockEvent::Fail {
                    message: "the provider is down".to_string(),
                },
            ]],
            Vec::new(),
            Settings {
                turn_end_summary: summary,
                ..settings()
            },
            WriteRow::Now,
        )
        .await;
        screen.typed("work").await;
        let failure = within(screen.runtime.catalog().turns(screen.id, None, usize::MAX))
            .await
            .expect("the turns")
            .turns
            .first()
            .and_then(|turn| turn.error.clone())
            .expect("the failure recorded");
        let error = format!(
            "error {}",
            failure
                .failure
                .sentence(meka_base::error::MekaError::sentence)
        );
        let mut expected = vec![
            "prompt \"work\" None delivered=true Level(Read)".to_string(),
            "text \"Half of it\"".to_string(),
            error,
        ];
        if closes {
            expected.push("turn end Failed".to_string());
            assert_eq!(said_lines(&screen.replayed().await), expected);
        }
        let log_end = screen.log_end().await;
        let mut reloaded = std::mem::replace(&mut screen.new, Transcript::new(settings()));
        reloaded.reset(log_end);
        screen.read_back(&mut reloaded).await;
        assert_eq!(said_lines(&reloaded), expected, "closes: {closes}");
        screen.done().await;
    }
}

/// A turn the person stopped reads on a replay and on a reload in place as it did live:
/// `Interrupted`, once, then its closing row when the summary draws one.
#[tokio::test(start_paused = true)]
async fn a_stopped_turn_replays_as_drawn_through_the_runtime() {
    for summary in [vec![TurnEndFact::Usage], Vec::new()] {
        let closes = !summary.is_empty();
        let gate = CancellationToken::new();
        let mut screen = Screen::with(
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
            Settings {
                turn_end_summary: summary,
                ..settings()
            },
            WriteRow::Now,
        )
        .await;
        screen.draw(|screen| {
            screen.push(typed("work"));
        });
        screen
            .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
            .await;
        screen.until(|event| streams(event, "Half")).await;
        within(screen.handle.stop(None)).await.expect("stopped");
        screen.ended().await;
        let mut expected = vec![
            "prompt \"work\" None delivered=true Level(Read)",
            "text \"Half\"",
            "notice Warn Interrupted",
        ];
        if closes {
            expected.push("turn end Interrupted");
            assert_eq!(said_lines(&screen.replayed().await), expected);
        }
        assert_eq!(said_lines(&screen.new), expected, "live");
        let log_end = screen.log_end().await;
        let mut reloaded = std::mem::replace(&mut screen.new, Transcript::new(settings()));
        reloaded.reset(log_end);
        screen.read_back(&mut reloaded).await;
        assert_eq!(said_lines(&reloaded), expected, "closes: {closes}");
        screen.done().await;
    }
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
    assert_eq!(said_lines(&screen.new), [
        "prompt \"work\" None delivered=true Level(Read)",
        "text \"Fine after all.\"",
        "turn end Finished",
    ]);
    // The call the failed attempt left composing is dropped once, as the retry starts and ahead of
    // its words, so a retry that announces a call under the same id announces a new one.
    let at = |found: &dyn Fn(&Event) -> bool| screen.seen.iter().position(|event| found(event));
    let retried = at(&|event| streams(event, "Fine after all.")).expect("the retry's words");
    let dropped: Vec<usize> = screen
        .seen
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(&***event, Event::Part(PartEvent::Dropped { .. })))
        .map(|(at, _)| at)
        .collect();
    assert!(
        matches!(dropped.as_slice(), [at] if *at < retried),
        "{:#?}",
        screen.seen
    );
    // A dropped call does not move the working row, which names the call until the retry's first
    // words.
    assert_eq!(screen.activity, [
        Activity::Working,
        Activity::UsingTool,
        Activity::Answering,
        Activity::Working
    ]);
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A thought the provider redacted, a thought counted and never shown, a reply with nothing in
/// it, and a round a reply cut short at its token limit are said live as a replay says them.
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
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A reply its provider declined with a word of why is said live as a replay says it: the
/// provider's sentence as a warning, and no note that the model returned no answer.
#[tokio::test(start_paused = true)]
async fn a_declined_reply_says_why_live_as_a_replay_does_through_the_runtime() {
    let mut screen = Screen::open(
        vec![vec![
            MockEvent::Explanation {
                text: "Safeguards flagged this message.".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: MockStopReason::Refusal,
            },
        ]],
        Vec::new(),
    )
    .await;
    screen.typed("do the thing").await;
    let drawn = shape(&screen.new);
    assert!(
        drawn
            .iter()
            .any(|line| line == "notice Warn Safeguards flagged this message."),
        "{drawn:#?}"
    );
    assert!(
        !drawn.iter().any(|line| line.contains("returned no answer")),
        "{drawn:#?}"
    );
    screen.assert_replays_as_drawn().await;
    screen.done().await;
}

/// A fire that ran late is said with how late it ran, which only the live screen knows: from the
/// fire's item the session told before the row that carries it.
#[tokio::test(start_paused = true)]
async fn a_late_fire_says_how_late_it_ran_through_the_runtime() {
    let mut screen = Screen::open(vec![text_round("Checked.")], Vec::new()).await;
    fire(&screen, "check the build", chrono::Duration::hours(2), 3).await;
    screen.handle.wake_for_test();
    screen.ended().await;
    let drawn = shape(&screen.new);
    assert_eq!(
        drawn.first().map(String::as_str),
        Some(
            "notice Info Schedule 7f3a1c22 fired 2h late, replacing 3 missed occurrences: check \
             the build"
        )
    );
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
    let offered = meka_host::render::tui::Picture::from_source(&image);
    screen.draw(|screen| screen.offer_pictures(vec![offered.clone()]));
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
    screen.done().await;
}

/// A prompt whose opening row never lands, its save refused, and whose turn ends before anything
/// streamed, takes the level its turn opened under as the turn ends.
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
        .compact(meka_runtime::edits::Compact::default());
    let closing = screen.ended().await;
    assert_ne!(
        closing.ending.status,
        meka_base::turn::TurnStatus::Succeeded
    );
    assert!(within(compacting).await.is_err(), "the compaction failed");
    assert_eq!(whole(&screen.new), before, "nothing of the end is drawn");
    screen.done().await;
}

/// The items a failed inbox turn put off are one notice, said after the failure's row and the
/// turn's closing row, as the screen's loop says them, behind the item's prompt.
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
    let lines = said_lines(&screen.new);
    assert_eq!(
        lines.get(..lines.len() - 1),
        Some(
            &[
                "prompt \"when you can\" Some(Followup) delivered=false Level(Read)".to_string(),
                "error the profile's quota or credit is exhausted\nout of credit".to_string(),
                "turn end Failed".to_string(),
            ][..]
        )
    );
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
    let said = drawn.last().expect("something drawn");
    assert!(
        matches!(&said.0, Item::Notice { level: meka_base::ports::NoticeLevel::Warn, text } if text.starts_with("Gave up on a message: ")),
        "{drawn:#?}"
    );
    let lines = said_lines(&screen.new);
    assert_eq!(
        lines.get(..lines.len() - 1),
        Some(
            &[
                "prompt \"when you can\" None delivered=false Unrecorded".to_string(),
                "error the provider rejected or failed this turn\nthe request is wrong".to_string(),
                "turn end Failed".to_string(),
            ][..]
        )
    );
    screen.done().await;
}

/// After a turn, what the stream has handed over reaches the log's end: what a reload reads
/// history again up to.
#[tokio::test(start_paused = true)]
async fn what_the_stream_handed_over_reaches_the_log_s_end_through_the_runtime() {
    let mut screen = Screen::open(vec![text_round("One.")], Vec::new()).await;
    screen.typed("one").await;
    assert_eq!(screen.new.holds_through(), screen.log_end().await);
    screen.done().await;
}

// The events of a turn built by hand, for the rules a script cannot reach.

fn turn_id() -> Uuid {
    Uuid::from_u128(7)
}

fn opened() -> Event {
    Event::Turn(TurnEvent::Started(meka_runtime::event::TurnOpening {
        turn_id: turn_id(),
        source: meka_base::turn::TurnSource::Client,
        started_at: "2030-01-01T00:00:00Z".parse().expect("a time"),
        permission: Permission::Read,
        opened_on: meka_runtime::event::OpenedOn::Nothing,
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
        explanation: None,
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

fn notice(kind: meka_runtime::event::NoticeKind) -> Event {
    Event::Notice(meka_runtime::event::Notice {
        level: meka_base::ports::NoticeLevel::Info,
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
            notice(meka_runtime::event::NoticeKind::StageDirection),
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
        part: meka_runtime::event::PartRef {
            turn_id: Some(turn_id()),
            message: meka_runtime::event::MessageRef(9),
            index: 0,
        },
        delta: meka_runtime::event::PartDelta::Text("going on".to_string()),
    });
    let drawn = |cut, between: Option<Event>| {
        let mut events = vec![
            opened(),
            said(1, Role::User, vec![context(), words("work")]),
            said_with(2, Role::Assistant, vec![words("half")], Some(record(cut))),
            said(3, Role::User, vec![inbox_block(1, "and this")]),
        ];
        events.extend(between);
        events.push(notice(meka_runtime::event::NoticeKind::Advisory));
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
/// behind what the opening drew, its interrupt's notice ahead of it.
#[test]
fn a_joined_row_draws_only_what_joined_it() {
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
        notice(meka_runtime::event::NoticeKind::Advisory),
        Event::Turn(TurnEvent::Ended(closing(
            meka_base::turn::TurnStatus::Succeeded,
        ))),
    ]);
    assert_eq!(said_lines(&new), [
        "prompt \"work\" None delivered=true Level(Read)",
        "prompt \"first\" Some(Interrupt) delivered=false Level(Read)",
        "notice Info Said behind it",
        "prompt \"then this\" Some(Interrupt) delivered=false Level(Read)",
        "turn end Finished",
    ]);
}

/// A compaction ahead of the turn's opening stands ahead of the prompt the turn opens with, which
/// takes the turn's level only once the opening row lands.
#[test]
fn a_compaction_ahead_of_the_opening_stands_above_its_prompt() {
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
    assert!(
        matches!(
            whole(&new).first().map(|row| &row.0),
            Some(Item::Compaction { .. })
        ),
        "{:#?}",
        whole(&new)
    );
    assert_eq!(said_lines(&new), [
        "compaction Autocompacted the conversation after context usage crossed the ceiling. []",
        "prompt \"work\" None delivered=true Level(Read)",
    ]);
}

/// A call whose result was drawn stays when a part of it is dropped: only a call still written or
/// running never ran.
#[test]
fn a_call_that_ran_stays_when_its_part_is_dropped() {
    use meka_runtime::event::{MessageRef, PartRef};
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
    assert!(
        whole(&new)
            .iter()
            .any(|row| matches!(row.0, Item::ToolCall { .. })),
        "{:#?}",
        whole(&new)
    );
    assert_eq!(said_lines(&new), [
        "prompt \"work\" None delivered=true Level(Read)",
        "call echo Some(Object {}) Done { is_error: false } Some(\"ran\") images=0 None exit=None",
    ]);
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
        Event::Inbox(meka_runtime::event::InboxChange {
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

/// A turn's end hands over the log through its position, which can be past the last row the
/// stream handed: history leaves out the row a repair writes behind a reply that was cut.
#[test]
fn a_turn_s_end_raises_what_a_reload_reads_up_to() {
    let mut screen = Transcript::new(settings());
    took(&mut screen, &[
        opened(),
        Event::Turn(TurnEvent::Ended(TurnClosing {
            position: RowPosition(9),
            ..closing(meka_base::turn::TurnStatus::Failed)
        })),
    ]);
    assert_eq!(screen.holds_through(), Some(9));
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
        because: meka_runtime::event::HistoryChange::Unread,
    });
    assert_eq!(screen.holds_through(), Some(9));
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
    screen.handle.wake_for_test();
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
/// first part, before anything of the turn's is recorded.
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
    screen.draw(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    screen.until(|event| streams(event, "Half")).await;
    assert_eq!(said_lines(&screen.new), [
        "prompt \"work\" None delivered=true Level(Read)",
        "text \"Half\""
    ]);
    gate.cancel();
    screen.ended().await;
    assert_eq!(said_lines(&screen.new), [
        "prompt \"work\" None delivered=true Level(Read)",
        "text \"Half\"",
        "error internal error; the reason is in the Meka log\ndatabase error: failed to save message: refused",
        "turn end Failed",
    ]);
    screen.done().await;
}

/// A call nothing will run goes as its part is dropped, while the turn still runs.
#[test]
fn a_call_nothing_will_run_goes_when_its_part_is_dropped() {
    let part = meka_runtime::event::PartRef {
        turn_id: Some(turn_id()),
        message: meka_runtime::event::MessageRef(1),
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
    assert_eq!(said_lines(&new), [
        "prompt \"work\" None delivered=true Level(Read)"
    ]);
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
    use meka_runtime::event::{EventId, ProfileFit, SessionRecord, SessionSettings, Snapshot};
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
                reads_images: Some(false),
            },
        },
        turn: None,
        last_turn: None,
        prompts: Vec::new(),
        checklist,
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
    assert_eq!(screen.holds_through(), Some(4));
    let drawn: Vec<Item> = whole(&screen).into_iter().map(|row| row.0).collect();
    assert!(
        matches!(&drawn[..], [Item::Checklist { items }] if *items == listed()),
        "{drawn:#?}"
    );
}

/// An inbox item put off for a failure, its turn's or a refused opening's.
fn items_put_off(id: u128) -> Event {
    Event::Inbox(meka_runtime::event::InboxChange {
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
    let advisory = Event::Notice(meka_runtime::event::Notice {
        level: meka_base::ports::NoticeLevel::Info,
        text: "An advisory".to_string(),
        kind: meka_runtime::event::NoticeKind::Advisory,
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
        notice(meka_runtime::event::NoticeKind::StageDirection),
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
/// when nothing recorded how the turn ended, draws its closing row with no error row ahead of it.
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
    assert!(
        matches!(whole(&new).last().map(|row| &row.0), Some(Item::TurnEnd(_))),
        "{:#?}",
        whole(&new)
    );
    assert_eq!(said_lines(&new), [
        "prompt \"work\" None delivered=true Level(Read)",
        "turn end Failed"
    ]);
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
            .set(meka_runtime::handle::SettingChange::Title(Some(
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
/// typed, and its notice stands ahead of it once the turn takes it.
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
    screen.draw(|screen| {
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
    assert!(
        stands_ahead(
            &screen.new,
            "Interrupted the answer to read a message.",
            "stop, do this instead"
        ),
        "{:#?}",
        said_lines(&screen.new)
    );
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
    screen.draw(|screen| {
        screen.push(typed("work"));
    });
    screen
        .start(TurnInput::words("work".to_string(), Vec::new()).expect("words"))
        .await;
    within(screen.provider.streams_reach(1)).await;
    screen.send(InboxClass::Interrupt, "actually, this").await;
    screen.ended().await;
    assert!(
        stands_ahead(
            &screen.new,
            "Interrupted the answer to read a message.",
            "actually, this"
        ),
        "{:#?}",
        said_lines(&screen.new)
    );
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
    screen.draw(|screen| {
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
    assert!(
        stands_ahead(&screen.new, "nudge", "and name the file"),
        "{:#?}",
        said_lines(&screen.new)
    );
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
    screen.load_history_above(meka_runtime::history::HistoryPage {
        entries: Vec::new(),
        more: false,
        position: RowPosition(5),
    });
    screen.take(&notice(meka_runtime::event::NoticeKind::Advisory));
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

/// A turn in flight where the log handed over to the tail ends in the tail: the last page holds
/// its rows up to there, the tail what it said after and the rows it closed on. Read again once
/// the turn has ended, after the window was let go or by scrolling back down to it, the last
/// page does not close the turn a second time. Once the tail is let go with the window, the
/// page closes the turn, as it closes any that has ended.
#[test]
fn the_last_page_read_again_does_not_close_a_turn_the_tail_closed() {
    use meka_base::conversation::Role;
    let Event::Turn(TurnEvent::Started(opening)) = opened() else {
        panic!("a turn's opening");
    };
    let Event::Turn(TurnEvent::Ended(closing)) = ends(meka_base::turn::TurnStatus::Canceled) else {
        panic!("a turn's end");
    };
    let last_page = || {
        page_of(vec![recorded(5000, Some(turn_id()), Role::User, vec![
            words("work"),
        ])])
    };
    // The rows a stopped turn closes on: that it was interrupted, then its closing row.
    let closings = |transcript: &Transcript| {
        items(transcript)
            .into_iter()
            .filter(|item| matches!(item, Item::TurnEnd(_)) || **item == Item::interrupted())
            .count()
    };
    let answers = |transcript: &Transcript| {
        items(transcript)
            .into_iter()
            .filter(|item| matches!(item, Item::Text { text, .. } if text == "Done."))
            .count()
    };
    let mut screen = transcript();
    screen.set_log_end(Some(5000));
    screen.set_turn_records(vec![super::turn_in_flight(&opening)]);
    screen.load_history_above(last_page());
    took(&mut screen, &[
        opened(),
        answer(part_at(1, 0), "Done."),
        ends(meka_base::turn::TurnStatus::Canceled),
    ]);
    assert_eq!((closings(&screen), answers(&screen)), (2, 1));

    screen.drop_window();
    screen.load_history_above(last_page());
    assert_eq!(
        (closings(&screen), answers(&screen)),
        (2, 1),
        "the window let go and the last page read again: {:#?}",
        items(&screen)
    );

    // A page above it that spans more rows than the window holds lets the last page go, and the
    // page read back below it reaches the log's end.
    screen.load_history_above(page_of(vec![
        recorded(1, None, Role::User, vec![words("long ago")]),
        recorded(4999, None, Role::User, vec![words("before")]),
    ]));
    assert!(!screen.is_attached(), "the last page went");
    screen.load_history_below(last_page());
    assert!(screen.is_attached());
    assert_eq!(
        (closings(&screen), answers(&screen)),
        (2, 1),
        "the last page read back below the window: {:#?}",
        items(&screen)
    );

    screen.reset(Some(5000));
    screen.set_turn_records(vec![
        super::turn_in_flight(&opening).ended(&closing.ending, closing.ended_at.to_rfc3339()),
    ]);
    screen.load_history_above(last_page());
    assert_eq!(
        (closings(&screen), answers(&screen)),
        (2, 0),
        "read again whole, the tail let go: {:#?}",
        items(&screen)
    );
}

// The screen's own rules, on the events a session publishes built by hand: each case as the
// screen meets it, in the order the session tells it.

/// The screen, its turns closed by the facts the configuration lists by default.
fn transcript() -> Transcript {
    with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec())
}

/// The screen, its turns closed by `facts`.
fn with_summary(facts: Vec<TurnEndFact>) -> Transcript {
    Transcript::new(Settings {
        turn_end_summary: facts,
        ..settings()
    })
}

/// What `transcript` draws, an item each.
fn items(transcript: &Transcript) -> Vec<&Item> {
    transcript.drawn().map(|entry| &entry.item).collect()
}

/// Have `transcript` take `events`, in order.
fn took(transcript: &mut Transcript, events: &[Event]) {
    for event in events {
        transcript.take(event);
    }
}

/// Block `index` of message `message` of the turn [`opened`] starts, as it is written.
fn part_at(message: u64, index: usize) -> PartRef {
    PartRef {
        turn_id: Some(turn_id()),
        message: MessageRef(message),
        index,
    }
}

/// `delta`, arrived for `part`.
fn arrived(part: PartRef, delta: PartDelta) -> Event {
    Event::Part(PartEvent::Delta { part, delta })
}

/// The answer's `text`, streamed as `part`.
fn answer(part: PartRef, text: &str) -> Event {
    arrived(part, PartDelta::Text(text.to_string()))
}

/// Reasoning's `text`, streamed as `part`.
fn reasoning(part: PartRef, text: &str) -> Event {
    arrived(part, PartDelta::Reasoning(text.to_string()))
}

/// The tokens reasoning that shows no words has spent so far, as `part`.
fn estimated(part: PartRef, tokens: u64) -> Event {
    arrived(part, PartDelta::ReasoningEstimate(Some(tokens)))
}

/// A thought `part` ends as, whole: its words `text`, or none when it showed none.
fn thought(part: PartRef, text: &str) -> Event {
    let parts = if text.is_empty() {
        Vec::new()
    } else {
        vec![meka_base::conversation::ReasoningPart::reasoning(text)]
    };
    Event::Part(PartEvent::Completed {
        part,
        block: Box::new(ContentBlock::Thinking {
            parts,
            opaque: None,
            provider_fields: None,
        }),
        live: None,
    })
}

/// Call `id` of `name`, begun as `part`.
fn composing(part: PartRef, id: &str, name: &str) -> Event {
    Event::Part(PartEvent::Started {
        part,
        kind: PartKind::ToolUse {
            call: id.to_string(),
            name: name.to_string(),
        },
    })
}

/// Call `id` of `name`, written whole as `part`: its arguments `input`, shown by `summary`.
fn written(
    part: PartRef,
    id: &str,
    name: &str,
    input: serde_json::Value,
    summary: Option<&str>,
) -> Event {
    Event::Part(PartEvent::Completed {
        part,
        block: Box::new(ContentBlock::ToolUse {
            id: id.to_string(),
            name: name.to_string(),
            input,
            unparsed: None,
            provider_fields: None,
        }),
        live: Some(LiveExtras::ToolUse {
            display_summary: summary.map(str::to_string),
        }),
    })
}

/// The result of call `id`, begun as `part`: the call runs.
fn running(part: PartRef, id: &str) -> Event {
    Event::Part(PartEvent::Started {
        part,
        kind: PartKind::ToolResult {
            call: id.to_string(),
        },
    })
}

/// What the call whose result `part` is wrote while it ran, `chunk`.
fn output(part: PartRef, chunk: &str) -> Event {
    arrived(part, PartDelta::Output(chunk.to_string()))
}

/// The result of call `id`, whole as `part`: `content`, the record `display` it keeps, and what
/// only the live run knows, `metadata`.
fn answered(
    part: PartRef,
    id: &str,
    content: Vec<ToolResultContent>,
    is_error: bool,
    display: Option<ResultDisplay>,
    metadata: Option<meka_base::ports::ToolOutputMetadata>,
) -> Event {
    Event::Part(PartEvent::Completed {
        part,
        block: Box::new(ContentBlock::ToolResult {
            tool_use_id: id.to_string(),
            content,
            is_error,
            display,
        }),
        live: metadata.map(LiveExtras::ToolResult),
    })
}

/// `part` dropped: nothing will run the call it was.
fn dropped(part: PartRef) -> Event {
    Event::Part(PartEvent::Dropped { part })
}

/// Turn `turn`, opened by a person at `at` under `permission`.
fn turn_at(turn: Uuid, permission: Permission, at: chrono::DateTime<chrono::Utc>) -> Event {
    Event::Turn(TurnEvent::Started(meka_runtime::event::TurnOpening {
        turn_id: turn,
        source: meka_base::turn::TurnSource::Client,
        started_at: at,
        permission,
        opened_on: meka_runtime::event::OpenedOn::Nothing,
    }))
}

/// Turn `turn`, ended at `at` as `ending` says, with no failure to say.
fn ended_at(
    turn: Uuid,
    ending: meka_base::turn::TurnEnding,
    at: chrono::DateTime<chrono::Utc>,
) -> Event {
    Event::Turn(TurnEvent::Ended(TurnClosing {
        turn_id: turn,
        ended_at: at,
        ending,
        tree_usage: meka_base::turn::TurnUsage::default(),
        explanation: None,
        prompt_withdrawn: false,
        source: meka_base::turn::TurnSource::Client,
        position: RowPosition(0),
        failure: None,
    }))
}

/// The end of the turn [`opened`] starts, as `status` says.
fn ends(status: meka_base::turn::TurnStatus) -> Event {
    Event::Turn(TurnEvent::Ended(closing(status)))
}

/// A row at `position` that `turn` wrote, or one written between turns, saying `content`.
fn recorded(
    position: i64,
    turn: Option<Uuid>,
    role: meka_base::conversation::Role,
    content: Vec<ContentBlock>,
) -> Recorded {
    Recorded {
        position: RowPosition(position),
        turn_id: turn,
        written_in: turn,
        at: "2030-01-01T00:00:00Z".parse().expect("a time"),
        row: Row::Message {
            body: Arc::new(meka_base::conversation::Message {
                role,
                content,
                provider_fields: None,
            }),
            reply: None,
        },
        preview: None,
    }
}

/// A page of history holding `entries`, the last the conversation has.
fn page_of(entries: Vec<Recorded>) -> meka_runtime::history::HistoryPage {
    let position = entries
        .last()
        .map_or(RowPosition(0), |entry| entry.position);
    meka_runtime::history::HistoryPage {
        entries,
        more: false,
        position,
    }
}

/// The inbox item `id` of `class`, saying `body`, as it waits.
fn waiting_item(id: Uuid, class: InboxClass, body: &str) -> meka_base::inbox::InboxItem {
    meka_base::inbox::InboxItem {
        id,
        session_id: Uuid::from_u128(1),
        class,
        origin: meka_base::inbox::InboxOrigin::Sent { source: None },
        body: body.to_string(),
        created_at: "2030-01-01T00:00:00Z".parse().expect("a time"),
        attempts: 0,
        not_before: None,
        last_error: None,
        appended_at: None,
        delivered_at: None,
        withdrawn_at: None,
        failure: None,
    }
}

/// What became of `item`, which was `was`.
fn inbox_now(
    item: meka_base::inbox::InboxItem,
    was: Option<meka_base::inbox::InboxState>,
) -> Event {
    Event::Inbox(meka_runtime::event::InboxChange {
        item,
        was,
        replaces: None,
        withdrawal: None,
        failure: None,
    })
}

/// Item `id`, read by a provider.
fn delivered(id: Uuid) -> Event {
    let at: chrono::DateTime<chrono::Utc> = "2030-01-01T00:00:01Z".parse().expect("a time");
    let mut item = waiting_item(id, InboxClass::Steer, "read");
    item.appended_at = Some(at);
    item.delivered_at = Some(at);
    inbox_now(item, Some(meka_base::inbox::InboxState::Appended))
}

/// Fire `id` of schedule `schedule` for `prompt`, standing for `occurrences`, the first of them
/// due `late` before it fired, told as it arrives; the fires told before it were made `id`
/// seconds earlier.
fn fire_told(
    id: u128,
    schedule: &str,
    prompt: &str,
    occurrences: u32,
    late: chrono::Duration,
) -> Event {
    let fired_at: chrono::DateTime<chrono::Utc> = "2030-01-01T00:00:00Z".parse().expect("a time");
    let mut item = waiting_item(Uuid::from_u128(id), InboxClass::Steer, prompt);
    item.created_at = fired_at + chrono::Duration::seconds(i64::try_from(id).unwrap_or_default());
    item.origin = meka_base::inbox::InboxOrigin::Fire(meka_base::inbox::Fire {
        schedule_id: schedule.to_string(),
        gate_output: None,
        occurrences,
        due_at: fired_at - late,
        fired_at,
    });
    inbox_now(item, None)
}

/// A notice as the session tells the engine's `notice`, as a `kind`.
fn told(notice: meka_base::ports::Notice, kind: meka_runtime::event::NoticeKind) -> Event {
    Event::Notice(meka_runtime::event::Notice {
        level: notice.level,
        text: notice.text,
        kind,
    })
}

/// What `transcript` draws, by the kind of each item.
fn kinds(transcript: &Transcript) -> Vec<&'static str> {
    transcript
        .drawn()
        .map(|entry| match &entry.item {
            Item::Prompt { .. } => "prompt",
            Item::Text { .. } => "text",
            Item::TurnEnd(_) => "end",
            Item::Notice { .. } => "note",
            _ => "other",
        })
        .collect()
}

/// The closing rows `transcript` draws.
fn turn_end_texts(transcript: &Transcript) -> Vec<String> {
    transcript
        .drawn()
        .filter_map(|entry| match &entry.item {
            Item::TurnEnd(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// Deltas of one answer land in one item, and reasoning that arrives mid-answer never joins it:
/// the answer resumes in an item of its own.
#[test]
fn an_answer_and_its_reasoning_never_share_an_item() {
    let mut transcript = transcript();
    took(&mut transcript, &[
        answer(part_at(1, 0), "part "),
        answer(part_at(1, 0), "one"),
        reasoning(part_at(1, 1), "second thoughts"),
        answer(part_at(1, 2), "part two"),
    ]);
    let shown = items(&transcript);
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert_eq!(shown[0], &Item::Text {
        text: "part one".into(),
        streaming: false,
    });
    assert!(
        matches!(shown[1], Item::Thinking { text, ended: true, .. } if text == "second thoughts")
    );
    assert_eq!(shown[2], &Item::Text {
        text: "part two".into(),
        streaming: true,
    });
}

/// A tool call is one item from the moment the model starts writing it to its result.
#[test]
fn a_tool_call_is_one_item_from_composing_to_its_result() {
    let (call, result) = (part_at(1, 0), part_at(2, 0));
    let mut transcript = transcript();
    took(&mut transcript, &[
        composing(call, "call-1", "shell_execute"),
        written(
            call,
            "call-1",
            "shell_execute",
            serde_json::json!({"command": "ls"}),
            Some("ls"),
        ),
        running(result, "call-1"),
        output(result, "a\nb\n"),
        answered(
            result,
            "call-1",
            vec![ToolResultContent::Text {
                text: "a\nb\n".into(),
            }],
            false,
            None,
            None,
        ),
    ]);
    let shown = items(&transcript);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(matches!(
        shown[0],
        Item::ToolCall { state: ToolState::Done { is_error: false }, output, result: Some(result), summary: Some(summary), .. }
            if output == "a\nb\n" && result == "a\nb\n" && summary == "ls"
    ));
}

/// A finished call's row keeps the tail it streamed when its result is a large output, which
/// keeps the opening alone, so the row still ends where the output ended. A row that streamed
/// nothing shows the opening, as a replay does; one closed with a result kept whole shows the
/// result.
#[test]
fn a_large_output_s_row_keeps_the_tail_it_streamed() {
    let large = ToolResultContent::LargeOutput {
        scratchpad_entry: "shell_execute_x_1".into(),
        size_bytes: 200_000,
        preview: "1\n2\n".into(),
    };
    let closed = |streamed: &str, content: Vec<ToolResultContent>| {
        let (call, result) = (part_at(1, 0), part_at(2, 0));
        let mut transcript = transcript();
        transcript.take(&written(
            call,
            "call-1",
            "shell_execute",
            serde_json::json!({"command": "seq 200000"}),
            None,
        ));
        transcript.take(&running(result, "call-1"));
        if !streamed.is_empty() {
            transcript.take(&output(result, streamed));
        }
        transcript.take(&answered(result, "call-1", content, false, None, None));
        match items(&transcript)[0] {
            Item::ToolCall { result, .. } => result.clone(),
            other => panic!("a call: {other:?}"),
        }
    };
    assert_eq!(
        closed("199999\n200000\n", vec![large.clone()]).as_deref(),
        Some("199999\n200000\n")
    );
    assert_eq!(closed("", vec![large]).as_deref(), Some("1\n2\n"));
    assert_eq!(
        closed("streamed\n", vec![ToolResultContent::Text {
            text: "the result\n".into()
        }])
        .as_deref(),
        Some("the result\n")
    );
}

/// The tail a row streamed is the command's own output, so a large output's row that keeps it is
/// led by why Meka ended the command, as the result's text is.
#[test]
fn a_large_output_s_row_is_led_by_why_meka_ended_the_command() {
    let (call, result) = (part_at(1, 0), part_at(2, 0));
    let mut transcript = transcript();
    took(&mut transcript, &[
        written(
            call,
            "call-1",
            "shell_execute",
            serde_json::json!({"command": "seq 200000; sleep 60"}),
            None,
        ),
        running(result, "call-1"),
        output(result, "199999\n200000\n"),
        answered(
            result,
            "call-1",
            vec![ToolResultContent::LargeOutput {
                scratchpad_entry: "shell_execute_x_1".into(),
                size_bytes: 200_000,
                preview: "Command timed out after 1500ms\n1\n2\n".into(),
            }],
            true,
            None,
            Some(meka_base::ports::ToolOutputMetadata::CommandExit {
                exit_code: None,
                signal: None,
                reason: Some("Command timed out after 1500ms".into()),
                closing: Some("\n(the pipe was left open)".into()),
            }),
        ),
    ]);
    match items(&transcript)[0] {
        Item::ToolCall { result, .. } => assert_eq!(
            result.as_deref(),
            Some("Command timed out after 1500ms\n199999\n200000\n\n(the pipe was left open)")
        ),
        other => panic!("a call: {other:?}"),
    }
}

/// A call that went to the background is drawn from what its result records, the task and the
/// sub-agent, whatever the words it was answered with say.
#[test]
fn a_call_in_the_background_is_drawn_from_its_record() {
    let (call, result) = (part_at(1, 0), part_at(2, 0));
    let mut transcript = transcript();
    took(&mut transcript, &[
        written(
            call,
            "call-1",
            "agent_spawn",
            serde_json::json!({"prompt": "count the files", "background": true}),
            None,
        ),
        running(result, "call-1"),
        answered(
            result,
            "call-1",
            vec![ToolResultContent::Text {
                text: "Started, in words a screen does not read.".into(),
            }],
            false,
            Some(ResultDisplay {
                background: Some(meka_base::conversation::BackgroundStart {
                    task: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
                    subagent: Some(
                        Uuid::parse_str("3e9b51d0-0000-4000-8000-000000000000").expect("a uuid"),
                    ),
                }),
                ..ResultDisplay::default()
            }),
            None,
        ),
    ]);
    assert!(matches!(
        &items(&transcript)[0],
        Item::ToolCall { result: Some(result), .. }
            if result == "Background task 7f3a1c22 running sub-agent 3e9b51d0"
    ));
}

/// A tool's result records the change it made, which its completion carries; the transcript
/// keeps it as the call's change, a deleted entry's with no after.
#[test]
fn a_call_keeps_the_change_it_reported() {
    use meka_base::conversation::Change;
    let drawn = |name: &str, new_text: Option<&str>| {
        let (call, result) = (part_at(1, 0), part_at(2, 0));
        let mut transcript = transcript();
        took(&mut transcript, &[
            written(
                call,
                "call-1",
                name,
                serde_json::json!({"path": "/tmp/hello.py"}),
                None,
            ),
            running(result, "call-1"),
            answered(
                result,
                "call-1",
                vec![ToolResultContent::Text {
                    text: "done".into(),
                }],
                false,
                Some(ResultDisplay {
                    change: Some(Change::between(Some("a\nb\n"), new_text)),
                    ..ResultDisplay::default()
                }),
                None,
            ),
        ]);
        transcript
    };
    let edited = drawn("file_edit", Some("a\nB\n"));
    assert!(matches!(
        items(&edited)[0],
        Item::ToolCall { change: Some(change), .. }
            if *change == Change::between(Some("a\nb\n"), Some("a\nB\n"))
    ));
    let deleted = drawn("skill_delete", None);
    assert!(matches!(
        items(&deleted)[0],
        Item::ToolCall { change: Some(change), .. }
            if *change == Change::between(Some("a\nb\n"), None)
    ));
}

/// A prompt posted to the inbox stays pending until the session says its id was read.
#[test]
fn a_steer_is_pending_until_the_loop_reads_it() {
    let mut transcript = transcript();
    let id = Uuid::new_v4();
    transcript.push(Item::Prompt {
        text: "also check the logs".into(),
        class: Some(InboxClass::Steer),
        inbox_id: Some(id),
        delivered: false,
        ran_under: RanUnder::Level(Permission::Read),
    });
    transcript.take(&delivered(Uuid::new_v4()));
    assert!(matches!(items(&transcript)[0], Item::Prompt {
        delivered: false,
        ..
    }));
    transcript.take(&delivered(id));
    assert!(matches!(items(&transcript)[0], Item::Prompt {
        delivered: true,
        ..
    }));
}

/// Two checklist updates with nothing between them are one item, the latest; one after an answer
/// is a new fact.
#[test]
fn a_checklist_update_replaces_the_one_it_follows() {
    let mut transcript = transcript();
    let item = |text: &str| meka_base::checklist::ChecklistItem {
        id: 1,
        text: text.into(),
        status: meka_base::checklist::ChecklistStatus::Pending,
        reason: None,
        task: None,
    };
    took(&mut transcript, &[
        Event::Checklist(vec![item("first")]),
        Event::Checklist(vec![item("second")]),
    ]);
    assert_eq!(transcript.drawn_len(), 1);
    assert!(
        matches!(items(&transcript)[0], Item::Checklist { items } if items[0].text == "second")
    );
    took(&mut transcript, &[
        answer(part_at(1, 0), "done"),
        Event::Checklist(vec![item("third")]),
    ]);
    assert_eq!(transcript.drawn_len(), 3);
}

/// A stage direction and an advisory are drawn in the register their notice gives them, not by
/// their words.
#[test]
fn a_notice_lands_in_its_register() {
    use meka_runtime::event::NoticeKind;
    let mut transcript = transcript();
    took(&mut transcript, &[
        told(
            meka_base::ports::Notice::warn("the provider retried"),
            NoticeKind::Advisory,
        ),
        told(
            meka_base::ports::Notice::checklist_nudged(2, 1, 3),
            NoticeKind::StageDirection,
        ),
    ]);
    let shown = items(&transcript);
    assert!(
        matches!(shown[0], Item::Notice {
            level: meka_base::ports::NoticeLevel::Warn,
            ..
        }),
        "{shown:?}"
    );
    assert!(
        matches!(shown[1], Item::Notice {
            level: meka_base::ports::NoticeLevel::Info,
            ..
        }),
        "{shown:?}"
    );
}

/// The token estimate shown is the count a block was last told, under no rule of the screen's own,
/// a block that opens anew starts its own count, and one that ended with no words is let go, as a
/// replay of the log draws none.
#[test]
fn a_thinking_estimate_is_the_count_its_block_was_last_told() {
    let mut transcript = transcript();
    for estimate in [50, 400, 200] {
        transcript.take(&estimated(part_at(1, 0), estimate));
    }
    assert!(matches!(items(&transcript)[0], Item::Thinking {
        estimate: Some(200),
        ..
    }));
    took(&mut transcript, &[
        thought(part_at(1, 0), ""),
        estimated(part_at(1, 1), 20),
    ]);
    let shown = items(&transcript);
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(matches!(shown[0], Item::Thinking {
        estimate: Some(20),
        ..
    }));
}

/// The global toggles move every item of their kind and decide what a new one starts as.
#[test]
fn a_global_toggle_moves_every_item_of_its_kind() {
    let mut transcript = transcript();
    transcript.take(&thought(part_at(1, 0), "one"));
    assert!(!transcript.tail()[0].expanded);
    transcript.set_thinking_shown(true);
    assert!(transcript.tail()[0].expanded);
    transcript.take(&thought(part_at(1, 1), "two"));
    assert!(
        transcript.tail()[1].expanded,
        "a new block starts as the toggle says"
    );
    transcript.toggle(1);
    assert!(!transcript.tail()[1].expanded);
    transcript.toggle(0);
    assert!(!transcript.tail()[0].expanded);
}

/// A turn that succeeded closes at once with the facts the summary lists, in their order.
#[test]
fn a_turn_closes_with_the_row_its_summary_lists() {
    let mut transcript = with_summary(TurnEndFact::ALL.to_vec());
    let now = chrono::Utc::now();
    took(&mut transcript, &[
        turn_at(turn_id(), Permission::Read, now),
        answer(part_at(1, 0), "Done."),
        ended_at(
            turn_id(),
            meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage {
                    input_tokens: 1000,
                    output_tokens: 200,
                    cache_creation_input_tokens: 0,
                    cache_read_input_tokens: 500,
                },
            ),
            now,
        ),
    ]);
    assert_eq!(kinds(&transcript), vec!["text", "end"]);
    let text = &turn_end_texts(&transcript)[0];
    assert!(text.starts_with("Finished at "), "{text}");
    assert!(text.contains(" after "), "{text}");
    assert!(text.ends_with("tokens in, 200 out, 33% cached"), "{text}");
}

/// A turn that was interrupted or failed closes after the row that says so, which the screen
/// draws as the turn ends, or when it says the turn is over.
#[test]
fn an_interrupted_turn_s_row_follows_the_one_that_says_so() {
    let mut transcript = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    let now = chrono::Utc::now();
    took(&mut transcript, &[
        turn_at(turn_id(), Permission::Read, now),
        answer(part_at(1, 0), "Half an"),
        ended_at(
            turn_id(),
            meka_base::turn::TurnEnding::canceled(
                meka_base::turn::TurnUsage::default(),
                meka_base::turn::CancelReason::Client,
            ),
            now,
        ),
    ]);
    assert_eq!(kinds(&transcript), vec!["text", "note", "end"]);
    assert!(
        turn_end_texts(&transcript)[0].starts_with("Interrupted at "),
        "{:?}",
        turn_end_texts(&transcript)
    );

    let mut quiet = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    took(&mut quiet, &[
        turn_at(turn_id(), Permission::Read, now),
        ended_at(
            turn_id(),
            meka_base::turn::TurnEnding::failed(
                &meka_base::error::MekaError::Interrupted,
                meka_base::turn::TurnUsage::default(),
            ),
            now,
        ),
    ]);
    quiet.flush_turn_end();
    assert_eq!(kinds(&quiet), vec!["end"]);
    assert!(turn_end_texts(&quiet)[0].starts_with("Failed at "));
    quiet.flush_turn_end();
    assert_eq!(kinds(&quiet), vec!["end"], "flushing twice draws once");
}

#[test]
fn no_summary_listed_is_no_row() {
    let mut transcript = with_summary(Vec::new());
    let now = chrono::Utc::now();
    took(&mut transcript, &[
        turn_at(turn_id(), Permission::Read, now),
        answer(part_at(1, 0), "Done."),
        ended_at(
            turn_id(),
            meka_base::turn::TurnEnding::succeeded(
                meka_base::conversation::StopReason::EndTurn,
                meka_base::turn::TurnUsage::default(),
            ),
            now,
        ),
    ]);
    assert_eq!(kinds(&transcript), vec!["text"]);
}

/// A turn's opening says what it was opened on ahead of the words typed for it: what reported,
/// then the fire with its lateness, which only the fire told live knows. The person's words are
/// drawn as typed and the context block is Meka's, so neither says anything here.
#[test]
fn a_turn_s_opening_says_its_report_and_its_fire_as_directions() {
    use meka_base::{
        conversation::Role,
        task::{BackgroundTask, TaskStatus},
    };
    let finished_at = chrono::Utc::now();
    let task = BackgroundTask {
        id: "7f3a1c22-0000-4000-8000-000000000000".to_string(),
        session_id: Uuid::nil(),
        tool: "shell_execute".to_string(),
        label: "cargo test".to_string(),
        status: TaskStatus::Completed,
        outcome: Some("ok".to_string()),
        scratchpad_entry: None,
        started_at: finished_at - chrono::Duration::seconds(30),
        finished_at: Some(finished_at),
        announced_at: None,
        delivered_at: Some(finished_at),
        subagent_id: None,
    };
    let mut transcript = transcript();
    took(&mut transcript, &[
        Event::Task(task.clone()),
        fire_told(
            1,
            "1a2b3c4d-0000-4000-8000-000000000000",
            "stretch",
            1,
            chrono::Duration::hours(2),
        ),
        opened(),
        said(1, Role::User, vec![
            ContentBlock::TurnContext {
                text: "[Context]".to_string(),
            },
            ContentBlock::BackgroundReport {
                task_ids: vec![task.id.clone()],
                text: "[Background task reporting]\nok".to_string(),
            },
            ContentBlock::Scheduled {
                schedule_id: "1a2b3c4d-0000-4000-8000-000000000000".to_string(),
                prompt: "stretch".to_string(),
                text: "[Schedule 1a2b3c4d fired]\n\nstretch".to_string(),
            },
            ContentBlock::Text {
                text: "typed".to_string(),
                provider_fields: None,
            },
        ]),
    ]);
    let drawn = items(&transcript);
    let notes: Vec<&str> = drawn
        .iter()
        .filter_map(|item| match item {
            Item::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(notes, [
        "Background task 7f3a1c22 finished after 30s",
        "Schedule 1a2b3c4d fired 2h late, replacing 1 missed occurrence: stretch",
    ]);
    assert!(
        !drawn
            .iter()
            .any(|item| matches!(item, Item::Prompt { text, .. } if text == "typed")),
        "the words are drawn as typed, not again on their announcement: {drawn:?}"
    );
}

/// An inbox item another client posted is drawn when the model reads it with a turn's opening, as
/// a replay draws it, and the delivery mark reaches it as it reaches the screen's own; one the
/// screen enqueued itself is not drawn a second time.
#[test]
fn an_inbox_item_from_elsewhere_is_drawn_when_the_opening_carries_it() {
    use meka_base::conversation::Role;
    let mut transcript = transcript();
    let own = Uuid::new_v4();
    transcript.push(Item::Prompt {
        text: "mine".to_string(),
        class: Some(InboxClass::Steer),
        inbox_id: Some(own),
        delivered: false,
        ran_under: RanUnder::Level(Permission::Read),
    });
    let foreign = Uuid::new_v4();
    let inbox = |id: Uuid, body: &str| ContentBlock::Inbox {
        item_id: Some(id),
        class: Some(InboxClass::Steer),
        source: Some("telegram".to_string()),
        body: body.to_string(),
        text: format!("[Message from telegram, arrived now]\n{body}"),
    };
    took(&mut transcript, &[
        opened(),
        said(1, Role::User, vec![
            ContentBlock::TurnContext {
                text: "[Context]".to_string(),
            },
            inbox(own, "mine"),
            inbox(foreign, "from afar"),
        ]),
    ]);
    let prompts = |transcript: &Transcript| -> Vec<(String, bool)> {
        items(transcript)
            .iter()
            .filter_map(|item| match item {
                Item::Prompt {
                    text, delivered, ..
                } => Some((text.clone(), *delivered)),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        prompts(&transcript),
        [
            ("mine".to_string(), false),
            ("from afar".to_string(), false)
        ],
        "the screen's own once, the other client's drawn as its words"
    );
    took(&mut transcript, &[delivered(own), delivered(foreign)]);
    assert_eq!(prompts(&transcript), [
        ("mine".to_string(), true),
        ("from afar".to_string(), true)
    ]);
}

/// A reset lets go of a checklist nudge's counted direction among what a turn said, which a
/// replay says in its own words, and keeps what the host and the agent said that the log does
/// not: a warning said once the turn was over, and a `!command` with its output.
#[test]
fn a_reset_keeps_what_the_log_does_not_say() {
    use meka_base::conversation::{NudgeKind, Role};
    let mut transcript = with_summary(Vec::new());
    took(&mut transcript, &[
        opened(),
        said(1, Role::User, vec![context(), words("work")]),
        said(2, Role::Assistant, vec![words("thinking aloud")]),
        said(3, Role::User, vec![ContentBlock::Nudge {
            kind: NudgeKind::Checklist,
            text: "[Checklist: items are still open.]".into(),
        }]),
        told(
            meka_base::ports::Notice::checklist_nudged(2, 1, 3),
            meka_runtime::event::NoticeKind::StageDirection,
        ),
        ends(meka_base::turn::TurnStatus::Succeeded),
        told(
            meka_base::ports::Notice::checklist_left_open(2, 3, false),
            meka_runtime::event::NoticeKind::StageDirection,
        ),
    ]);
    transcript.push(Item::Prompt {
        text: "!ls".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Shell,
    });
    transcript.push(Item::ShellOutput("total 0".into()));
    transcript.reset(None);
    let kept: Vec<String> = items(&transcript)
        .into_iter()
        .map(|item| match item {
            Item::Notice { text, .. } => text.clone(),
            Item::Prompt { text, .. } => text.clone(),
            Item::ShellOutput(text) => text.clone(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(kept, vec![
        "Checklist: 2 items left open after 3 nudges".to_string(),
        "!ls".to_string(),
        "total 0".to_string(),
    ]);
}

/// Inside a turn a notice is the turn's, and a reset lets it go for what the replay of the log
/// says: a checklist nudge's counted direction among them. Between turns a notice is no turn's, and
/// a reset keeps it, whatever nudge came before it.
#[test]
fn only_a_checklist_nudge_s_direction_is_the_log_s() {
    use meka_base::conversation::{NudgeKind, Role};
    let notes = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::Notice { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    let nudge = |position, kind, text: &str| {
        said(position, Role::User, vec![ContentBlock::Nudge {
            kind,
            text: text.into(),
        }])
    };
    let mut nudged = transcript();
    took(&mut nudged, &[
        opened(),
        said(1, Role::User, vec![context(), words("work")]),
        nudge(2, NudgeKind::Checklist, "[Checklist]"),
        told(
            meka_base::ports::Notice::checklist_nudged(2, 1, 3),
            meka_runtime::event::NoticeKind::StageDirection,
        ),
    ]);
    assert_eq!(notes(&nudged), vec![
        "Checklist: 2 open items, continuing, nudge 1 of 3".to_string()
    ]);
    nudged.reset(None);
    assert!(notes(&nudged).is_empty(), "the log says it");
    // Between turns.
    let mut quiet = transcript();
    took(&mut quiet, &[
        Event::Recorded(recorded(1, None, Role::User, vec![ContentBlock::Nudge {
            kind: NudgeKind::VisibleReply,
            text: "[Answer]".into(),
        }])),
        told(
            meka_base::ports::Notice::checklist_left_open(1, 3, false),
            meka_runtime::event::NoticeKind::StageDirection,
        ),
    ]);
    assert_eq!(notes(&quiet), vec![
        "Checklist: 1 item left open after 3 nudges".to_string()
    ]);
    quiet.reset(None);
    assert_eq!(notes(&quiet).len(), 1, "the log does not say it");
}

/// What the log never holds is not left drawn live: answer text of spaces alone once its stream
/// closes, and a call still being written when its turn ended.
#[test]
fn what_the_log_never_holds_is_not_left_drawn() {
    let mut transcript = transcript();
    took(&mut transcript, &[
        opened(),
        answer(part_at(1, 0), "  \n"),
        composing(part_at(1, 1), "c1", "shell_execute"),
    ]);
    assert!(
        matches!(items(&transcript)[..], [Item::ToolCall { .. }]),
        "{:?}",
        items(&transcript)
    );
    transcript.take(&ends(meka_base::turn::TurnStatus::Succeeded));
    assert!(
        !items(&transcript)
            .iter()
            .any(|item| matches!(item, Item::ToolCall { .. })),
        "{:?}",
        items(&transcript)
    );
}

/// What the screen draws for an event that comes before the log has a row for it stands where
/// the log puts it: a compaction before the turn opens, and a report its opening carries ahead of
/// the words, above the prompt typed for it.
#[test]
fn what_comes_before_a_turn_s_words_stands_above_its_prompt() {
    use meka_base::conversation::Role;
    let pending = Item::Prompt {
        text: "typed".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Pending,
    };
    let shape = |transcript: &Transcript| -> Vec<&'static str> {
        items(transcript)
            .into_iter()
            .map(|item| match item {
                Item::Prompt { .. } => "prompt",
                Item::Compaction { .. } => "compaction",
                Item::Notice { .. } => "note",
                _ => "other",
            })
            .collect()
    };
    let mut compacted = transcript();
    compacted.push(pending.clone());
    took(&mut compacted, &[
        opened(),
        row_of(1, turn_id(), turn_id(), Row::Compaction {
            record: meka_base::conversation::CompactionRecord::for_test(),
            generation: 1,
        }),
    ]);
    assert_eq!(shape(&compacted), vec!["compaction", "prompt"]);
    let mut reported = transcript();
    reported.push(pending);
    took(&mut reported, &[
        opened(),
        said(1, Role::User, vec![
            ContentBlock::BackgroundReport {
                task_ids: Vec::new(),
                text: "[Background task reporting]".into(),
            },
            ContentBlock::Text {
                text: "typed".into(),
                provider_fields: None,
            },
        ]),
    ]);
    assert_eq!(shape(&reported), vec!["note", "prompt"]);
}

/// A call still being written that its round lets go is let go without moving the answer the
/// turn was streaming off its place, so the answer still closes when the turn's end comes.
#[test]
fn letting_a_half_written_call_go_keeps_the_answer_open_where_it_is() {
    let mut transcript = transcript();
    took(&mut transcript, &[
        opened(),
        composing(part_at(1, 0), "c1", "shell_execute"),
        answer(part_at(1, 1), "- one\n  two"),
        dropped(part_at(1, 0)),
        ends(meka_base::turn::TurnStatus::Canceled),
    ]);
    assert!(
        matches!(items(&transcript)[0], Item::Text {
            streaming: false,
            ..
        }),
        "{:?}",
        items(&transcript)
    );
}

/// A prompt sent for a turn that never opened, one refused before it began, is drawn as no turn's
/// once the screen has settled it, and a later turn's opening does not take it.
#[test]
fn a_refused_prompt_takes_no_later_turn_s_level() {
    let mut transcript = transcript();
    transcript.push(Item::Prompt {
        text: "first".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Pending,
    });
    transcript.settle_unopened_prompts();
    took(&mut transcript, &[
        turn_at(
            turn_id(),
            Permission::Workspace,
            "2030-01-01T00:00:00Z".parse().expect("a time"),
        ),
        said(1, meka_base::conversation::Role::User, vec![
            context(),
            words("second"),
        ]),
    ]);
    assert!(
        matches!(items(&transcript)[0], Item::Prompt {
            ran_under: RanUnder::Unrecorded,
            ..
        }),
        "{:?}",
        items(&transcript)
    );
}

/// Another client's message that lands at a round boundary is drawn as a prompt, and one the
/// screen enqueued itself is not drawn twice.
#[test]
fn another_client_s_message_is_drawn_where_it_lands() {
    use meka_base::conversation::Role;
    let mine = Uuid::new_v4();
    let mut transcript = transcript();
    transcript.push(Item::Prompt {
        text: "mine".into(),
        class: Some(InboxClass::Steer),
        inbox_id: Some(mine),
        delivered: false,
        ran_under: RanUnder::Pending,
    });
    let block = |id: Uuid, body: &str| ContentBlock::Inbox {
        item_id: Some(id),
        class: Some(InboxClass::Steer),
        source: None,
        body: body.into(),
        text: body.into(),
    };
    took(&mut transcript, &[
        opened(),
        said(1, Role::User, vec![context(), words("work")]),
        said(2, Role::User, vec![
            block(mine, "mine"),
            block(Uuid::new_v4(), "from afar"),
        ]),
    ]);
    let prompts: Vec<&str> = items(&transcript)
        .into_iter()
        .filter_map(|item| match item {
            Item::Prompt { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(prompts, vec!["mine", "from afar"]);
}

/// Two fires of one schedule read together, as a rewind that put an older one back beside the one
/// waiting leaves them, each say how late they ran.
#[test]
fn two_fires_of_one_schedule_read_together_each_say_their_own_lateness() {
    use meka_base::conversation::Role;
    let schedule = "1a2b3c4d-0000-4000-8000-000000000000";
    let fire = || ContentBlock::Scheduled {
        schedule_id: schedule.into(),
        prompt: "check the deploy".into(),
        text: "[Schedule 1a2b3c4d fired]\n\ncheck the deploy".into(),
    };
    let mut transcript = transcript();
    took(&mut transcript, &[
        fire_told(
            1,
            schedule,
            "check the deploy",
            3,
            chrono::Duration::hours(2),
        ),
        fire_told(
            2,
            schedule,
            "check the deploy",
            1,
            chrono::Duration::hours(1),
        ),
        opened(),
        said(1, Role::User, vec![context(), words("work")]),
        said(2, Role::User, vec![fire(), fire()]),
    ]);
    let drawn = items(&transcript);
    let notes: Vec<&str> = drawn
        .iter()
        .filter_map(|item| match item {
            Item::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(notes, [
        "Schedule 1a2b3c4d fired 2h late, replacing 3 missed occurrences: check the deploy",
        "Schedule 1a2b3c4d fired 1h late, replacing 1 missed occurrence: check the deploy",
    ]);
}

/// A call the turn never ran, written whole and cut before it was run, goes when the turn ends,
/// as one still being written does: the log holds neither.
#[test]
fn a_call_the_turn_never_ran_goes_when_it_ends() {
    let mut transcript = transcript();
    took(&mut transcript, &[
        opened(),
        written(
            part_at(1, 0),
            "ran",
            "file_read",
            serde_json::json!({"path": "a.txt"}),
            Some("a.txt"),
        ),
        running(part_at(2, 0), "ran"),
        answered(part_at(2, 0), "ran", Vec::new(), false, None, None),
        written(
            part_at(3, 0),
            "cut",
            "file_read",
            serde_json::json!({"path": "b.txt"}),
            Some("b.txt"),
        ),
        ends(meka_base::turn::TurnStatus::Succeeded),
    ]);
    let calls: Vec<&str> = items(&transcript)
        .into_iter()
        .filter_map(|item| match item {
            Item::ToolCall { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, ["ran"]);
}

/// A call its round dropped goes at once, while the turn goes on, and a later call under the same
/// id keeps its row: the log holds none of the dropped one.
#[test]
fn a_call_its_round_dropped_goes_while_the_turn_goes_on() {
    let mut transcript = transcript();
    let started = |part, path: &str| {
        written(
            part,
            "call_0",
            "file_read",
            serde_json::json!({ "path": path }),
            Some(path),
        )
    };
    took(&mut transcript, &[
        started(part_at(1, 0), "a.txt"),
        dropped(part_at(1, 0)),
        started(part_at(3, 0), "b.txt"),
    ]);
    let calls: Vec<String> = items(&transcript)
        .into_iter()
        .filter_map(|item| match item {
            Item::ToolCall { summary, .. } => Some(format!("{summary:?}")),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].contains("b.txt"), "{calls:?}");
}

/// A reset lets go of what was said while a turn ran, whose place the replay cannot give back, and
/// keeps what the host said between turns and the shell's commands.
#[test]
fn a_reset_lets_go_of_what_a_turn_said_and_keeps_what_was_said_between_turns() {
    let mut transcript = transcript();
    transcript.push(Item::note("Connected to 'exa'"));
    transcript.push(Item::Log {
        target: "meka::mcp".into(),
        message: "listed 4 tools".into(),
    });
    transcript.take(&opened());
    transcript.push(Item::Notice {
        level: meka_base::ports::NoticeLevel::Warn,
        text: "Interrupted".into(),
    });
    transcript.push(Item::Log {
        target: "meka::agent::turn".into(),
        message: "turn started".into(),
    });
    transcript.push(Item::Error("provider error: down".into()));
    transcript.push(Item::Prompt {
        text: "ls".into(),
        class: None,
        inbox_id: None,
        delivered: true,
        ran_under: RanUnder::Shell,
    });
    transcript.take(&ends(meka_base::turn::TurnStatus::Succeeded));
    transcript.reset(None);
    let shown = items(&transcript);
    assert!(
        matches!(shown[..], [
            Item::Notice { .. },
            Item::Log { .. },
            Item::Prompt { .. }
        ]),
        "{shown:?}"
    );
    assert!(
        matches!(shown[1], Item::Log { message, .. } if message == "listed 4 tools"),
        "{shown:?}"
    );
    assert!(
        matches!(shown[0], Item::Notice { text, .. } if text == "Connected to 'exa'"),
        "{shown:?}"
    );
}

/// A steer the screen drew that its turn took ends delivered, in the turn's level, when the turn
/// ends before the provider read it, as a replay of the log draws it.
#[test]
fn a_drawn_steer_its_turn_took_is_delivered_when_the_turn_ends() {
    use meka_base::conversation::Role;
    let mine = Uuid::new_v4();
    let mut transcript = transcript();
    took(&mut transcript, &[
        turn_at(
            turn_id(),
            Permission::Workspace,
            "2030-01-01T00:00:00Z".parse().expect("a time"),
        ),
        said(1, Role::User, vec![context(), words("work")]),
    ]);
    transcript.push(Item::Prompt {
        text: "mine".into(),
        class: Some(InboxClass::Steer),
        inbox_id: Some(mine),
        delivered: false,
        ran_under: RanUnder::Pending,
    });
    took(&mut transcript, &[
        said(2, Role::User, vec![ContentBlock::Inbox {
            item_id: Some(mine),
            class: Some(InboxClass::Steer),
            source: None,
            body: "mine".into(),
            text: "mine".into(),
        }]),
        ends(meka_base::turn::TurnStatus::Failed),
    ]);
    assert!(
        matches!(items(&transcript)[0], Item::Prompt {
            delivered: true,
            ran_under: RanUnder::Level(Permission::Workspace),
            ..
        }),
        "{:?}",
        items(&transcript)
    );
}

/// A report riding a prompt of images alone stands ahead of the images, as a replay of the log
/// draws the message.
#[test]
fn a_report_riding_an_image_prompt_stands_ahead_of_it() {
    let mut transcript = transcript();
    transcript.push(Item::Image(meka_host::render::tui::Picture::unread()));
    took(&mut transcript, &[
        opened(),
        said(1, meka_base::conversation::Role::User, vec![
            ContentBlock::BackgroundReport {
                task_ids: vec!["7f3a1c22".into()],
                text: "[Background task reporting]".into(),
            },
            ContentBlock::Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: String::new(),
                },
            },
        ]),
    ]);
    assert!(
        matches!(items(&transcript)[..], [
            Item::Notice { .. },
            Item::Image(_)
        ]),
        "{:?}",
        items(&transcript)
    );
}

/// A transcript whose screen shows thinking open while it streams.
fn streaming_open() -> Transcript {
    let mut transcript = transcript();
    transcript.settings.expand_streaming_thinking = true;
    transcript
}

/// Whether each thinking item on screen is open, in order.
fn thoughts_open(transcript: &Transcript) -> Vec<bool> {
    transcript
        .drawn()
        .filter(|entry| matches!(entry.item, Item::Thinking { .. }))
        .map(|entry| entry.expanded)
        .collect()
}

/// A thought shows open while it streams and folds once it has ended and the screen asks, which it
/// does only while the view follows the bottom; ended by the answer or by its own end, each
/// thought of a turn does the same.
#[test]
fn a_streaming_thought_shows_open_and_folds_once_it_has_ended() {
    let mut transcript = streaming_open();
    transcript.take(&reasoning(part_at(1, 0), "weighing the header"));
    assert_eq!(thoughts_open(&transcript), [true], "open as it streams");
    transcript.fold_streamed_thinking();
    assert_eq!(thoughts_open(&transcript), [true], "still streaming");
    transcript.take(&answer(part_at(1, 1), "The header."));
    assert_eq!(
        thoughts_open(&transcript),
        [true],
        "ended, it waits for the screen to ask"
    );
    transcript.fold_streamed_thinking();
    assert_eq!(thoughts_open(&transcript), [false], "folded once asked");
    transcript.take(&reasoning(part_at(1, 2), "and the footer"));
    assert_eq!(thoughts_open(&transcript), [false, true]);
    transcript.take(&thought(part_at(1, 2), "and the footer"));
    transcript.fold_streamed_thinking();
    assert_eq!(thoughts_open(&transcript), [false, false]);
}

/// A thought flipped by hand, or shown by the thinking toggle, is left as it was set when it ends;
/// once the toggle hides every thought again, the next one shows open as it streams.
#[test]
fn a_streaming_thought_taken_over_is_left_as_it_was_set() {
    let mut transcript = streaming_open();
    transcript.take(&reasoning(part_at(1, 0), "first"));
    let id = transcript
        .drawn()
        .find(|entry| matches!(entry.item, Item::Thinking { .. }))
        .map(|entry| entry.id)
        .expect("the thought");
    assert!(transcript.toggle_item(id));
    assert!(transcript.toggle_item(id));
    transcript.take(&thought(part_at(1, 0), ""));
    transcript.fold_streamed_thinking();
    assert_eq!(thoughts_open(&transcript), [true], "opened again by hand");

    took(&mut transcript, &[
        answer(part_at(1, 1), "words"),
        reasoning(part_at(1, 2), "second"),
    ]);
    transcript.set_thinking_shown(true);
    transcript.take(&thought(part_at(1, 2), ""));
    transcript.fold_streamed_thinking();
    assert_eq!(
        thoughts_open(&transcript),
        [true, true],
        "shown by the toggle"
    );

    transcript.set_thinking_shown(false);
    took(&mut transcript, &[
        answer(part_at(1, 3), "more words"),
        reasoning(part_at(1, 4), "third"),
    ]);
    assert_eq!(thoughts_open(&transcript), [false, false, true]);
}

/// Only a thought that streams opens: one that arrives whole, and every thought with the setting
/// off, starts as the thinking toggle says.
#[test]
fn only_a_streaming_thought_opens_and_only_with_the_setting_on() {
    let mut whole = streaming_open();
    whole.take(&thought(part_at(1, 0), "arrived whole"));
    assert_eq!(thoughts_open(&whole), [false]);
    let mut off = transcript();
    off.take(&reasoning(part_at(1, 0), "streaming"));
    assert_eq!(thoughts_open(&off), [false]);
}

/// A call written whole with no part of it begun first, as a blocking reply writes it, is a call
/// of its own even where an earlier round's call had the same id.
#[test]
fn a_started_call_never_takes_an_earlier_call_with_its_id() {
    let mut transcript = transcript();
    for (message, command) in [(1, "echo alpha"), (3, "echo beta")] {
        took(&mut transcript, &[
            written(
                part_at(message, 0),
                "call_0",
                "shell_execute",
                serde_json::json!({ "command": command }),
                Some(command),
            ),
            running(part_at(message + 1, 0), "call_0"),
            answered(
                part_at(message + 1, 0),
                "call_0",
                Vec::new(),
                false,
                None,
                None,
            ),
        ]);
    }
    let calls = items(&transcript)
        .into_iter()
        .filter(|item| matches!(item, Item::ToolCall { .. }))
        .count();
    assert_eq!(calls, 2);
}

/// Live, a prompt runs under the level its turn opened under, as the turn's record says on a
/// replay: one sent ahead of the opening takes it then, and one that joins a running turn,
/// delivered or arriving, takes the running turn's.
#[test]
fn a_prompt_runs_under_the_level_its_turn_recorded() {
    use meka_base::conversation::Role;
    let ran = |transcript: &Transcript| -> Vec<RanUnder> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::Prompt { ran_under, .. } => Some(*ran_under),
                _ => None,
            })
            .collect()
    };
    let at: chrono::DateTime<chrono::Utc> = "2030-01-01T00:00:00Z".parse().expect("a time");
    let (first, second) = (Uuid::from_u128(11), Uuid::from_u128(12));
    let mut live = transcript();
    let pending = |text: &str, inbox_id: Option<Uuid>| Item::Prompt {
        text: text.to_string(),
        class: inbox_id.map(|_| InboxClass::Steer),
        inbox_id,
        delivered: inbox_id.is_none(),
        ran_under: RanUnder::Pending,
    };
    live.push(pending("typed", None));
    let steer = Uuid::new_v4();
    live.push(pending("a steer", Some(steer)));
    took(&mut live, &[
        turn_at(first, Permission::Workspace, at),
        Event::Recorded(recorded(1, Some(first), Role::User, vec![
            context(),
            words("typed"),
        ])),
    ]);
    assert_eq!(ran(&live), vec![
        RanUnder::Level(Permission::Workspace),
        RanUnder::Pending
    ]);
    took(&mut live, &[
        delivered(steer),
        Event::Recorded(recorded(2, Some(first), Role::User, vec![
            ContentBlock::Inbox {
                item_id: None,
                class: Some(InboxClass::Steer),
                source: Some("bridge".to_string()),
                body: "from another client".to_string(),
                text: "from another client".to_string(),
            },
        ])),
    ]);
    assert_eq!(
        ran(&live),
        vec![RanUnder::Level(Permission::Workspace); 3],
        "a steer delivered and an item arriving join the running turn"
    );
    live.take(&ended_at(
        first,
        meka_base::turn::TurnEnding::succeeded(
            meka_base::conversation::StopReason::EndTurn,
            meka_base::turn::TurnUsage::default(),
        ),
        at,
    ));
    live.push(pending("a followup", None));
    assert_eq!(ran(&live)[3], RanUnder::Pending, "no turn is running");
    took(&mut live, &[
        turn_at(second, Permission::Read, at),
        Event::Recorded(recorded(3, Some(second), Role::User, vec![
            context(),
            words("a followup"),
        ])),
    ]);
    assert_eq!(ran(&live)[3], RanUnder::Level(Permission::Read));
}

/// A compaction landing live is a row in the words a replay of its row uses, with the same steps
/// and summary under it, so a resumed session reads as this one did; the call that handed the
/// summary in is the summary, so it is not a step. Its start and a failure draw nothing, since the
/// working row says a compaction runs.
#[test]
fn a_compaction_is_a_row_in_the_words_its_boundary_replays() {
    use meka_base::conversation::{Message, Role};
    let rounds = vec![
        Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    parts: vec![meka_base::conversation::ReasoningPart::reasoning(
                        "saving the notes first",
                    )],
                    opaque: None,
                    provider_fields: None,
                },
                ContentBlock::ToolUse {
                    id: "call-1".into(),
                    name: "memory_write".into(),
                    input: serde_json::json!({"name": "notes"}),
                    unparsed: None,
                    provider_fields: None,
                },
            ],
            provider_fields: None,
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "call-1".into(),
                content: vec![ToolResultContent::Text {
                    text: "Saved memory 'notes'.".into(),
                }],
                is_error: false,
                display: None,
            }],
            provider_fields: None,
        },
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "call-2".into(),
                name: "context_replace".into(),
                input: serde_json::json!({"summary": "a summary"}),
                unparsed: None,
                provider_fields: None,
            }],
            provider_fields: None,
        },
    ];
    let record = meka_base::conversation::CompactionRecord {
        trigger: meka_base::conversation::CompactionTrigger::Manual,
        source: meka_base::conversation::CompactionSource::Checkpoint,
        memories_written: vec!["notes".to_string()],
        kept_recent: true,
        person_keeps_recent: None,
        // A summary that carries an earlier summary's section heading over, as a second
        // compaction's often does: the record holds it as written.
        written_summary: "a summary\n\n[Checklist]\n\n1. carried over\n".to_string(),
        checkpoint: rounds
            .into_iter()
            .map(meka_base::conversation::RecordedMessage::unrecorded)
            .collect(),
        summarizer: Vec::new(),
    };
    let between_turns = |position: i64, row: Row| meka_runtime::event::Recorded {
        position: RowPosition(position),
        turn_id: None,
        written_in: None,
        at: "2030-01-01T00:00:00Z".parse().expect("a time"),
        row,
        preview: None,
    };
    let mut live = transcript();
    took(&mut live, &[
        Event::Compaction(meka_runtime::event::CompactionEvent::Started {
            id: "c0".to_string(),
            trigger: record.trigger,
        }),
        Event::Recorded(between_turns(1, Row::CompactionFailed {
            failure: meka_base::conversation::FailedCompaction {
                trigger: record.trigger,
                memories_written: Vec::new(),
                checkpoint: Vec::new(),
                summarizer: Vec::new(),
                error: Some(meka_base::error::RecordedFailure::Sentence(
                    "the summarizer failed".to_string(),
                )),
            },
            interrupted: false,
        })),
        Event::Compaction(meka_runtime::event::CompactionEvent::Started {
            id: "c1".to_string(),
            trigger: record.trigger,
        }),
    ]);
    assert!(items(&live).is_empty(), "{:?}", items(&live));
    let row = between_turns(2, Row::Compaction {
        record: record.clone(),
        generation: 1,
    });
    live.take(&Event::Recorded(row.clone()));
    let mut resumed = transcript();
    resumed.load_history_above(page_of(vec![row]));
    let shown = items(&live);
    assert_eq!(
        shown,
        items(&resumed),
        "the replay shows what the live run did"
    );
    let [
        Item::Compaction {
            headline,
            departures,
        },
        Item::Thinking { .. },
        Item::ToolCall {
            name,
            result: Some(_),
            ..
        },
        Item::CompactionSummary { text },
    ] = shown.as_slice()
    else {
        panic!("a compaction row and its three items: {shown:?}");
    };
    assert_eq!(
        headline, "Compacted the conversation on user request.",
        "the row says what set it going, and the memory it wrote is one of its steps"
    );
    assert!(departures.is_empty(), "{departures:?}");
    assert_eq!(name, "memory_write");
    assert_eq!(text, "a summary\n\n[Checklist]\n\n1. carried over");
    for transcript in [&live, &resumed] {
        let entries: Vec<&Entry> = transcript.drawn().collect();
        let head = entries.first().map(|entry| entry.id);
        assert!(
            entries
                .iter()
                .skip(1)
                .all(|entry| entry.compaction.is_some() && entry.compaction == head),
            "every item after the row is the compaction's own: {entries:?}"
        );
    }
    assert!(
        record
            .note()
            .starts_with("Compacted the conversation on user request. Wrote 1 memory: notes."),
    );
}

/// A call drawn live reads as a resumed one does: the change with the file's own numbers, the
/// code a command exited with, the argument an MCP call is shown by and the checklist a batch
/// left, because the log records with each result what the screen draws.
#[test]
fn a_resumed_call_reads_as_the_live_one() {
    use meka_base::{conversation::Role, ports::ToolOutputMetadata};
    let calls: Vec<(&str, serde_json::Value, bool, Option<ToolOutputMetadata>)> = vec![
        (
            "file_edit",
            serde_json::json!({"path": "a.txt", "old_string": "b\n", "new_string": "B\n"}),
            false,
            Some(ToolOutputMetadata::Diff {
                path: None,
                old_text: Some("a\nb\nc\n".into()),
                new_text: Some("a\nB\nc\n".into()),
            }),
        ),
        (
            "file_write",
            serde_json::json!({"path": "new.txt", "content": "one\n"}),
            false,
            Some(ToolOutputMetadata::Diff {
                path: None,
                old_text: Some("old\n".into()),
                new_text: Some("one\n".into()),
            }),
        ),
        (
            "shell_execute",
            serde_json::json!({"command": "make\nmake check"}),
            true,
            Some(ToolOutputMetadata::CommandExit {
                exit_code: Some(2),
                signal: None,
                reason: None,
                closing: None,
            }),
        ),
        (
            "mcp__exa__web_search_exa",
            serde_json::json!({"query": "ratatui", "numResults": 3}),
            false,
            None,
        ),
        (
            "checklist_add",
            serde_json::json!({"items": ["first thing"]}),
            false,
            None,
        ),
    ];
    let listed = vec![meka_base::checklist::ChecklistItem {
        id: 1,
        text: "first thing".into(),
        status: meka_base::checklist::ChecklistStatus::Pending,
        reason: None,
        task: None,
    }];
    let text = |name: &str| match name {
        "shell_execute" => "built\n\nExit code: 2".to_string(),
        _ => "done".to_string(),
    };
    // What the dispatcher records with each result and announces with its end.
    let display_of = |name: &str, metadata: &Option<ToolOutputMetadata>| {
        let mut display = metadata
            .as_ref()
            .map(ToolOutputMetadata::display)
            .unwrap_or_default();
        if meka_tools::checklist::changes_the_list(name) {
            display.checklist = Some(listed.clone());
        }
        display.recorded()
    };

    let mut live = transcript();
    for (index, (name, input, is_error, metadata)) in calls.iter().enumerate() {
        let id = format!("call-{index}");
        let (call, result) = (part_at(1, index), part_at(2, index));
        took(&mut live, &[
            written(
                call,
                &id,
                name,
                input.clone(),
                meka_tools::resolve_primary_param(name, input).as_deref(),
            ),
            running(result, &id),
            output(result, "streamed while it ran\n"),
            answered(
                result,
                &id,
                vec![ToolResultContent::Text { text: text(name) }],
                *is_error,
                display_of(name, metadata),
                metadata.clone(),
            ),
        ]);
    }
    live.take(&Event::Checklist(listed.clone()));

    let uses = calls
        .iter()
        .enumerate()
        .map(|(index, (name, input, ..))| ContentBlock::ToolUse {
            id: format!("call-{index}"),
            name: (*name).into(),
            input: input.clone(),
            unparsed: None,
            provider_fields: None,
        })
        .collect();
    let results = calls
        .iter()
        .enumerate()
        .map(
            |(index, (name, _, is_error, metadata))| ContentBlock::ToolResult {
                tool_use_id: format!("call-{index}"),
                content: vec![ToolResultContent::Text { text: text(name) }],
                is_error: *is_error,
                display: display_of(name, metadata),
            },
        )
        .collect();
    let mut resumed = transcript();
    resumed.load_history_above(page_of(vec![
        recorded(1, None, Role::Assistant, uses),
        recorded(2, None, Role::User, results),
    ]));

    let drawn = |transcript: &Transcript| -> Vec<String> {
        transcript
            .drawn()
            .flat_map(|entry| {
                crate::view::entry_lines(entry, 80, std::path::Path::new("/w"), PromptPadding::Full)
            })
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    };
    let (live, resumed) = (drawn(&live), drawn(&resumed));
    assert_eq!(live, resumed, "the resumed calls draw as the live ones did");
    for expected in [
        "• file_edit a.txt  +1 -1",
        "    2 - b",
        "• file_write new.txt  +1 -1",
        "• shell_execute make  exit 2",
        "• mcp__exa__web_search_exa ratatui",
        "  └ □ first thing",
    ] {
        assert!(
            live.iter().any(|row| row == expected),
            "{expected:?} in {live:#?}"
        );
    }
    assert!(
        !live
            .iter()
            .any(|row| row.contains("Exit code") || row.contains("streamed")),
        "the code is on the row and the result stands for what streamed: {live:#?}"
    );
}

/// An invocation reads alike live and replayed: what it invoked is said, with the words typed with
/// it under it and the images it took.
#[test]
fn an_invocation_reads_alike_live_and_replayed() {
    use meka_base::conversation::Role;
    let opening = vec![
        ContentBlock::TurnContext {
            text: "[context]".into(),
        },
        ContentBlock::Invocation {
            kind: meka_base::conversation::InvocationKind::Skill,
            name: "review".into(),
            directive: "the parser".into(),
            text: "the parser\n\nBase directory for this skill: /skills/review".into(),
        },
        ContentBlock::Image {
            source: ImageSource::Blob {
                hash: "0".repeat(64),
                media_type: "image/png".into(),
                size: 3,
            },
        },
    ];
    let mut live = transcript();
    took(&mut live, &[opened(), said(1, Role::User, opening.clone())]);
    let mut replayed = transcript();
    replayed.load_history_above(page_of(vec![recorded(1, None, Role::User, opening)]));
    for shown in [items(&live), items(&replayed)] {
        assert_eq!(shown.len(), 3, "{shown:?}");
        assert!(
            matches!(shown[0], Item::Notice { text, .. } if text == "Running skill 'review'."),
            "{shown:?}"
        );
        assert!(
            matches!(shown[1], Item::Prompt { text, .. } if text == "the parser"),
            "{shown:?}"
        );
        assert!(matches!(shown[2], Item::Image(_)), "{shown:?}");
    }
}

/// A call no result answered by the time its turn ended never ran: the live screen takes it out
/// as the turn ends, as a replay of the log draws it nowhere.
#[test]
fn a_call_that_never_ran_is_gone_live_and_on_a_replay() {
    let calls = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::ToolCall { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    };
    let mut live = with_summary(TurnEndFact::DEFAULT_SUMMARY.to_vec());
    took(&mut live, &[
        opened(),
        written(
            part_at(1, 0),
            "never",
            "file_read",
            serde_json::json!({}),
            None,
        ),
        ends(meka_base::turn::TurnStatus::Canceled),
    ]);
    assert!(calls(&live).is_empty(), "{:?}", calls(&live));
}

/// A reply a wire split into text blocks is drawn as one text, on a replay as live, where its
/// words streamed into one.
#[test]
fn a_reply_split_into_text_blocks_is_one_text_on_a_replay() {
    let mut live = transcript();
    took(&mut live, &[
        answer(part_at(1, 0), "The answer is "),
        answer(part_at(1, 0), "42."),
    ]);
    let mut replayed = transcript();
    replayed.load_history_above(page_of(vec![recorded(
        1,
        None,
        meka_base::conversation::Role::Assistant,
        vec![words("The answer is "), words("42.")],
    )]));
    let texts = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .filter_map(|item| match item {
                Item::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(texts(&replayed), ["The answer is 42."]);
    assert_eq!(texts(&replayed), texts(&live));
}

/// A fire read behind a round's results is said where it lands, as the stage direction a replay
/// says, with how late it ran when the fire told live says; a replay of the message says the same
/// row after the round's results, without the lateness.
#[test]
fn a_fire_read_behind_a_round_is_said_where_it_lands_and_replayed_there() {
    use meka_base::conversation::Role;
    let schedule_id = "1a2b3c4d-0000-4000-8000-000000000000";
    let fire = || ContentBlock::Scheduled {
        schedule_id: schedule_id.into(),
        prompt: "check the deploy".into(),
        text: "[Schedule 1a2b3c4d fired now]\n\ncheck the deploy".into(),
    };
    let shown = |transcript: &Transcript| -> Vec<String> {
        items(transcript)
            .into_iter()
            .map(|item| match item {
                Item::ToolCall { id, .. } => format!("call {id}"),
                Item::Notice { text, .. } => text.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    };
    let result = || ContentBlock::ToolResult {
        tool_use_id: "c1".into(),
        content: vec![ToolResultContent::Text { text: "a\n".into() }],
        is_error: false,
        display: None,
    };
    let live = |told: Option<Event>| {
        let mut transcript = transcript();
        transcript.take(&opened());
        transcript.take(&said(1, Role::User, vec![context()]));
        if let Some(told) = told {
            transcript.take(&told);
        }
        took(&mut transcript, &[
            written(
                part_at(1, 0),
                "c1",
                "shell_execute",
                serde_json::json!({"command": "ls"}),
                Some("ls"),
            ),
            running(part_at(2, 0), "c1"),
            answered(
                part_at(2, 0),
                "c1",
                vec![ToolResultContent::Text { text: "a\n".into() }],
                false,
                None,
                None,
            ),
            said(2, Role::User, vec![result(), fire()]),
        ]);
        shown(&transcript)
    };
    assert_eq!(
        live(Some(fire_told(
            1,
            schedule_id,
            "check the deploy",
            3,
            chrono::Duration::hours(2)
        ))),
        [
            "call c1",
            "Schedule 1a2b3c4d fired 2h late, replacing 3 missed occurrences: check the deploy"
        ]
    );
    let on_time = live(None);
    assert_eq!(on_time, [
        "call c1",
        "Schedule 1a2b3c4d fired: check the deploy"
    ]);

    let mut replayed = transcript();
    replayed.load_history_above(page_of(vec![
        recorded(1, None, Role::Assistant, vec![ContentBlock::ToolUse {
            id: "c1".into(),
            name: "shell_execute".into(),
            input: serde_json::json!({"command": "ls"}),
            unparsed: None,
            provider_fields: None,
        }]),
        recorded(2, None, Role::User, vec![result(), fire()]),
    ]));
    assert_eq!(shown(&replayed), on_time);
}
