//! The new host's frames held against the old host's, for the same scripted turns: the old side is
//! today's `HttpFrontend` fed by an agent on the script, as a held streaming turn reads it; the new
//! side is a runtime over a temporary installation on the same script, its events through
//! [`frames`]. Each frame is compared payload for payload, the ids and times each side mints put
//! aside. Where the old side cannot be driven in process (a background task, a sub-agent), the new
//! side is held to the assertions the serve test it names makes.

use std::{sync::Arc, time::Duration};

use meka_agent::testing::{call, tool_round};
use meka_base::{
    conversation::{InboxClass, PromptRetention},
    error::{MekaError, Result},
    permission::{EnabledPermissions, Permission, SharedPermission},
    turn::CancelReason,
};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};
use serde_json::Value;
use tokio::sync::Notify;
use uuid::Uuid;

use super::frames::{Delivery, HeldAnswer, Out, Reader, ReaderTerms, Webhooks};
use crate::{
    host::http::{
        errors::ProblemDetail,
        feed::Opener,
        handlers::turn::{
            message_withdrawn, position_for_terminal, served_by_for_terminal, terminal_event_parts,
            turn_response, usage_from,
        },
        http_frontend::{
            FeedWiring, HttpFrontend, PermissionResolution, SessionCapabilities, TurnStarter,
        },
        sse::{SseEvent, SseEventType},
        webhook::WebhookEvent,
    },
    runtime::{
        event::{Answer, ApprovalAnswer, Event, PromptEvent, ReadFrom, TurnEvent},
        handle::{NewInboxItem, NewTurn, SessionHandle, TurnInput, TurnOrigin},
        observer::{Observer, Subscription},
        process::{NewSession, Runtime, RuntimeSettings, RuntimeSetup, Serves, WriteRow},
        prompt::ClientAnswers,
        stream::ProcessEvent,
    },
};

// The tools the scripts call.

/// A call that runs until the test lets it go, or until its turn is stopped.
#[derive(Default)]
struct Pause {
    reached: Notify,
    go: Notify,
}

#[async_trait::async_trait]
impl meka_tools::Tool for Pause {
    fn definition(&self) -> meka_provider::ToolDefinition {
        definition("pause")
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        _input: Value,
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        self.reached.notify_one();
        tokio::select! {
            () = self.go.notified() => Ok(meka_tools::ToolOutput::text("went on".to_string(), false)),
            () = context.cancellation.cancelled() => Err(MekaError::Interrupted),
        }
    }
}

/// A call that answers at once, at `level`: one above the session's is put to a person first.
struct Answers {
    name: &'static str,
    level: Permission,
}

#[async_trait::async_trait]
impl meka_tools::Tool for Answers {
    fn definition(&self) -> meka_provider::ToolDefinition {
        definition(self.name)
    }

    fn required_permission(&self) -> Permission {
        self.level
    }

    async fn execute(
        &self,
        _input: Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        Ok(meka_tools::ToolOutput::text(
            format!("{} answered", self.name),
            false,
        ))
    }
}

