//! The host in process: its router's layers; each scripted turn told by the runtime's events,
//! through [`frames`], in the order a held streaming turn's client is sent them; what the serve
//! tests assert of a background task and a sub-agent, held on the runtime; and the turn route and
//! the webhooks driven through the host's own functions.

use std::{sync::Arc, time::Duration};

use meka_agent::testing::{call, tool_round};
use meka_base::{
    conversation::{InboxClass, PromptRetention},
    error::{MekaError, Result},
    permission::Permission,
};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};
use meka_runtime::{
    event::{Answer, ApprovalAnswer, Event, PromptEvent, PromptId, ReadFrom, TurnEvent},
    handle::{NewInboxItem, NewTurn, SessionHandle, TurnInput, TurnOrigin},
    observer::{Observer, Subscription},
    process::{NewSession, Runtime, RuntimeSettings, RuntimeSetup, Serves, WriteRow},
    prompt::ClientAnswers,
    stream::ProcessEvent,
};
use serde_json::Value;
use tokio::sync::Notify;
use uuid::Uuid;

use super::frames::{Delivery, HeldAnswer, Out, Reader, ReaderTerms, Webhooks};
use crate::{
    errors::ProblemDetail,
    sse::{SseEvent, SseEventType},
    webhook::WebhookEvent,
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

/// The tools of a script's run.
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
    /// Whether the session compacts on its own, on a window of 200,000 tokens, with no checkpoint
    /// turn.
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

/// What a session that compacts on its own is configured with.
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

/// A script's run: the frames a held streaming turn's client was sent, and the answer a held JSON
/// turn would give.
struct Told {
    frames: Vec<SseEvent>,
    answer: Value,
}

const PROMPT: &str = "Look into it";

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
        Self::open_in_on(
            root,
            provider,
            tools,
            more,
            meka_base::clock::Clock::system(),
        )
        .await
    }

    /// [`Self::open_in`], its store on `clock`.
    async fn open_in_on(
        root: tempfile::TempDir,
        provider: Arc<MockProvider>,
        tools: Vec<Arc<dyn meka_tools::Tool>>,
        more: &str,
        clock: meka_base::clock::Clock,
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
            clock,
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
        attends: Some(Some(meka_base::ports::APPROVAL_TIMEOUT)),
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

/// `script` on a runtime, the turn's events through a reader's translator and a held answer's.
async fn told(script: &Script) -> Told {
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
    let act = async {
        match script.act {
            Act::Stop => {
                tools.pause.reached.notified().await;
                session.stop(Some(admitted.turn_id)).await.expect("stops");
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
    let ((frames, answer), _item) = tokio::join!(read, act);
    drop(subscription);
    installation.shut_down().await;
    Told {
        frames,
        answer: answered(answer.map(|response| serde_json::to_value(response).expect("json"))),
    }
}

// Each turn's frames, in order.

/// The frames of `told`, in order: each one's event and whether it carries an id.
fn order(told: &Told) -> Vec<(&'static str, bool)> {
    told.frames
        .iter()
        .map(|frame| (frame.event_type.as_str(), frame.id.is_some()))
        .collect()
}

/// A turn that answers in words.
#[tokio::test]
async fn a_turn_that_answers_is_told_in_its_order() {
    let told = told(&script(vec![text_round("hello")])).await;
    assert_eq!(order(&told), [
        ("turn.started", true),
        ("message.appended", true),
        ("session.updated", true),
        ("assistant_text.delta", true),
        ("context.measured", true),
        ("turn.finished", true),
    ]);
}

/// A turn that thinks, calls, and answers, to a client shown reasoning.
#[tokio::test]
async fn a_turn_that_thinks_calls_and_answers_is_told_in_its_order() {
    let mut first = thought("let me look");
    first.extend(tool_round(vec![call(
        "tu_1",
        "note",
        serde_json::json!({"text": "a"}),
    )]));
    let told = told(&Script {
        reasoning: true,
        ..script(vec![first, text_round("done")])
    })
    .await;
    let frames = order(&told);
    assert_eq!(frames, [
        ("turn.started", true),
        ("message.appended", true),
        ("session.updated", true),
        ("thinking.delta", true),
        ("tool_call.composing", true),
        ("tool_call.executing", true),
        ("context.measured", true),
        ("tool_call.completed", true),
        ("assistant_text.delta", true),
        ("context.measured", true),
        ("turn.finished", true),
    ]);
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
async fn an_item_at_a_call_and_a_nudge_are_told_in_their_order() {
    let mut thinking_only = thought("hmm");
    thinking_only.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    });
    let told = told(&Script {
        act: Act::Enqueue,
        ..script(vec![
            tool_round(vec![call("tu_1", "pause", serde_json::json!({}))]),
            thinking_only,
            text_round("answered"),
        ])
    })
    .await;
    let frames = order(&told);
    assert_eq!(frames, [
        ("turn.started", true),
        ("message.appended", true),
        ("session.updated", true),
        ("tool_call.composing", true),
        ("tool_call.executing", true),
        ("context.measured", true),
        ("tool_call.completed", true),
        ("context.measured", true),
        ("inbox.delivered", true),
        ("turn.nudged", true),
        ("assistant_text.delta", true),
        ("context.measured", true),
        ("turn.finished", true),
    ]);
    let kinds: Vec<_> = frames.iter().map(|(event, ..)| *event).collect();
    assert!(kinds.contains(&"inbox.delivered"), "{kinds:?}");
    assert!(kinds.contains(&"turn.nudged"), "{kinds:?}");
    assert!(!kinds.contains(&"thinking.delta"), "{kinds:?}");
}

/// A turn stopped while a call runs.
#[tokio::test]
async fn a_stopped_turn_is_told_in_its_order() {
    let told = told(&Script {
        act: Act::Stop,
        ..script(vec![tool_round(vec![call(
            "tu_1",
            "pause",
            serde_json::json!({}),
        )])])
    })
    .await;
    let frames = order(&told);
    assert_eq!(frames, [
        ("turn.started", true),
        ("message.appended", true),
        ("session.updated", true),
        ("tool_call.composing", true),
        ("tool_call.executing", true),
        ("context.measured", true),
        ("tool_call.completed", true),
        ("turn.canceled", true),
    ]);
    assert_eq!(
        frames.last().map(|(event, ..)| *event),
        Some("turn.canceled")
    );
    assert!(told.answer.get("err").is_some(), "{}", told.answer);
}

/// A turn whose provider fails.
#[tokio::test]
async fn a_failed_turn_is_told_in_its_order() {
    let told = told(&script(vec![vec![MockEvent::Fail {
        message: "the upstream broke".to_string(),
    }]]))
    .await;
    let frames = order(&told);
    assert_eq!(frames, [
        ("turn.started", true),
        ("message.appended", true),
        ("session.updated", true),
        ("turn.failed", true),
    ]);
    assert_eq!(frames.last().map(|(event, ..)| *event), Some("turn.failed"));
    assert!(told.answer.get("err").is_some(), "{}", told.answer);
}

/// A turn that asks an approval and is allowed.
#[tokio::test]
async fn an_approval_asked_and_answered_is_told_in_its_order() {
    let told = told(&Script {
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
    let frames = order(&told);
    assert_eq!(frames, [
        ("turn.started", true),
        ("message.appended", true),
        ("session.updated", true),
        ("tool_call.composing", true),
        ("tool_call.executing", true),
        ("context.measured", true),
        ("approval.requested", true),
        ("approval.resolved", true),
        ("tool_call.completed", true),
        ("assistant_text.delta", true),
        ("context.measured", true),
        ("turn.finished", true),
    ]);
    let kinds: Vec<_> = frames.iter().map(|(event, ..)| *event).collect();
    assert!(kinds.contains(&"approval.requested"), "{kinds:?}");
    assert!(kinds.contains(&"approval.resolved"), "{kinds:?}");
}

/// A turn whose request overflows the context window, compacted mid-way by the summarizer's
/// round and then answered: the compaction told, the measure taken once it is written told behind
/// it, and what it keeps of the turn's own rows neither told again nor answered twice.
#[tokio::test]
async fn a_turn_compacted_mid_way_is_told_in_its_order() {
    let told = told(&Script {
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
    })
    .await;
    assert_eq!(order(&told), [
        ("turn.started", true),
        ("message.appended", true),
        ("context.compacting", true),
        ("context.compacted", true),
        ("context.measured", true),
        ("assistant_text.delta", true),
        ("context.measured", true),
        ("turn.finished", true),
    ]);
    let said: Vec<_> = told.answer["ok"]["messages"]
        .as_array()
        .expect("the turn's messages")
        .iter()
        .filter(|message| message["role"] == "user")
        .collect();
    assert_eq!(
        said.len(),
        1,
        "the opening is answered once: {:#}",
        told.answer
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

/// What `crates/meka/tests/serve.rs`'s `a_report_riding_a_client_turn_is_announced_on_the_feed`
/// asserts of a background task's report riding a client's turn, and what its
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

/// What `crates/meka/tests/serve.rs`'s
/// `a_running_sub_agents_feed_streams_its_tool_calls_and_its_terminal` asserts of a running
/// sub-agent's feed: opened by a `turn.started` naming the parent and its `agent_spawn` call, each
/// tool call in full, closed by a terminal that names no position, and nothing of it rolled up on
/// the parent's feed. The worker is held as its call opens it, so its feed is read from before its
/// turn.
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
    let held = Arc::new(meka_runtime::tree::Held::default());
    installation
        .runtime
        .hold_children_for_test(meka_runtime::tree::ChildHolds {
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

// The router's layers.

/// Each `.route(...)` call in `source`: where it starts, the path it registers, and the
/// methods its method router names.
fn registered_routes(source: &str) -> Vec<(usize, String, Vec<&'static str>)> {
    const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];
    let mut routes = Vec::new();
    for (at, _) in source.match_indices(".route(") {
        let mut depth = 0usize;
        let mut end = source.len();
        for (offset, character) in source[at + ".route".len()..].char_indices() {
            match character {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = at + ".route".len() + offset;
                        break;
                    }
                }
                _ => {}
            }
        }
        let call = &source[at..end];
        let path = call
            .split('"')
            .nth(1)
            .expect("a route names its path first")
            .to_string();
        let methods = METHODS
            .into_iter()
            .filter(|method| {
                call.match_indices(&format!("{method}(")).any(|(found, _)| {
                    call[..found].chars().next_back().is_some_and(|before| {
                        !before.is_alphanumeric() && before != '_' && before != ':'
                    })
                })
            })
            .collect();
        routes.push((at, path, methods));
    }
    routes
}

/// Every route whose method writes is registered under the layer that runs it to completion,
/// or is named in [`HELD_ON_THE_CONNECTION`], and every route named there is one that writes. A
/// route registered after the layer, or on a router it does not wrap, runs on its connection,
/// and the next client that hangs up on it cuts it wherever it stands.
#[test]
fn every_write_route_runs_under_the_write_layer_or_is_held_by_name() {
    let source = include_str!("http.rs").replace("\r\n", "\n");
    let router = source
        .split("\nfn router(")
        .nth(1)
        .expect("the router this assertion is about")
        .split("\n}\n")
        .next()
        .expect("splitting always yields a first part");
    let layer = router
        .find("run_writes_to_completion")
        .expect("the router applies the write layer");
    let authentication = router
        .find("bearer_auth")
        .expect("the router applies authentication");
    assert!(
        layer < authentication,
        "the write layer must sit inside authentication, so a write runs with its principal"
    );

    let routes = registered_routes(router);
    assert!(
        routes.len() > 40,
        "the scan no longer finds the router's routes, so this assertion proves nothing"
    );
    let writes = |methods: &[&str]| {
        methods
            .iter()
            .any(|method| matches!(*method, "post" | "put" | "patch" | "delete"))
    };
    let mut problems = Vec::new();
    for (at, path, methods) in &routes {
        if writes(methods) && *at > layer {
            problems.push(format!(
                "{methods:?} {path} is registered outside the write layer"
            ));
        }
    }
    for (held_method, held_path) in super::HELD_ON_THE_CONNECTION {
        let method = held_method.to_ascii_lowercase();
        let named = writes(&[method.as_str()])
            && routes
                .iter()
                .any(|(_, path, methods)| path == held_path && methods.contains(&method.as_str()));
        if !named {
            problems.push(format!("{held_method} {held_path} names no write route"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

// Through the turn route and the webhooks, as the host serves them.

/// The host's state over `runtime`, its webhooks sent by `webhooks`.
fn serving(
    runtime: &Runtime,
    webhooks: crate::webhook::WebhookDispatcher,
) -> super::state::ServeState {
    let raw: meka_base::config::ServeConfig =
        toml::from_str("[[tokens]]\ntoken = \"not-a-secret\"\nscopes = [\"sessions:w\"]\n")
            .expect("a [serve] table");
    let config = crate::config::ResolvedServeConfig::resolve(Some(raw)).expect("resolves");
    super::state::ServeState {
        runtime: runtime.clone(),
        auth: crate::auth::AuthRegistry::new(config.tokens.clone()),
        config: Arc::new(config),
        idempotency: crate::idempotency::IdempotencyCache::standard(),
        writes: crate::state::Writes::default(),
        webhooks,
        leaving: tokio_util::sync::CancellationToken::new(),
        clock: meka_base::clock::Clock::system(),
        logins: super::installation::HttpLogins::default(),
        #[cfg(any(debug_assertions, feature = "mock-provider"))]
        turn_hold: None,
    }
}

/// A caller the bearer layer admitted to write sessions.
async fn writer() -> crate::scope::Scoped<crate::scope::SessionsWrite> {
    use axum::extract::FromRequestParts as _;
    let (mut parts, ()) = axum::http::Request::builder()
        .extension(crate::auth::Principal {
            token_id: "writer".to_string(),
            scopes: Arc::from(["sessions:w".to_string()]),
        })
        .body(())
        .expect("a request")
        .into_parts();
    crate::scope::Scoped::from_request_parts(&mut parts, &())
        .await
        .expect("admitted")
}

/// `POST /v1/sessions/{id}/turns` with `body`, from a caller the bearer layer admitted to write
/// sessions.
async fn submitted(
    state: &super::state::ServeState,
    id: Uuid,
    body: &Value,
) -> std::result::Result<axum::response::Response, ProblemDetail> {
    submitted_with(state, id, axum::http::HeaderMap::new(), body).await
}

/// [`submitted`], with `headers`.
async fn submitted_with(
    state: &super::state::ServeState,
    id: Uuid,
    headers: axum::http::HeaderMap,
    body: &Value,
) -> std::result::Result<axum::response::Response, ProblemDetail> {
    super::turn::submit(
        axum::extract::State(state.clone()),
        writer().await,
        axum::extract::Path(id),
        headers,
        axum::body::Bytes::from(body.to_string()),
    )
    .await
}

/// `POST /v1/sessions/{id}/inbox` with `body` and `headers`, from a caller the bearer layer
/// admitted to write sessions.
async fn enqueued_with(
    state: &super::state::ServeState,
    id: Uuid,
    headers: axum::http::HeaderMap,
    body: &Value,
) -> std::result::Result<(), ProblemDetail> {
    super::inbox::enqueue(
        axum::extract::State(state.clone()),
        writer().await,
        axum::extract::Path(id),
        headers,
        axum::body::Bytes::from(body.to_string()),
    )
    .await
    .map(drop)
}

/// A session the store records as spawned, though its parent is not in the store, as an import of
/// a sub-agent alone leaves one, is a sub-agent's: an answer at its id is refused as one, as at
/// every sub-agent's, rather than looked for among prompts it never has.
#[tokio::test]
async fn an_answer_at_a_sub_agent_whose_parent_is_not_in_the_store_is_refused_as_a_sub_agent_s() {
    let installation =
        Installation::open(Arc::new(MockProvider::from_rounds(Vec::new())), Vec::new()).await;
    let (_session, id) = installation.session(false, false).await;
    installation
        .runtime
        .store_for_test()
        .run_sql_for_test(&format!(
            "UPDATE sessions SET subagent_spec_json = '{{}}' WHERE id = '{id}'"
        ))
        .await;
    let state = serving(
        &installation.runtime,
        crate::webhook::WebhookDispatcher::new(Vec::new()),
    );
    let refused = super::responses::respond(
        axum::extract::State(state),
        writer().await,
        axum::extract::Path((id, super::frames::request_id(PromptId(Uuid::nil())))),
        axum::body::Bytes::from(serde_json::json!({"outcome": "allow"}).to_string()),
    )
    .await
    .expect_err("refused");
    assert!(
        refused.is(crate::errors::ErrorKind::SessionNotDrivable),
        "{refused:?}"
    );
    installation.shut_down().await;
}

/// The two routes that take an `Idempotency-Key` read it by one rule: a key one refuses, the other
/// refuses in the same words, whatever is wrong with it.
#[tokio::test]
async fn a_key_the_turn_route_refuses_the_inbox_refuses_alike() {
    let installation =
        Installation::open(Arc::new(MockProvider::from_rounds(Vec::new())), Vec::new()).await;
    let (_session, id) = installation.session(false, false).await;
    let state = serving(
        &installation.runtime,
        crate::webhook::WebhookDispatcher::new(Vec::new()),
    );
    let keys = [
        axum::http::HeaderValue::from_static("   "),
        axum::http::HeaderValue::from_bytes(b"caf\xc3\xa9").expect("a header value"),
        axum::http::HeaderValue::from_str(&"k".repeat(256)).expect("a header value"),
    ];
    for key in keys {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("idempotency-key", key.clone());
        let turn = submitted_with(
            &state,
            id,
            headers.clone(),
            &serde_json::json!({"message": "hi"}),
        )
        .await
        .expect_err("the turn route refuses the key");
        let inbox = enqueued_with(
            &state,
            id,
            headers,
            &serde_json::json!({"message": "hi", "class": "followup"}),
        )
        .await
        .expect_err("the inbox route refuses the key");
        assert_eq!(
            serde_json::to_value(&turn).expect("JSON"),
            serde_json::to_value(&inbox).expect("JSON"),
            "{key:?}"
        );
    }
    installation.shut_down().await;
}

/// A held JSON turn on a session that asks approvals, with nobody attending it: the call is
/// denied without asking, and the answer carries exactly one notice saying so and how to attend.
#[tokio::test]
async fn a_held_json_turn_nobody_attends_is_denied_its_call_with_one_notice() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        tool_round(vec![call(
            "tu_1",
            "write_note",
            serde_json::json!({"text": "x"}),
        )]),
        text_round("written"),
    ]));
    let installation = Installation::open(provider, tools().all).await;
    let (_session, id) = installation.session(true, false).await;
    let state = serving(
        &installation.runtime,
        crate::webhook::WebhookDispatcher::new(Vec::new()),
    );
    let response = submitted(
        &state,
        id,
        &serde_json::json!({"message": "write it", "stream": false}),
    )
    .await
    .expect("the turn's answer");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("its body");
    let answer: Value = serde_json::from_slice(&body).expect("JSON");
    let results: Vec<&Value> = answer["messages"]
        .as_array()
        .expect("its messages")
        .iter()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "tool_result" && block["tool_use_id"] == "tu_1")
        .collect();
    let [result] = results.as_slice() else {
        panic!("one result of the call: {answer:#}");
    };
    assert_eq!(result["is_error"], true, "{result}");
    assert_eq!(
        result["content"][0]["text"], "User denied tool execution.",
        "{result}"
    );
    let notice_count = answer["notices"]
        .as_array()
        .expect("its notices")
        .iter()
        .filter(|notice| {
            notice["text"].as_str().is_some_and(|text| {
                text.contains("write_note")
                    && text.contains("refused without asking")
                    && text.contains("`attend=true`")
            })
        })
        .count();
    assert_eq!(
        notice_count, 1,
        "blocking-mode deny must surface exactly one diagnostic Notice: {answer:#}"
    );
    installation.shut_down().await;
}

/// `POST /v1/sessions/{id}/responses/{request_id}` with `body`, from a caller the bearer layer
/// admitted to write sessions.
async fn responded(
    state: &super::state::ServeState,
    id: Uuid,
    request_id: String,
    body: &Value,
) -> std::result::Result<axum::http::StatusCode, ProblemDetail> {
    use axum::extract::FromRequestParts as _;
    let (mut parts, ()) = axum::http::Request::builder()
        .extension(crate::auth::Principal {
            token_id: "writer".to_string(),
            scopes: Arc::from(["sessions:w".to_string()]),
        })
        .body(())
        .expect("a request")
        .into_parts();
    let writer = crate::scope::Scoped::from_request_parts(&mut parts, &())
        .await
        .expect("admitted");
    super::responses::respond(
        axum::extract::State(state.clone()),
        writer,
        axum::extract::Path((id, request_id)),
        axum::body::Bytes::from(body.to_string()),
    )
    .await
}

/// An answer attends nothing: one that names no open prompt leaves the grace of the approval
/// nobody attends running as it was, and the approval is let go once that grace has passed since
/// the last observer that could answer it left.
#[tokio::test(start_paused = true)]
async fn an_answer_restarts_no_prompt_s_grace() {
    let provider = Arc::new(MockProvider::from_rounds(vec![
        tool_round(vec![call(
            "tu_1",
            "write_note",
            serde_json::json!({"text": "x"}),
        )]),
        text_round("written"),
    ]));
    // A store whose clock follows tokio's holds the paused clock still while it answers.
    let installation = Installation::open_in_on(
        tempfile::tempdir().expect("a temporary directory"),
        provider,
        tools().all,
        "",
        meka_base::clock::Clock::following_tokio_for_test(
            "2030-01-01T00:00:00Z".parse().expect("a time"),
        ),
    )
    .await;
    let (session, id) = installation.session(true, false).await;
    let state = serving(
        &installation.runtime,
        crate::webhook::WebhookDispatcher::new(Vec::new()),
    );
    let mut watching = session
        .attach(Observer {
            holds_no_turn: true,
            ..Observer::default()
        })
        .await
        .expect("attaches");
    let attending = session
        .attach(Observer {
            attends: Some(None),
            holds_no_turn: true,
            ..Observer::default()
        })
        .await
        .expect("attaches");
    session
        .start(NewTurn {
            held: false,
            ..turn_of("write it")
        })
        .await
        .expect("admitted");
    while let Some(published) = watching.next().await {
        if matches!(&*published.event, Event::Prompt(PromptEvent::Opened(_))) {
            break;
        }
    }
    drop(attending);
    session.status().await.expect("its leave is served");
    let left = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(20)).await;
    let refused = responded(
        &state,
        id,
        format!("req_{}", Uuid::new_v4()),
        &serde_json::json!({"outcome": "allow"}),
    )
    .await;
    assert!(
        refused.is_err_and(|problem| problem.status == 404),
        "no prompt by that id"
    );
    while let Some(published) = watching.next().await {
        if matches!(&*published.event, Event::Prompt(PromptEvent::Closed { .. })) {
            break;
        }
    }
    assert!(
        left.elapsed() <= Duration::from_secs(30),
        "let go {:?} after the last observer that could answer it left",
        left.elapsed()
    );
    installation.shut_down().await;
}

/// A hash the session holds no image for is refused at the same door as a bad upload, naming
/// the entry, before anything reaches the model.
#[tokio::test]
async fn a_turn_naming_a_hash_the_session_holds_no_image_for_is_refused() {
    use base64::Engine as _;
    let installation =
        Installation::open(Arc::new(MockProvider::from_rounds(Vec::new())), Vec::new()).await;
    let (_session, id) = installation.session(false, false).await;
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(4, 4, image::Rgba([10, 20, 30, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("encode png");
    let state = serving(
        &installation.runtime,
        crate::webhook::WebhookDispatcher::new(Vec::new()),
    );
    let Err(problem) = submitted(
        &state,
        id,
        &serde_json::json!({
            "message": "look at these",
            "images": [
                {
                    "media_type": "image/png",
                    "data": base64::engine::general_purpose::STANDARD.encode(&png),
                },
                {"hash": "0".repeat(64)},
            ],
        }),
    )
    .await
    else {
        panic!("refused");
    };
    assert_eq!(problem.status, 422);
    assert!(
        problem.detail.as_deref().is_some_and(|detail| {
            detail.contains("`images[1]` names a hash this session holds no image for")
        }),
        "{problem:?}"
    );
    installation.shut_down().await;
}

/// An image for a session whose profile the configuration lost goes past the image door, since
/// no vision setting would let the turn run, and is refused as any turn on that session is: for
/// the profile that is gone, with nothing written.
#[tokio::test]
async fn an_image_for_a_session_whose_profile_is_gone_is_refused_for_the_profile() {
    let installation = Installation::open_in(
        tempfile::tempdir().expect("a temporary directory"),
        Arc::new(MockProvider::from_rounds(Vec::new())),
        Vec::new(),
        "\n[profiles.other]\naccount = \"mock\"\nmodel = \"other-model\"\n",
    )
    .await;
    let session = installation
        .runtime
        .create(NewSession {
            level: Permission::Read,
            approvals: false,
            profile: Some("other".to_string()),
            project: None,
            directory: installation.work(),
            roots: Vec::new(),
            run_roots: Vec::new(),
            readable_roots: Vec::new(),
            answers: ClientAnswers::default(),
            write_row: WriteRow::Now,
            token_id: None,
        })
        .await
        .expect("the session is created");
    let id = session.id().expect("its row is written");
    installation
        .runtime
        .apply(meka_runtime::apply::InstallationEdit::RemoveProfile {
            name: "other".to_string(),
        })
        .await
        .expect("'other' removed");
    let state = serving(
        &installation.runtime,
        crate::webhook::WebhookDispatcher::new(Vec::new()),
    );
    let Err(problem) = submitted(
        &state,
        id,
        &serde_json::json!({
            "message": "what is this?",
            "images": [{"media_type": "image/png", "data": PNG_BASE64}],
        }),
    )
    .await
    else {
        panic!("refused");
    };
    assert_eq!(problem.status, 422);
    assert_eq!(
        problem.detail.as_deref(),
        Some(
            crate::errors::api_wording(&MekaError::ProfileNotConfigured {
                name: "other".to_string(),
                known: vec!["mock".to_string()],
            })
            .as_str()
        ),
        "{problem:?}"
    );
    let turns = installation
        .runtime
        .catalog()
        .turns(id, None, 10)
        .await
        .expect("its turns");
    assert!(turns.turns.is_empty(), "nothing written: {turns:?}");
    installation.shut_down().await;
}

/// A real 1x1 PNG, base64-encoded as a turn's upload carries it.
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

/// [`Installation::open`] on `clock`, its sessions running no script.
async fn installation_on(clock: meka_base::clock::Clock) -> Installation {
    let root = tempfile::tempdir().expect("a temporary directory");
    let config = root.path().join("config");
    std::fs::create_dir_all(&config).expect("the config directory");
    std::fs::create_dir_all(root.path().join("work")).expect("the work directory");
    std::fs::write(
        config.join("config.toml"),
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
         \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n[profiles.mock]\n\
         account = \"mock\"\nmodel = \"mock-model\"\n",
    )
    .expect("config.toml");
    let directories =
        meka_base::paths::Directories::new(Some(config), Some(root.path().join("data")));
    let opened = Runtime::open(RuntimeSetup {
        config: meka_base::config::ResolvedConfig::resolve(
            meka_base::config::CliOverrides::default(),
            &meka_base::config::Environment::default(),
            &directories,
        ),
        clock,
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
        item_error_text: None,
        item_reason_text: None,
        one_shot: false,
        mcp_without_servers: false,
        providers: Some(Arc::new(|_| {
            Arc::new(MockProvider::from_rounds(Vec::new())) as Arc<dyn meka_provider::Provider>
        })),
        tools: Vec::new(),
    })
    .await
    .expect("the runtime opens");
    Installation {
        root,
        runtime: opened.runtime,
    }
}

/// A finished task nobody has announced, on a store whose stamps of an announcement are refused
/// while `refused` holds of them (an SQL condition on `NEW.announced_at`), its webhooks sent to a
/// receiver this test reads.
struct Announcing {
    installation: Installation,
    task: meka_base::task::BackgroundTask,
    store: std::path::PathBuf,
    state: super::state::ServeState,
    deliveries: tokio::sync::mpsc::UnboundedReceiver<Value>,
    receiver: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Announcing {
    async fn new(refused: impl FnOnce(chrono::DateTime<chrono::Utc>) -> String) -> Self {
        let clock = meka_base::clock::Clock::following_tokio_for_test(
            "2030-01-01T00:00:00Z".parse().expect("a time"),
        );
        let installation = installation_on(clock.clone()).await;
        let (_session, id) = installation.session(false, false).await;
        let ended = clock.now();
        let task = meka_base::task::BackgroundTask {
            id: Uuid::new_v4().to_string(),
            session_id: id,
            tool: "shell_execute".to_string(),
            label: "cargo test".to_string(),
            status: meka_base::task::TaskStatus::Completed,
            outcome: Some("ok".to_string()),
            scratchpad_entry: None,
            started_at: ended,
            finished_at: Some(ended),
            announced_at: None,
            delivered_at: None,
            subagent_id: None,
        };
        installation
            .runtime
            .store_for_test()
            .background_store()
            .start_background_task(&task)
            .await
            .expect("recorded");
        let store = installation.root.path().join("data").join("meka.db");
        rusqlite::Connection::open(&store)
            .expect("a second connection")
            .execute_batch(&format!(
                "CREATE TRIGGER injected_failure BEFORE UPDATE ON background_tasks WHEN \
                 NEW.announced_at IS NOT NULL AND {} BEGIN SELECT RAISE(FAIL, 'injected store \
                 failure'); END;",
                refused(ended)
            ))
            .expect("install the trigger");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port");
        let address = listener.local_addr().expect("its address");
        let (delivered, deliveries) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let receiver = tokio::spawn(async move {
            let route = axum::routing::post(move |body: axum::body::Bytes| async move {
                delivered
                    .send(serde_json::from_slice(&body).expect("a JSON delivery"))
                    .expect("the test reads it");
            });
            axum::serve(listener, axum::Router::new().route("/", route)).await
        });
        let state = serving(
            &installation.runtime,
            crate::webhook::WebhookDispatcher::new(vec![crate::config::ResolvedWebhook {
                position: 1,
                url: format!("http://{address}/"),
                secret: None,
                secret_file: None,
                events: vec!["task.finished".to_string()],
                timeout: Duration::from_secs(3600),
                max_retries: 0,
            }]),
        );
        Self {
            installation,
            task,
            store,
            state,
            deliveries,
            receiver,
        }
    }

    /// Deliver what the process tells, until past the last of the claim's delays: each claim runs
    /// to its end before the paused clock moves on, so by then every claim has been made.
    async fn deliver_past_every_claim(&self) -> tokio::task::JoinHandle<()> {
        let delivering = super::webhook::spawn(&self.state);
        tokio::time::sleep(
            crate::webhook::ANNOUNCE_RETRY_DELAYS
                .iter()
                .sum::<Duration>()
                + Duration::from_millis(1),
        )
        .await;
        delivering
    }

    fn announced_at(&self) -> Option<String> {
        rusqlite::Connection::open(&self.store)
            .expect("read back")
            .query_row(
                "SELECT announced_at FROM background_tasks WHERE id = ?1",
                [&self.task.id],
                |row| row.get(0),
            )
            .expect("the row")
    }

    /// The next delivery. The delivery crosses a socket, whose wait a paused clock would skip past
    /// to the next timer, so the clock runs from here; the bound only ends a run in which nothing
    /// more is sent.
    async fn next_delivery(&mut self) -> Value {
        tokio::time::resume();
        tokio::time::timeout(Duration::from_secs(30), self.deliveries.recv())
            .await
            .ok()
            .flatten()
            .expect("a webhook is sent")
    }

    async fn shut_down(self) {
        self.receiver.abort();
        self.installation.shut_down().await;
    }
}

/// A task's end whose claim fails once, as a store busy with another process's write fails it,
/// is claimed again and its `task.finished` webhook sent: the claim is all that announces it, so
/// giving up on its first failure would cost the webhook for good.
#[tokio::test(start_paused = true)]
async fn a_task_s_end_is_announced_past_a_claim_that_fails_once() {
    // The paused clock stands still while the first claim is made and moves only to the next
    // delay, so a stamp before half that delay is the first claim's alone.
    let mut announcing = Announcing::new(|ended| {
        let before_the_retry = ended
            + chrono::Duration::from_std(crate::webhook::ANNOUNCE_RETRY_DELAYS[1] / 2)
                .expect("a duration");
        format!(
            "julianday(NEW.announced_at) < julianday('{}')",
            before_the_retry.to_rfc3339()
        )
    })
    .await;
    let _delivering = announcing.deliver_past_every_claim().await;
    assert!(
        announcing.announced_at().is_some(),
        "announced on the retry"
    );
    let delivery = announcing.next_delivery().await;
    assert_eq!(delivery["event"], "task.finished", "{delivery}");
    assert_eq!(
        delivery["task_id"],
        announcing.task.id.as_str(),
        "{delivery}"
    );
    announcing.shut_down().await;
}

/// A task's end whose claim fails every time is not announced: no `task.finished` is sent for
/// it, whatever the delays, since a claim nobody won could be another process's to make.
#[tokio::test(start_paused = true)]
async fn a_task_s_end_whose_claim_fails_every_time_sends_nothing() {
    let mut announcing = Announcing::new(|_| "1".to_string()).await;
    let _delivering = announcing.deliver_past_every_claim().await;
    assert!(announcing.announced_at().is_none(), "no claim was made");
    // Sent after every claim has failed, through the same endpoint: whatever the claims sent
    // reaches the receiver ahead of it.
    announcing.state.webhooks.send(
        crate::webhook::WebhookEvent::TaskFinished,
        serde_json::json!({ "task_id": "sentinel" }),
    );
    let delivery = announcing.next_delivery().await;
    assert_eq!(
        delivery["task_id"], "sentinel",
        "a claim that failed every time sent its task's webhook: {delivery}"
    );
    announcing.shut_down().await;
}