fn definition(name: &str) -> meka_provider::ToolDefinition {
    meka_provider::ToolDefinition {
        name: name.to_string(),
        description: "A test's call.".to_string(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        ..Default::default()
    }
}

/// The tools of one side's run.
struct Tools {
    pause: Arc<Pause>,
    all: Vec<Arc<dyn meka_tools::Tool>>,
}

fn tools() -> Tools {
    let pause = Arc::new(Pause::default());
    let all: Vec<Arc<dyn meka_tools::Tool>> = vec![
        Arc::clone(&pause) as Arc<dyn meka_tools::Tool>,
        Arc::new(Answers {
            name: "note",
            level: Permission::Read,
        }),
        Arc::new(Answers {
            name: "write_note",
            level: Permission::Workspace,
        }),
    ];
    Tools { pause, all }
}

// The scripts.

/// What the test does while a scripted turn runs.
#[derive(Clone, Copy, PartialEq)]
enum Act {
    Nothing,
    /// Stop the turn once the paused call runs.
    Stop,
    /// Send the session an item while the paused call runs, then let the call go on.
    Enqueue,
    /// Allow the approval the turn asks.
    Approve,
}

struct Script {
    rounds: Vec<Vec<MockEvent>>,
    reasoning: bool,
    approvals: bool,
    act: Act,
    /// The prompt of a turn run to its end ahead of the one compared, its rounds the script's
    /// first.
    before: Option<&'static str>,
    /// Whether the session compacts on its own, on a window of 200,000 tokens, as the old side's
    /// test agent does once it is set to, and with no checkpoint turn, as that agent has none.
    compacts: bool,
}

fn script(rounds: Vec<Vec<MockEvent>>) -> Script {
    Script {
        rounds,
        reasoning: false,
        approvals: false,
        act: Act::Nothing,
        before: None,
        compacts: false,
    }
}

/// What a session that compacts on its own is configured with on the new side.
const COMPACTS: &str = "\n[session]\ncontext_window = 200000\ncontext_ceiling_percent = 80\n\
                        compact_checkpoint = false\n";

fn thought(text: &str) -> Vec<MockEvent> {
    vec![
        MockEvent::ThinkingDelta {
            text: text.to_string(),
        },
        MockEvent::ThinkingComplete { opaque: None },
    ]
}

/// One side's run of a script: the frames a held streaming turn's client was sent, the answer a
/// held JSON turn would give, and the ids it minted, which the comparison puts aside.
struct Told {
    frames: Vec<SseEvent>,
    answer: Value,
    minted: Vec<(String, &'static str)>,
}

const PROMPT: &str = "Look into it";

/// The context window of the new side's profile, a model no catalog knows.
const CONTEXT_WINDOW: u64 = 1_000_000;

/// The old side: today's frontend on an agent that runs the script, its feed read by the held
/// streaming turn's own receiver, its terminal and its answer assembled as `run_json_turn` does.
async fn old_side(script: &Script) -> Told {
    let tools = tools();
    let registry = meka_tools::ToolRegistry::new();
    for tool in &tools.all {
        registry.register(Arc::clone(tool)).expect("registers");
    }
    let provider = Arc::new(MockProvider::from_rounds(script.rounds.clone()));
    let store = meka_store::Store::for_test().await;
    let frontend = Arc::new(HttpFrontend::with_capabilities(SessionCapabilities {
        supports_reasoning_stream: script.reasoning,
        ..SessionCapabilities::default()
    }));
    // The window the new side's profile states, which `context.measured` names.
    let mut agent = meka_agent::testing::build_test_agent_on(
        meka_tools::session::SessionMaterials::for_test(store.clone()),
        meka_provider::ResolvedProfile {
            provider,
            profile: "mock".to_string(),
            context_window: CONTEXT_WINDOW,
            vision: true,
            max_output_tokens: None,
        },
        Arc::clone(&frontend) as Arc<dyn meka_base::frontend::Frontend>,
        registry,
    );
    if script.compacts {
        agent = agent.compacting_for_test();
    }
    agent.set_permission_for_test(
        SharedPermission::new(Permission::Read, EnabledPermissions::ALL)
            .with_approvals(script.approvals),
    );
    let session = store
        .create_session(None, "mock".to_string())
        .await
        .expect("session");
    agent.cells().session_id.set(session);
    let grace = Duration::from_secs(30);
    frontend.install_feed(session, &FeedWiring::bare(1024, 1024, grace));
    let mut attending = frontend
        .attach_stream(None, true, false)
        .expect("a feed is installed");
    let mut conversation = meka_base::conversation::Conversation::new();
    let mut minted = vec![(session.to_string(), "<session>")];
    if let Some(before) = script.before {
        let turn = Uuid::new_v4();
        let _before = frontend.begin_turn(
            turn,
            TurnStarter::Client,
            Opener {
                holds: true,
                renders: true,
            },
            grace,
            1024,
        );
        let input = meka_agent::TurnInput::from_parts(before.to_string(), Vec::new())
            .expect("words")
            .identified(turn);
        agent
            .run_turn(
                &mut conversation,
                input,
                meka_agent::TurnCancellation::new(),
            )
            .await
            .expect("the turn before");
        frontend.end_turn();
        minted.push((turn.to_string(), "<before>"));
    }
    let _stale = frontend.drain();
    let turn = Uuid::new_v4();
    let cancellation = meka_agent::TurnCancellation::new();
    let (mut receiver, _ids) = frontend.begin_turn(
        turn,
        TurnStarter::Client,
        Opener {
            holds: true,
            renders: true,
        },
        grace,
        1024,
    );
    let opened = frontend.in_flight_turn(Permission::Read);
    let input = meka_agent::TurnInput::from_parts(PROMPT.to_string(), Vec::new())
        .expect("words")
        .identified(turn);
    minted.push((turn.to_string(), "<turn>"));
    let act = async {
        match script.act {
            Act::Nothing => None,
            Act::Stop => {
                tools.pause.reached.notified().await;
                cancellation.cancel(CancelReason::Client);
                None
            }
            Act::Enqueue => {
                tools.pause.reached.notified().await;
                let item = store
                    .inbox_store()
                    .enqueue(
                        meka_store::inbox::NewInboxItem::from_parts(
                            session,
                            InboxClass::Steer,
                            Some("tester".to_string()),
                            "and this",
                        )
                        .expect("an item"),
                    )
                    .await
                    .expect("enqueued");
                tools.pause.go.notify_one();
                Some(item.id)
            }
            Act::Approve => {
                loop {
                    let event = attending.receiver.recv().await.expect("the feed");
                    if event.event_type == SseEventType::ApprovalRequested {
                        let request = event.data["request_id"].as_str().expect("an id");
                        assert!(frontend.resolve_permission(request, PermissionResolution::Allow));
                        break;
                    }
                }
                None
            }
        }
    };
    let (outcome, item) = tokio::join!(
        agent.run_turn(&mut conversation, input, cancellation.clone()),
        act
    );
    if let Some(item) = item {
        minted.push((item.to_string(), "<item>"));
    }
    let facts = frontend.drain();
    let (event_type, data) = terminal_event_parts(
        Ok(outcome.as_ref()),
        cancellation.reason().unwrap_or(CancelReason::Client),
        usage_from(&facts),
        turn,
        session,
        false,
        message_withdrawn(&facts),
        position_for_terminal(&store, session).await,
        served_by_for_terminal(&store, session, turn).await,
    );
    frontend.record_terminal(event_type, data);
    let answer = match &outcome {
        Ok(outcome) => turn_response(&store, session, turn, opened, outcome, &facts)
            .await
            .map(|response| serde_json::to_value(response).expect("serializes")),
        Err(error) => Err(match message_withdrawn(&facts) {
            Some(withdrawn) => {
                ProblemDetail::for_logged_error(error, false).with("message_withdrawn", withdrawn)
            }
            None => ProblemDetail::for_logged_error(error, false),
        }),
    };
    let mut frames = Vec::new();
    while let Ok(frame) = receiver.try_recv() {
        frames.push(frame);
    }
    minted.extend(compactions(&frames));
    Told {
        frames,
        answer: answered(answer),
        minted,
    }
}

/// The ids each side mints its compactions under, as its frames name them.
fn compactions(frames: &[SseEvent]) -> Vec<(String, &'static str)> {
    frames
        .iter()
        .filter_map(|frame| frame.data["compaction_id"].as_str())
        .map(|id| (id.to_string(), "<compaction>"))
        .collect()
}

fn answered(answer: std::result::Result<Value, ProblemDetail>) -> Value {
    match answer {
        Ok(response) => serde_json::json!({ "ok": response }),
        Err(problem) => serde_json::json!({ "err": problem }),
    }
}

/// A runtime over a temporary installation whose sessions all run `provider`, with `tools`.
pub(super) struct Installation {
    root: tempfile::TempDir,
    pub(super) runtime: Runtime,
}

impl Installation {
    pub(super) async fn open(
        provider: Arc<MockProvider>,
        tools: Vec<Arc<dyn meka_tools::Tool>>,
    ) -> Self {
        Self::open_in(
            tempfile::tempdir().expect("a temporary directory"),
            provider,
            tools,
            "",
        )
        .await
    }

    /// [`Self::open`] in `root`, whose `work` directory a script may name a path in, its
    /// configuration ending with `more`.
    async fn open_in(
        root: tempfile::TempDir,
        provider: Arc<MockProvider>,
        tools: Vec<Arc<dyn meka_tools::Tool>>,
        more: &str,
    ) -> Self {
        let config = root.path().join("config");
        std::fs::create_dir_all(&config).expect("the config directory");
        std::fs::create_dir_all(root.path().join("work")).expect("the work directory");
        std::fs::write(
            config.join("config.toml"),
            format!(
                "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                 \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                 [profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n\n[permissions]\n\
                 default = \"read\"\nenabled = [\"none\", \"read\", \"workspace\", \
                 \"unrestricted\"]\n\n[background]\nenabled = true\n{more}",
            ),
        )
        .expect("config.toml");
        let directories =
            meka_base::paths::Directories::new(Some(config), Some(root.path().join("data")));
        let config = meka_base::config::ResolvedConfig::resolve(
            meka_base::config::CliOverrides::default(),
            &meka_base::config::Environment::default(),
            &directories,
        );
        let opened = Runtime::open(RuntimeSetup {
            config,
            clock: meka_base::clock::Clock::system(),
            serves: Serves::Nothing,
            settings: RuntimeSettings {
                idle_release: None,
                delete_when_idle: false,
                max_concurrent_turns: None,
                inbox_retry_ceiling: Duration::from_secs(60),
                reattach_grace: Duration::from_secs(30),
                shutdown_grace: Duration::from_secs(5),
                replay_events: 1024,
                default_directory: None,
            },
            serving: None,
            item_error_text: Some(super::frames::item_error_text(false)),
            item_reason_text: None,
            one_shot: false,
            mcp_without_servers: false,
            providers: Some(Arc::new(move |_| {
                Arc::clone(&provider) as Arc<dyn meka_provider::Provider>
            })),
            tools,
        })
        .await
        .expect("the runtime opens");
        Self {
            root,
            runtime: opened.runtime,
        }
    }

    fn work(&self) -> std::path::PathBuf {
        self.root.path().join("work")
    }

    pub(super) async fn session(&self, approvals: bool, reasoning: bool) -> (SessionHandle, Uuid) {
        let handle = self
            .runtime
            .create(NewSession {
                level: Permission::Read,
                approvals,
                profile: None,
                project: None,
                directory: self.work(),
                roots: Vec::new(),
                run_roots: Vec::new(),
                readable_roots: Vec::new(),
                answers: ClientAnswers {
                    approvals: true,
                    elicitations: false,
                    on_return: false,
                    shows_reasoning: reasoning,
                },
                write_row: WriteRow::Now,
                token_id: None,
            })
            .await
            .expect("the session is created");
        let id = handle.id().expect("its row is written");
        (handle, id)
    }

    pub(super) async fn shut_down(self) {
        self.runtime.shutdown().await;
    }
}

/// The observer a held streaming turn's client attaches as, which reads from its attaching on.
fn streaming(reasoning: bool) -> Observer {
    Observer {
        reads_from: ReadFrom::Now,
        attends: Some(Some(meka_base::frontend::APPROVAL_TIMEOUT)),
        shows_reasoning: reasoning,
        keeps_loaded: true,
        misses_nothing: true,
        ..Observer::default()
    }
}

pub(super) fn turn_of(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), Vec::new()).expect("words"),
        origin: TurnOrigin::Person,
        if_unanswered: PromptRetention::Keep,
        held: true,
    }
}

/// `out` as frames, a record due read from the catalog as the host reads it.
async fn sent(runtime: &Runtime, out: Vec<Out>, frames: &mut Vec<SseEvent>) {
    for out in out {
        match out {
            Out::Frame(frame) => frames.push(frame),
            Out::RecordDue(due) => {
                let listed = runtime
                    .catalog()
                    .show(due.session)
                    .await
                    .expect("the record");
                frames.extend(due.frame(&listed));
            }
        }
    }
}

/// The new side: the same script on a runtime, the turn's events through a reader's translator
/// and a held answer's.
async fn new_side(script: &Script) -> Told {
    let tools = tools();
    let provider = Arc::new(MockProvider::from_rounds(script.rounds.clone()));
    let installation = Installation::open_in(
        tempfile::tempdir().expect("a temporary directory"),
        provider,
        tools.all.clone(),
        if script.compacts { COMPACTS } else { "" },
    )
    .await;
    let (session, id) = installation
        .session(script.approvals, script.reasoning)
        .await;
    let mut subscription = session
        .attach(streaming(script.reasoning))
        .await
        .expect("attaches");
    let mut minted = vec![(id.to_string(), "<session>")];
    if let Some(before) = script.before {
        let admitted = session.start(turn_of(before)).await.expect("admitted");
        loop {
            let published = subscription.next().await.expect("the turn's events");
            if let Event::Turn(TurnEvent::Ended(closing)) = &*published.event
                && closing.turn_id == admitted.turn_id
            {
                break;
            }
        }
        minted.push((admitted.turn_id.to_string(), "<before>"));
    }
    let admitted = session.start(turn_of(PROMPT)).await.expect("admitted");
    let mut reader = Reader::new(ReaderTerms {
        session: id,
        reads_from: ReadFrom::Now,
        reasoning: script.reasoning,
        relay_provider_errors: false,
        sub_agent: false,
        ring_holds_nothing: false,
    });
    let mut held = HeldAnswer::new(id, admitted.turn_id, false);
    minted.push((admitted.turn_id.to_string(), "<turn>"));
    let act = async {
        match script.act {
            Act::Stop => {
                tools.pause.reached.notified().await;
                session
                    .stop(Some(admitted.turn_id), CancelReason::Client)
                    .await
                    .expect("stops");
                None
            }
            Act::Enqueue => {
                tools.pause.reached.notified().await;
                let enqueued = session
                    .enqueue(NewInboxItem {
                        class: InboxClass::Steer,
                        source: Some("tester".to_string()),
                        body: "and this".to_string(),
                        key: None,
                    })
                    .await
                    .expect("enqueued");
                tools.pause.go.notify_one();
                Some(enqueued.item.id)
            }
            Act::Nothing | Act::Approve => None,
        }
    };
    let read = async {
        let mut frames = Vec::new();
        loop {
            let published = subscription.next().await.expect("the turn's events");
            if let Event::Prompt(PromptEvent::Opened(prompt)) = &*published.event
                && script.act == Act::Approve
            {
                session
                    .answer(
                        subscription.id(),
                        prompt.id,
                        Answer::Approval(ApprovalAnswer::Allow),
                    )
                    .await
                    .expect("answers");
            }
            let out = reader.translate(&published);
            sent(&installation.runtime, out, &mut frames).await;
            if let Some(answer) = held.read(&published.event) {
                break (frames, answer);
            }
        }
    };
    let ((frames, answer), item) = tokio::join!(read, act);
    if let Some(item) = item {
        minted.push((item.to_string(), "<item>"));
    }
    drop(subscription);
    installation.shut_down().await;
    minted.extend(compactions(&frames));
    Told {
        frames,
        answer: answered(answer.map(|response| serde_json::to_value(response).expect("json"))),
        minted,
    }
}

// The comparison.

/// The keys whose values are clock times, which each side reads off its own clock.
const TIMES: &[&str] = &[
    "started_at",
    "ended_at",
    "created_at",
    "updated_at",
    "expires_at",
];

/// `value` with what `minted` names put as its name, clock times as `<time>` and a prompt's
/// request id as `<request>`, and a turn's context block as [`normalized_context`] says.
fn normalized(value: &Value, minted: &[(String, &'static str)]) -> Value {
    match value {
        Value::Object(fields)
            if fields.get("type").and_then(Value::as_str) == Some("turn_context") =>
        {
            let mut fields = fields.clone();
            if let Some(text) = fields.get("text").and_then(Value::as_str) {
                let text = normalized_context(text);
                fields.insert("text".to_string(), Value::String(text));
            }
            Value::Object(fields)
        }
        Value::Object(fields) => {
            let mut said: serde_json::Map<String, Value> = fields
                .iter()
                .map(|(key, value)| {
                    let value = if TIMES.contains(&key.as_str()) && value.is_string() {
                        Value::String("<time>".to_string())
                    } else {
                        normalized(value, minted)
                    };
                    (key.clone(), value)
                })
                .collect();
            if fields.get("type").and_then(Value::as_str) == Some("inbox")
                && let Some(Value::String(text)) = said.get_mut("text")
            {
                *text = without_arrival(text);
            }
            Value::Object(said)
        }
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| normalized(value, minted))
                .collect(),
        ),
        Value::String(text) => {
            let mut text = text.clone();
            for (id, name) in minted {
                text = text.replace(id.as_str(), name);
            }
            if text.starts_with("req_") {
                text = "<request>".to_string();
            }
            Value::String(text)
        }
        other => other.clone(),
    }
}

/// An inbox block's text with the minute its item arrived, a date, a time and an offset, put as
/// `<time>`, and nothing else of it.
fn without_arrival(text: &str) -> String {
    const ARRIVED: &str = "arrived ";
    let Some(at) = text.find(ARRIVED) else {
        return text.to_string();
    };
    let start = at + ARRIVED.len();
    let rest = &text[start..];
    let end = rest
        .match_indices([' ', ']'])
        .nth(2)
        .map_or(rest.len(), |(end, _)| end);
    format!("{}<time>{}", &text[..start], &rest[end..])
}

/// A turn's context block with what differs by run put as its name: the working directory, a
/// temporary one on each side, and the date. The entries of its `[Available tools]` section are
/// put aside as `<tools>`, and nothing else: the old side's test agent registers the script's
/// tools alone, where the runtime registers every built-in beside them, so the two lists differ by
/// what each side is, not by its run. Every other section's entries are compared.
fn normalized_context(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut in_tools = false;
    for line in text.lines() {
        if line.starts_with('[') || line.starts_with("</context>") {
            in_tools = line == "[Available tools]";
        }
        let line = if line.starts_with("Working directory: ") {
            "Working directory: <directory>".to_string()
        } else if line.starts_with("Date: ") {
            "Date: <time>".to_string()
        } else if in_tools && line.starts_with("- **") {
            if lines.last().is_some_and(|last| last == "<tools>") {
                continue;
            }
            "<tools>".to_string()
        } else {
            line.to_string()
        };
        lines.push(line);
    }
    lines.join("\n")
}

/// An inbox block's arrival is put aside, and the rest of its text is compared.
#[test]
fn an_inbox_block_sets_aside_its_arrival_alone() {
    assert_eq!(
        without_arrival("[Message arrived 2026-11-27 10:39 +00:00 while you were working]\nhi"),
        "[Message arrived <time> while you were working]\nhi"
    );
    assert_eq!(
        without_arrival("[Message from ops, arrived 2026-11-27 10:40 +00:00]\nhi"),
        "[Message from ops, arrived <time>]\nhi"
    );
}

/// Only the tool list's own entries are put aside: an entry of another section that differs is
/// compared, as an entry the tool list holds is not.
#[test]
fn a_context_block_sets_aside_its_tool_list_alone() {
    let block = |tools: &str, background: &str| {
        format!(
            "<context>\n[Available tools]\nSchemas are in the API tool catalog.\n\n{tools}\n\n\
             [Background]\nTasks still running.\n\n{background}\n</context>"
        )
    };
    let one = block("- **note** (level `read`)", "- **task_1**: a build");
    assert_eq!(
        normalized_context(&one),
        normalized_context(&block(
            "- **note** (level `read`)\n- **file_read** (level `read`)",
            "- **task_1**: a build"
        )),
        "the tool lists differ by side"
    );
    assert_ne!(
        normalized_context(&one),
        normalized_context(&block("- **note** (level `read`)", "- **task_2**: a test")),
        "a background task differs by what ran"
    );
}

/// A frame as the comparison holds it: its type, its payload normalized, and whether it carries
/// an id.
fn seen(told: &Told) -> Vec<(&'static str, Value, bool)> {
    told.frames
        .iter()
        .map(|frame| {
            (
                frame.event_type.as_str(),
                normalized(&frame.data, &told.minted),
                frame.id.is_some(),
            )
        })
        .collect()
}

/// Both sides of `script`, the new side's frames with its one frame the old side lacks taken out
/// by name: the `session.updated` its first prompt's title is told by, in the turn compared when
/// no turn ran before it.
async fn compared(script: Script) -> (Vec<(&'static str, Value, bool)>, Value) {
    let old = old_side(&script).await;
    let new = new_side(&script).await;
    let mut new_frames = seen(&new);
    if script.before.is_none() {
        let titled = new_frames
            .iter()
            .position(|(event, data, _)| *event == "session.updated" && data["title"] == PROMPT)
            .unwrap_or_else(|| panic!("the first prompt's title is told: {new_frames:#?}"));
        new_frames.remove(titled);
    }
    let old_frames = seen(&old);
    assert_eq!(
        old_frames, new_frames,
        "old frames, then new frames, for the same script"
    );
    let old_answer = normalized(&old.answer, &old.minted);
    let new_answer = normalized(&new.answer, &new.minted);
    assert_eq!(old_answer, new_answer, "old answer, then new answer");
    (old_frames, old_answer)
}

/// A turn that answers in words.
#[tokio::test]
async fn a_turn_that_answers_is_told_the_same_way() {
    let (frames, _) = compared(script(vec![text_round("hello")])).await;
    let kinds: Vec<_> = frames.iter().map(|(event, ..)| *event).collect();
    assert_eq!(kinds, [
        "turn.started",
        "message.appended",
        "assistant_text.delta",
        "context.measured",
        "turn.finished"
    ]);
}

/// A turn that thinks, calls, and answers, to a client shown reasoning.
#[tokio::test]
async fn a_turn_that_thinks_calls_and_answers_is_told_the_same_way() {
    let mut first = thought("let me look");
    first.extend(tool_round(vec![call(
        "tu_1",
        "note",
        serde_json::json!({"text": "a"}),
    )]));
    let (frames, _) = compared(Script {
        reasoning: true,
        ..script(vec![first, text_round("done")])
    })
    .await;
    assert!(
        frames.iter().any(|(event, ..)| *event == "thinking.delta"),
        "{frames:#?}"
    );
    assert!(
        frames
            .iter()
            .any(|(event, ..)| *event == "tool_call.completed"),
        "{frames:#?}"
    );
}

/// An item that arrives while a call runs, then a reply of thinking alone that is nudged, to a
/// client not shown reasoning.
#[tokio::test]
async fn an_item_at_a_call_and_a_nudge_are_told_the_same_way() {
    let mut thinking_only = thought("hmm");
    thinking_only.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    });
    let (frames, _) = compared(Script {
        act: Act::Enqueue,
        ..script(vec![
            tool_round(vec![call("tu_1", "pause", serde_json::json!({}))]),
            thinking_only,
            text_round("answered"),
        ])
    })
    .await;
    let kinds: Vec<_> = frames.iter().map(|(event, ..)| *event).collect();
    assert!(kinds.contains(&"inbox.delivered"), "{kinds:?}");
    assert!(kinds.contains(&"turn.nudged"), "{kinds:?}");
    assert!(!kinds.contains(&"thinking.delta"), "{kinds:?}");
}

/// A turn stopped while a call runs.
#[tokio::test]
async fn a_stopped_turn_is_told_the_same_way() {
    let (frames, answer) = compared(Script {
        act: Act::Stop,
        ..script(vec![tool_round(vec![call(
            "tu_1",
            "pause",
            serde_json::json!({}),
        )])])
    })
    .await;
    assert_eq!(
        frames.last().map(|(event, ..)| *event),
        Some("turn.canceled")
    );
    assert!(answer.get("err").is_some(), "{answer}");
}

/// A turn whose provider fails.
#[tokio::test]
async fn a_failed_turn_is_told_the_same_way() {
    let (frames, answer) = compared(script(vec![vec![MockEvent::Fail {
        message: "the upstream broke".to_string(),
    }]]))
    .await;
    assert_eq!(frames.last().map(|(event, ..)| *event), Some("turn.failed"));
    assert!(answer.get("err").is_some(), "{answer}");
}

/// A turn that asks an approval and is allowed.
#[tokio::test]
async fn an_approval_asked_and_answered_is_told_the_same_way() {
    let (frames, _) = compared(Script {
        approvals: true,
        act: Act::Approve,
        ..script(vec![
            tool_round(vec![call(
                "tu_1",
                "write_note",
                serde_json::json!({"text": "x"}),
            )]),
            text_round("written"),
        ])
    })
    .await;
    let kinds: Vec<_> = frames.iter().map(|(event, ..)| *event).collect();
    assert!(kinds.contains(&"approval.requested"), "{kinds:?}");
    assert!(kinds.contains(&"approval.resolved"), "{kinds:?}");
}

/// A turn whose request overflows the context window, compacted mid-way by the summarizer's
/// round and then answered: the compaction told as today, and what it keeps of the turn's own
/// rows neither told again nor answered twice. The measure taken once the compaction is written
/// is held apart, by name: each side's count is its own assembly's estimate of its system prompt,
/// and the runtime tells it behind the compaction's row, which is published as it is written,
/// where today it comes ahead of `context.compacted`.
#[tokio::test]
async fn a_turn_compacted_mid_way_is_told_the_same_way() {
    let script = Script {
        before: Some("first"),
        compacts: true,
        ..script(vec![
            text_round("noted"),
            vec![MockEvent::FailContextOverflow {
                message: "prompt is too long".to_string(),
            }],
            text_round("the summary"),
            text_round("answered"),
        ])
    };
    let old = old_side(&script).await;
    let new = new_side(&script).await;
    let measured_apart = |told: &Told, offset: isize| {
        let mut frames = seen(told);
        let compacted = frames
            .iter()
            .position(|(event, ..)| *event == "context.compacted")
            .unwrap_or_else(|| panic!("the compaction is told: {frames:#?}"));
        let measured = compacted.checked_add_signed(offset).expect("a position");
        assert_eq!(frames[measured].0, "context.measured", "{frames:#?}");
        frames.remove(measured);
        frames
    };
    let old_frames = measured_apart(&old, -1);
    let new_frames = measured_apart(&new, 1);
    assert_eq!(
        old_frames, new_frames,
        "old frames, then new frames, for the same script"
    );
    let old_answer = normalized(&old.answer, &old.minted);
    let new_answer = normalized(&new.answer, &new.minted);
    assert_eq!(old_answer, new_answer, "old answer, then new answer");
    let kinds: Vec<_> = new_frames.iter().map(|(event, ..)| *event).collect();
    assert_eq!(kinds, [
        "turn.started",
        "message.appended",
        "context.compacting",
        "context.compacted",
        "assistant_text.delta",
        "context.measured",
        "turn.finished"
    ]);
    let said: Vec<_> = new_answer["ok"]["messages"]
        .as_array()
        .expect("the turn's messages")
        .iter()
        .filter(|message| message["role"] == "user")
        .collect();
    assert_eq!(
        said.len(),
        1,
        "the opening is answered once: {new_answer:#}"
    );
}

// Against the serve tests.

/// A session's events read from `from`, through a reader's translator, until `until` says the
/// frames read are enough.
async fn read_until(
    runtime: &Runtime,
    subscription: &mut Subscription,
    reader: &mut Reader,
    until: impl Fn(&[SseEvent]) -> bool,
) -> Vec<SseEvent> {
    let mut frames = Vec::new();
    while !until(&frames) {
        let published = subscription.next().await.expect("the session's events");
        sent(runtime, reader.translate(&published), &mut frames).await;
    }
    frames
}

fn ended(frames: &[SseEvent]) -> bool {
    frames
        .iter()
        .any(|frame| frame.event_type == SseEventType::TurnFinished)
}

fn first(frames: &[SseEvent], event_type: SseEventType) -> &Value {
    &frames
        .iter()
        .find(|frame| frame.event_type == event_type)
        .unwrap_or_else(|| panic!("a {}: {frames:#?}", event_type.as_str()))
        .data
}

/// What `tests/serve.rs`'s `a_report_riding_a_client_turn_is_announced_on_the_feed` asserts of a
/// background task's report riding a client's turn, and what its
/// `task_webhook_payload_omits_the_command_line` asserts of the task's `task.finished` delivery.
#[tokio::test]
async fn a_background_task_s_report_and_delivery_are_told_as_the_serve_tests_hold() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        tool_round(vec![call(
            "tu_1",
            "pause",
            serde_json::json!({"text": "SECRET-TOKEN-IN-COMMAND", "background": true}),
        )]),
        text_round("started"),
        text_round("reported"),
    ]));
    let pause = Arc::new(Pause::default());
    let detached: Arc<dyn meka_tools::Tool> = Arc::new(meka_tools::DetachableForTest(Arc::clone(
        &pause,
    )
        as Arc<dyn meka_tools::Tool>));
    let installation = Installation::open(provider, vec![detached]).await;
    let mut process = installation.runtime.subscribe(ReadFrom::Now);
    let (session, id) = installation.session(false, false).await;
    let mut subscription = session.attach(streaming(false)).await.expect("attaches");
    session.start(turn_of("run it")).await.expect("admitted");
    // The first turn ends with the task running, which then finishes, so its report rides the
    // next turn.
    loop {
        let published = subscription.next().await.expect("the turn's events");
        if matches!(&*published.event, Event::Turn(TurnEvent::Ended(_))) {
            break;
        }
    }
    pause.reached.notified().await;
    pause.go.notify_one();
    let mut webhooks = Webhooks::new(false);
    let mut deliveries: Vec<Delivery> = Vec::new();
    let task = loop {
        let published = process.next().await.expect("the process's events");
        deliveries.extend(webhooks.deliveries(&published));
        if let ProcessEvent::Task(task) = &*published.event
            && task.status.is_terminal()
        {
            break task.id.clone();
        }
    };
    let finished: Vec<&Delivery> = deliveries
        .iter()
        .filter(|delivery| delivery.event == WebhookEvent::TaskFinished)
        .collect();
    let [delivery] = finished.as_slice() else {
        panic!("one delivery of the task's end: {deliveries:#?}");
    };
    assert_eq!(delivery.event, WebhookEvent::TaskFinished);
    assert_eq!(delivery.claims.as_deref(), Some(task.as_str()));
    assert!(
        !delivery
            .data
            .to_string()
            .contains("SECRET-TOKEN-IN-COMMAND"),
        "{delivery:?}"
    );
    assert!(delivery.data.get("label").is_none(), "{delivery:?}");
    assert_eq!(delivery.data["tool"], "pause");
    assert_eq!(delivery.data["task_id"], task.as_str());

    let mut reader = Reader::new(ReaderTerms {
        session: id,
        reads_from: ReadFrom::Now,
        reasoning: false,
        relay_provider_errors: false,
        sub_agent: false,
        ring_holds_nothing: false,
    });
    session.start(turn_of("and now?")).await.expect("admitted");
    let frames = read_until(&installation.runtime, &mut subscription, &mut reader, ended).await;
    let at = |event_type: SseEventType| {
        frames
            .iter()
            .position(|frame| frame.event_type == event_type)
            .unwrap_or_else(|| panic!("a {}: {frames:#?}", event_type.as_str()))
    };
    let (started, opening, reply) = (
        at(SseEventType::TurnStarted),
        at(SseEventType::MessageAppended),
        at(SseEventType::AssistantTextDelta),
    );
    assert!(started < opening && opening < reply, "{frames:#?}");
    let opening = &frames[opening].data;
    let kinds: Vec<&str> = opening["content"]
        .as_array()
        .expect("blocks")
        .iter()
        .filter_map(|block| block["type"].as_str())
        .collect();
    assert_eq!(
        kinds,
        ["turn_context", "background_report", "text"],
        "{opening}"
    );
    assert_eq!(opening["content"][1]["task_ids"], serde_json::json!([task]));
    assert!(
        opening["content"][1]["text"]
            .as_str()
            .unwrap_or_default()
            .starts_with("[Background task reporting"),
        "{opening}"
    );
    assert_eq!(opening["content"][2]["text"], "and now?", "{opening}");
    drop(subscription);
    installation.shut_down().await;
}

/// What `tests/serve.rs`'s `a_running_sub_agents_feed_streams_its_tool_calls_and_its_terminal`
/// asserts of a running sub-agent's feed: opened by a `turn.started` naming the parent and its
/// `agent_spawn` call, each tool call in full, closed by a terminal that names no position, and
/// nothing of it rolled up on the parent's feed. The worker is held as its call opens it, so its
/// feed is read from before its turn.
#[tokio::test]
async fn a_sub_agent_s_feed_is_told_as_the_serve_test_holds() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let notes = root.path().join("work").join("notes.txt");
    let provider = Arc::new(MockProvider::from_rounds(vec![
        tool_round(vec![call(
            "tu_1",
            "agent_spawn",
            serde_json::json!({"prompt": "read the notes"}),
        )]),
        tool_round(vec![call(
            "tu_w",
            "file_read",
            serde_json::json!({"path": notes}),
        )]),
        text_round("worker done"),
        text_round("dispatched"),
    ]));
    let installation = Installation::open_in(root, provider, Vec::new(), "").await;
    std::fs::write(&notes, "hello").expect("the notes");
    let held = Arc::new(crate::runtime::tree::Held::default());
    installation
        .runtime
        .hold_children_for_test(crate::runtime::tree::ChildHolds {
            turn: Some(Arc::clone(&held)),
            ..Default::default()
        });
    let mut process = installation.runtime.subscribe(ReadFrom::Now);
    let (parent, parent_id) = installation.session(false, false).await;
    let mut parent_events = parent.attach(streaming(false)).await.expect("attaches");
    parent
        .start(turn_of("delegate it"))
        .await
        .expect("admitted");
    held.reached.notified().await;
    // The worker's record, created as its parent's call opened it, names it.
    let worker = loop {
        let published = process.next().await.expect("the process's events");
        if let ProcessEvent::SessionCreated(record) = &*published.event
            && let Some(row) = &record.row
            && row.parent_id == Some(parent_id)
        {
            break row.id;
        }
    };
    // The attach is sent ahead of the turn the held call sends once it goes on.
    let observing = installation.runtime.observe(worker, Observer {
        reads_from: ReadFrom::Held,
        ..Observer::default()
    });
    held.open.notify_one();
    let mut feed = observing
        .await
        .expect("the worker's feed opens while it runs");
    let mut reader = Reader::new(ReaderTerms {
        session: worker,
        reads_from: ReadFrom::Held,
        reasoning: false,
        relay_provider_errors: false,
        sub_agent: true,
        ring_holds_nothing: false,
    });
    let body = read_until(&installation.runtime, &mut feed, &mut reader, ended).await;

    let started = first(&body, SseEventType::TurnStarted);
    assert_eq!(started["source"], "parent", "{started}");
    assert_eq!(started["parent_id"], parent_id.to_string(), "{started}");
    assert_eq!(started["tool_call_id"], "tu_1", "{started}");
    assert_eq!(started["session_id"], worker.to_string(), "{started}");
    let call = body
        .iter()
        .find(|frame| {
            frame.event_type == SseEventType::ToolCallExecuting && frame.data["id"] == "tu_w"
        })
        .map(|frame| &frame.data)
        .unwrap_or_else(|| panic!("the worker's tool call streams in full: {body:#?}"));
    assert_eq!(call["name"], "file_read", "{call}");
    assert_eq!(
        call["input"]["path"],
        notes.to_string_lossy().as_ref(),
        "{call}"
    );
    let finished = first(&body, SseEventType::TurnFinished);
    assert_eq!(finished["session_id"], worker.to_string(), "{finished}");
    assert_eq!(finished["stop_reason"], "end_turn", "{finished}");
    assert!(
        finished.get("position").is_none(),
        "a worker's terminal names no position: {finished}"
    );
    let mut parent_reader = Reader::new(ReaderTerms {
        session: parent_id,
        reads_from: ReadFrom::Now,
        reasoning: false,
        relay_provider_errors: false,
        sub_agent: false,
        ring_holds_nothing: false,
    });
    let parent_body = read_until(
        &installation.runtime,
        &mut parent_events,
        &mut parent_reader,
        ended,
    )
    .await;
    assert!(
        parent_body
            .iter()
            .all(|frame| frame.data["session_id"] == parent_id.to_string()),
        "the parent's feed carries no rollup of the worker: {parent_body:#?}"
    );
    drop(feed);
    drop(parent_events);
    installation.shut_down().await;
}
