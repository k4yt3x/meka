//! The run's translation of a turn's events, and its answer to Ctrl+C and a signal, driven in
//! process: a one-shot's runtime over a temporary installation, a script for its session, and the
//! interruptions handed in. Every test paces itself on an event: the provider was sent a request,
//! a run of the background tool was reached or stopped, or the run said a line.

use std::{sync::Arc, time::Duration};

use meka_agent::testing::{call, tool_round};
use meka_base::{
    error::Result,
    turn::{CancelReason, TurnRecord},
};
use meka_provider::mock::{MockEvent, MockProvider, MockStopReason, text_round};
use meka_runtime::event::{MessageRef, PartRef, Recorded, RowPosition};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;

// The translation.

fn part() -> PartRef {
    PartRef {
        turn_id: None,
        message: MessageRef(1),
        index: 0,
    }
}

fn text(words: &str) -> Event {
    Event::Part(PartEvent::Delta {
        part: part(),
        delta: PartDelta::Text(words.to_string()),
    })
}

fn completed(block: ContentBlock) -> Event {
    Event::Part(PartEvent::Completed {
        part: part(),
        block: Box::new(block),
        live: None,
    })
}

fn tool_call(id: &str, name: &str) -> Event {
    completed(ContentBlock::ToolUse {
        id: id.to_string(),
        name: name.to_string(),
        input: serde_json::json!({}),
        unparsed: None,
        provider_fields: None,
    })
}

fn row(row: Row) -> Event {
    Event::Recorded(Recorded {
        position: RowPosition(1),
        turn_id: None,
        written_in: None,
        at: chrono::Utc::now(),
        row,
        preview: None,
    })
}

/// A nudge's row, a user-role message the turn appended.
fn nudged() -> Event {
    row(Row::Message {
        body: Arc::new(meka_base::conversation::Message {
            role: Role::User,
            content: vec![ContentBlock::Nudge {
                kind: meka_base::conversation::NudgeKind::Checklist,
                text: "[Checklist: items are still open, so this turn is not over.]".to_string(),
            }],
            provider_fields: None,
        }),
        reply: None,
    })
}

fn told(events: Vec<Event>) -> Told {
    let mut told = Told::new(true, false, "work".to_string());
    for event in &events {
        told.take(event);
    }
    told
}

fn ended(usage: TurnUsage) -> TurnClosing {
    TurnClosing {
        turn_id: uuid::Uuid::nil(),
        ended_at: chrono::Utc::now(),
        ending: meka_base::turn::TurnEnding::succeeded(StopReason::EndTurn, usage),
        tree_usage: usage,
        refusal_text: None,
        prompt_withdrawn: false,
        source: meka_base::turn::TurnSource::Client,
        position: RowPosition(1),
        failure: None,
    }
}

/// The answer is the block after the last tool call, whole, and nothing before it.
#[test]
fn the_answer_is_the_last_text_block() {
    let told = told(vec![
        text("Let me "),
        text("check."),
        tool_call("t1", "schedule_list"),
        text("Nothing "),
        text("is due."),
    ]);
    assert_eq!(told.answer.last_block(), "Nothing is due.");
}

/// A turn that ends on a tool call keeps the block before it, so an answer is never lost to a
/// call that said nothing after itself.
#[test]
fn a_turn_ending_on_a_call_keeps_the_block_before_it() {
    let ending_on_a_call = told(vec![text("Done."), tool_call("t1", "schedule_list")]);
    assert_eq!(ending_on_a_call.answer.last_block(), "Done.");
    let only_a_call = told(vec![tool_call("t1", "schedule_list")]);
    assert_eq!(only_a_call.answer.last_block(), "");
}

/// A nudge ends a block as a call does: what the model writes after it is the answer.
#[test]
fn a_nudge_starts_a_new_block() {
    let told = told(vec![text("Planned."), nudged(), text("Finished.")]);
    assert_eq!(told.answer.last_block(), "Finished.");
}

/// The reply a nudge answered and the reply after it are two paragraphs of the report, as the
/// text on either side of a tool call is; glued, "I have planned it.Done." reads as one
/// sentence the model never wrote.
#[test]
fn a_nudge_starts_a_paragraph_in_the_report() {
    let report = told(vec![text("I have planned it."), nudged(), text("Done.")]).report(
        None,
        &ended(TurnUsage::default()),
        Some(StopReason::EndTurn),
    );
    assert_eq!(report.text, "I have planned it.\n\nDone.");
}

/// The report gathers everything a turn's events say: the text in paragraphs per round, each
/// tool call with the error flag its result set, the usage the turn's end says it spent, the
/// notices in order and the compactions with their facts.
#[test]
fn a_report_gathers_the_turns_calls_usage_and_notices() {
    let notice = Event::Notice(meka_runtime::event::Notice {
        level: NoticeLevel::Warn,
        text: "a warning".to_string(),
        kind: NoticeKind::Advisory,
    });
    let compacted = row(Row::Compaction {
        record: meka_base::conversation::CompactionRecord {
            trigger: meka_base::conversation::CompactionTrigger::Requested,
            source: meka_base::conversation::CompactionSource::Checkpoint,
            memories_written: vec!["notes".to_string()],
            kept_recent: true,
            person_keeps_recent: None,
            written_summary: String::new(),
            checkpoint: Vec::new(),
            summarizer: Vec::new(),
        },
        generation: 1,
    });
    let usage = TurnUsage {
        input_tokens: 15,
        output_tokens: 7,
        cache_creation_input_tokens: 2,
        cache_read_input_tokens: 4,
    };
    let report = told(vec![
        text("Looking."),
        tool_call("tu_1", "file_read"),
        completed(ContentBlock::ToolResult {
            tool_use_id: "tu_1".to_string(),
            content: Vec::new(),
            is_error: true,
            display: None,
        }),
        notice,
        compacted,
        text("Missing."),
    ])
    .report(None, &ended(usage), Some(StopReason::EndTurn));
    assert_eq!(report.text, "Looking.\n\nMissing.");
    assert_eq!(report.tool_calls.len(), 1);
    assert_eq!(report.tool_calls[0].name, "file_read");
    assert!(
        report.tool_calls[0].is_error,
        "the result's flag reaches the call"
    );
    assert_eq!(
        (report.usage.input_tokens, report.usage.output_tokens),
        (15, 7)
    );
    assert_eq!(
        (
            report.usage.cache_creation_input_tokens,
            report.usage.cache_read_input_tokens
        ),
        (2, 4)
    );
    assert_eq!(report.notices.len(), 1);
    assert_eq!(report.notices[0].text, "a warning");
    assert_eq!(report.compactions.len(), 1);
    assert_eq!(report.compactions[0].trigger, "requested");
    assert_eq!(report.compactions[0].memories_written, vec!["notes"]);
}

/// A report for a turn that never got a session leaves `session_id` out rather than sending
/// `null`, which is the rule every other wire shape follows and what the docs promise.
#[test]
fn a_report_without_a_session_omits_the_key() {
    let closing = ended(TurnUsage::default());
    let report = told(Vec::new()).report(None, &closing, None);
    let value = serde_json::to_value(&report).expect("serializable");
    assert!(
        value.get("session_id").is_none(),
        "a missing session is an absent key, not `null`: {value}"
    );

    let id = uuid::Uuid::nil();
    let report = told(Vec::new()).report(Some(id), &closing, None);
    let value = serde_json::to_value(&report).expect("serializable");
    assert_eq!(value["session_id"], id.to_string());
}

/// A tool whose call goes to the background, whose run says it was reached and runs until it is
/// stopped, saying so; or, when it does not `obey`, runs on past its stop. One that `asks` asks to
/// be approved instead, at once or once it is `told` to, and ends with the answer.
struct Build {
    reached: Notify,
    stopped: Notify,
    told: Notify,
    obeys: bool,
    asks: Asks,
}

/// When a [`Build`] asks to be approved.
#[derive(Clone, Copy, PartialEq)]
enum Asks {
    Never,
    AtOnce,
    OnceTold,
}

#[async_trait::async_trait]
impl meka_tools::Tool for Build {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "build".to_string(),
            description: "Build.".to_string(),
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
        self.reached.notify_one();
        if self.asks != Asks::Never {
            if self.asks == Asks::OnceTold {
                self.told.notified().await;
            }
            let asked = meka_base::ports::PermissionRequest {
                tool_name: "build".to_string(),
                primary_param: None,
                input: serde_json::json!({}),
                cancellation: context.cancellation.clone(),
                tool_call: None,
            };
            context.asks.approve(asked).await;
        } else if self.obeys {
            context.cancellation.cancelled().await;
            self.stopped.notify_one();
        } else {
            std::future::pending::<()>().await;
        }
        Err(MekaError::Interrupted)
    }
}

/// A one-shot's runtime over a temporary installation whose session runs `rounds`, with `build`.
struct Fixture {
    root: tempfile::TempDir,
    directories: meka_base::paths::Directories,
    /// The runtime, until the run takes it.
    opened: Option<Opened>,
    asked: Asked,
    provider: Arc<MockProvider>,
    build: Arc<Build>,
}

impl Fixture {
    async fn new(rounds: Vec<Vec<MockEvent>>, obeys: bool) -> Self {
        Self::with(rounds, obeys, Asks::Never).await
    }

    async fn with(rounds: Vec<Vec<MockEvent>>, obeys: bool, asks: Asks) -> Self {
        Self::built(rounds, obeys, asks, None).await
    }

    /// A fixture for `meka session compact`, its runtime opened as that command opens one, over a
    /// `config.toml` that also says `extra`.
    async fn compacting(rounds: Vec<Vec<MockEvent>>, extra: &str) -> Self {
        Self::built(rounds, true, Asks::Never, Some(extra)).await
    }

    async fn built(
        rounds: Vec<Vec<MockEvent>>,
        obeys: bool,
        asks: Asks,
        compacting: Option<&str>,
    ) -> Self {
        let root = tempfile::tempdir().expect("a temporary directory");
        let config = root.path().join("config");
        std::fs::create_dir_all(&config).expect("the config directory");
        std::fs::write(
            config.join("config.toml"),
            format!(
                "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                 \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                 [profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n\n[permissions]\n\
                 default = \"read\"\nenabled = [\"read\"]\n\n[background]\nenabled = true\n{}",
                compacting.unwrap_or_default()
            ),
        )
        .expect("config.toml");
        let directories =
            meka_base::paths::Directories::new(Some(config), Some(root.path().join("data")));
        let config = ResolvedConfig::resolve(
            meka_base::config::CliOverrides::default(),
            &meka_base::config::Environment::default(),
            &directories,
        );
        let provider = Arc::new(MockProvider::from_rounds(rounds));
        let build = Arc::new(Build {
            reached: Notify::new(),
            stopped: Notify::new(),
            told: Notify::new(),
            obeys,
            asks,
        });
        let (mut setup, asked) = match compacting {
            Some(_) => compaction_setup(config),
            None => setup(config),
        };
        setup.clock = clock();
        setup.providers = Some({
            let provider = Arc::clone(&provider);
            Arc::new(move |_| Arc::clone(&provider) as Arc<dyn meka_provider::Provider>)
        });
        setup.tools = vec![Arc::new(meka_tools::DetachableForTest(
            Arc::clone(&build) as Arc<dyn meka_tools::Tool>
        ))];
        let opened = Runtime::open(setup).await.expect("the runtime opens");
        Self {
            root,
            directories,
            opened: Some(opened),
            asked,
            provider,
            build,
        }
    }

    /// The run, to its end, on `words`, interrupted by what is sent on the sender handed back.
    fn run(
        &mut self,
        words: &str,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<Interruption>,
        impl Future<Output = anyhow::Result<()>> + use<>,
    ) {
        let (sender, interruptions) = Interruptions::for_test();
        let opening = ContentBlock::Text {
            text: words.to_string(),
            provider_fields: None,
        };
        let opened = self.opened.take().expect("one run a fixture");
        (
            sender,
            run(opened, self.asked.clone(), opening, interruptions),
        )
    }

    /// `meka session compact` of `session`, to its end, interrupted by what is sent on the sender
    /// handed back.
    fn compact(
        &mut self,
        session: Uuid,
        instructions: Option<&str>,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<Interruption>,
        impl Future<Output = anyhow::Result<()>> + use<>,
    ) {
        let (sender, interruptions) = Interruptions::for_test();
        let opened = self.opened.take().expect("one run a fixture");
        let asked = self.asked.clone();
        let instructions = instructions.map(str::to_string);
        (sender, async move {
            compact(
                opened,
                asked,
                &session.to_string(),
                instructions,
                interruptions,
            )
            .await
        })
    }

    /// A session in the store whose row says `approvals` and `answers`, with one exchange to
    /// compact, and let go: what `meka session compact` finds.
    async fn stored_exchange(&self, approvals: bool, answers: ClientAnswers) -> Uuid {
        let runtime = &self.opened.as_ref().expect("not run yet").runtime;
        let stored = within(runtime.create(NewSession {
            level: Permission::Read,
            approvals,
            profile: None,
            project: None,
            directory: self.root.path().to_path_buf(),
            roots: Vec::new(),
            run_roots: Vec::new(),
            readable_roots: Vec::new(),
            answers,
            write_row: WriteRow::Now,
            token_id: None,
        }))
        .await
        .expect("created");
        let id = stored.id().expect("its row");
        within(stored.release(Undelivered::Stay))
            .await
            .expect("released");
        let store = runtime.store_for_test();
        for message in [
            meka_base::conversation::Message::user("hello"),
            meka_base::conversation::Message::assistant_text("hi"),
        ] {
            store
                .save_event_marking_inbox(
                    id,
                    &meka_base::conversation::Event::Append(message),
                    &[],
                    None,
                )
                .await
                .expect("an exchange");
        }
        id
    }

    /// The store as the run left it, opened again.
    async fn store(&self) -> meka_store::Store {
        let path = meka_runtime::assembly::store_path(&self.directories).expect("its path");
        meka_store::Store::open(&path, &meka_store::migrations::Context::default(), clock())
            .await
            .expect("the store opens again")
    }

    /// The one turn of the one session, and its one task's row when it has one.
    async fn only_turn(&self) -> (TurnRecord, Option<meka_base::task::BackgroundTask>) {
        let store = self.store().await;
        let session = store
            .last_session_id(None)
            .await
            .expect("the sessions read")
            .expect("a session");
        let turns = store
            .turn_store()
            .load_turns_for_test(session)
            .await
            .expect("the turns read");
        let [turn] = turns.as_slice() else {
            panic!("one turn: {turns:?}");
        };
        let tasks = store
            .background_store()
            .list_background_tasks(session)
            .await
            .expect("the tasks read");
        (turn.clone(), tasks.first().cloned())
    }
}

fn clock() -> meka_base::clock::Clock {
    meka_base::clock::Clock::following_tokio_for_test(
        "2030-01-01T00:00:00Z".parse().expect("a time"),
    )
}

/// `future`, which must end: under a paused clock the bound is reached only when nothing else can
/// run, which is a deadlock.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3600), future)
        .await
        .expect("the run does not wait forever")
}

/// Until the run has said `line`, woken by each line it says; a line that never comes fails at
/// the bound of [`within`].
async fn said(logged: &Logged, line: &str) {
    within(async {
        loop {
            let mut written = std::pin::pin!(logged.1.notified());
            written.as_mut().enable();
            if logged.text().contains(line) {
                return;
            }
            written.await;
        }
    })
    .await;
}

/// Capture what `tracing` logs on this thread, at `info` and up, until the guard is dropped.
fn logged() -> (Logged, tracing::subscriber::DefaultGuard) {
    let logged = Logged::default();
    let writer = logged.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .finish();
    (logged, tracing::subscriber::set_default(subscriber))
}

/// Whether the run left as an interrupted one, which `main` exits 130 for.
fn interrupted(result: &anyhow::Result<()>) -> bool {
    result.as_ref().is_err_and(|error| {
        matches!(
            error.downcast_ref::<MekaError>(),
            Some(MekaError::Interrupted)
        )
    })
}

/// A reply that streams some words and holds until it is stopped.
fn held_reply(gate: &CancellationToken) -> Vec<MockEvent> {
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

/// A reply a stop does not cut short: the turn is still unwinding long after it.
fn unwinding() -> Vec<MockEvent> {
    vec![
        MockEvent::Text {
            text: "partial".to_string(),
        },
        MockEvent::Stall { ms: 86_400_000 },
        MockEvent::MessageEnd {
            stop_reason: MockStopReason::EndTurn,
        },
    ]
}

/// A turn whose first round sends `build` to the background, and whose second is `then`.
fn building_then(then: Vec<MockEvent>) -> Vec<Vec<MockEvent>> {
    vec![
        tool_round(vec![call(
            "c1",
            "build",
            serde_json::json!({"background": true}),
        )]),
        then,
    ]
}

/// The first press with a turn running stops it, as the person's stop: the run says it was
/// interrupted, prints what was written, and leaves as an interrupted run.
#[tokio::test(start_paused = true)]
async fn the_first_press_stops_the_turn_it_finds() {
    let (logged, _guard) = logged();
    let gate = CancellationToken::new();
    let mut fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let (press, running) = fixture.run("go");
    let provider = Arc::clone(&fixture.provider);
    let (left, ()) = within(async {
        tokio::join!(running, async {
            provider.streams_reach(1).await;
            press.send(Interruption::Press).expect("the run listens");
        })
    })
    .await;
    assert!(interrupted(&left), "{left:?}");
    assert!(
        logged.text().contains("WARN meka::oneshot: interrupted"),
        "{}",
        logged.text()
    );
    let (turn, _) = fixture.only_turn().await;
    assert_eq!(
        (turn.status, turn.reason),
        (Some(TurnStatus::Canceled), Some(CancelReason::Client))
    );
}

/// A first press with no turn running stops nothing itself: here it ends the wait at exit, and
/// the task is stopped by the release, recorded interrupted. It is the ladder's first rung all the
/// same: two more, during the release, leave at once, past a run that ignores its stop.
#[tokio::test(start_paused = true)]
async fn a_first_press_with_no_turn_running_stops_nothing_and_climbs_the_ladder() {
    let (logged, _guard) = logged();
    let mut fixture = Fixture::new(building_then(text_round("started")), false).await;
    let (press, running) = fixture.run("go");
    let (left, ()) = within(async {
        tokio::join!(running, async {
            said(&logged, "waiting for 1 background task(s)").await;
            press.send(Interruption::Press).expect("the run listens");
            said(&logged, "WARN meka::oneshot: stopping 1 background task").await;
            press.send(Interruption::Press).expect("the run listens");
            press.send(Interruption::Press).expect("the run listens");
        })
    })
    .await;
    assert!(interrupted(&left), "{left:?}");
    let text = logged.text();
    assert!(
        text.contains("WARN meka::oneshot: interrupted"),
        "the third press left: {text}"
    );
    assert!(!text.contains("did not stop in time"), "{text}");
    let (_, task) = fixture.only_turn().await;
    assert_eq!(
        task.map(|task| task.status),
        Some(meka_base::task::TaskStatus::Interrupted),
        "{text}"
    );
}

/// The second press while the turn unwinds stops every background task and says how many; the
/// third leaves at once, with nothing left to unwind and the turn still running.
#[tokio::test(start_paused = true)]
async fn the_second_press_stops_the_tasks_and_the_third_leaves() {
    let (logged, _guard) = logged();
    let mut fixture = Fixture::new(building_then(unwinding()), true).await;
    let (press, running) = fixture.run("go");
    let (provider, build) = (Arc::clone(&fixture.provider), Arc::clone(&fixture.build));
    let mut pressed = None;
    let (left, ()) = within(async {
        tokio::join!(running, async {
            build.reached.notified().await;
            provider.streams_reach(2).await;
            press.send(Interruption::Press).expect("the run listens");
            press.send(Interruption::Press).expect("the run listens");
            build.stopped.notified().await;
            said(&logged, "WARN meka::oneshot: stopping 1 background task").await;
            assert!(!logged.text().contains("interrupted"), "{}", logged.text());
            pressed = Some(Instant::now());
            press.send(Interruption::Press).expect("the run listens");
        })
    })
    .await;
    assert_eq!(
        pressed.map(|pressed| pressed.elapsed()),
        Some(Duration::ZERO)
    );
    assert!(interrupted(&left), "{left:?}");
    let text = logged.text();
    assert!(text.contains("WARN meka::oneshot: interrupted"), "{text}");
    assert!(!text.contains("did not unwind"), "{text}");
}

/// A press while the run waits for its background work ends the wait, says so, and stops the work
/// as the run leaves; the run leaves as an interrupted one, the task recorded interrupted.
#[tokio::test(start_paused = true)]
async fn a_press_during_the_wait_at_exit_ends_it() {
    let (logged, _guard) = logged();
    let mut fixture = Fixture::new(building_then(text_round("started")), true).await;
    let (press, running) = fixture.run("go");
    let (left, ()) = within(async {
        tokio::join!(running, async {
            said(&logged, "waiting for 1 background task(s)").await;
            press.send(Interruption::Press).expect("the run listens");
        })
    })
    .await;
    assert!(interrupted(&left), "{left:?}");
    let text = logged.text();
    let wait_ended = text
        .find("WARN meka::oneshot: stopped waiting for background tasks")
        .expect("said");
    let stopping = text
        .find("WARN meka::oneshot: stopping 1 background task")
        .expect("said");
    assert!(wait_ended < stopping, "{text}");
    let (turn, task) = fixture.only_turn().await;
    assert_eq!(turn.status, Some(TurnStatus::Succeeded));
    assert_eq!(
        task.map(|task| task.status),
        Some(meka_base::task::TaskStatus::Interrupted)
    );
}

/// A run whose turn was interrupted does not wait for its background work: it stops it at once
/// and leaves as an interrupted run.
#[tokio::test(start_paused = true)]
async fn an_interrupted_run_stops_its_background_work_without_waiting() {
    let (logged, _guard) = logged();
    let gate = CancellationToken::new();
    let mut fixture = Fixture::new(building_then(held_reply(&gate)), true).await;
    let (press, running) = fixture.run("go");
    let (provider, build) = (Arc::clone(&fixture.provider), Arc::clone(&fixture.build));
    let (left, ()) = within(async {
        tokio::join!(running, async {
            build.reached.notified().await;
            provider.streams_reach(2).await;
            press.send(Interruption::Press).expect("the run listens");
        })
    })
    .await;
    assert!(interrupted(&left), "{left:?}");
    let text = logged.text();
    assert!(!text.contains("waiting for"), "{text}");
    assert!(
        text.contains("WARN meka::oneshot: stopping 1 background task"),
        "{text}"
    );
}

/// A resumed session's prompts are this run's to answer, whatever its row says: on a row whose
/// client answers when it returns, the approval a detached run asks is refused at once, and the
/// run ends.
#[tokio::test(start_paused = true)]
async fn a_resumed_session_s_prompts_are_this_run_s_whatever_its_row_says() {
    let (logged, _guard) = logged();
    let rounds = building_then(text_round("started"));
    let mut fixture = Fixture::with(rounds, true, Asks::AtOnce).await;
    let runtime = &fixture.opened.as_ref().expect("not run yet").runtime;
    let stored = within(runtime.create(NewSession {
        level: Permission::Read,
        approvals: false,
        profile: None,
        project: None,
        directory: fixture.root.path().to_path_buf(),
        roots: Vec::new(),
        run_roots: Vec::new(),
        readable_roots: Vec::new(),
        answers: ClientAnswers {
            approvals: true,
            elicitations: false,
            on_return: true,
            shows_reasoning: false,
        },
        write_row: WriteRow::Now,
        token_id: None,
    }))
    .await
    .expect("created");
    let id = stored.id().expect("its row");
    within(stored.release(Undelivered::Stay))
        .await
        .expect("released");
    fixture.asked.resume = Some(SessionResume::Id(id.to_string()));
    let (_press, running) = fixture.run("go");
    let left = within(running).await;
    assert!(left.is_ok(), "{left:?}");
    assert!(
        logged.text().contains("'build' was refused without asking"),
        "{}",
        logged.text()
    );
}

/// A hangup or a termination stops the turn as the server's, and the run leaves as an interrupted
/// one.
#[tokio::test(start_paused = true)]
async fn a_signal_stops_the_turn_as_the_server_s() {
    let (logged, _guard) = logged();
    let gate = CancellationToken::new();
    let mut fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let (signal, running) = fixture.run("go");
    let provider = Arc::clone(&fixture.provider);
    let (left, ()) = within(async {
        tokio::join!(running, async {
            provider.streams_reach(1).await;
            signal.send(Interruption::Signal).expect("the run listens");
        })
    })
    .await;
    assert!(interrupted(&left), "{left:?}");
    assert!(
        logged.text().contains("WARN meka::oneshot: interrupted"),
        "{}",
        logged.text()
    );
    let (turn, _) = fixture.only_turn().await;
    assert_eq!(
        (turn.status, turn.reason),
        (
            Some(TurnStatus::Canceled),
            Some(CancelReason::ServerShutdown)
        )
    );
}

/// A run told to leave by a signal leaves at the signal's bound, saying so, when its way out does
/// not end before it: here a turn that does not heed its stop.
#[tokio::test(start_paused = true)]
async fn a_signal_bounds_the_way_out() {
    let (logged, _guard) = logged();
    let mut fixture = Fixture::new(vec![unwinding()], true).await;
    let (signal, running) = fixture.run("go");
    let provider = Arc::clone(&fixture.provider);
    let mut signaled = None;
    let (left, ()) = within(async {
        tokio::join!(running, async {
            provider.streams_reach(1).await;
            signaled = Some(Instant::now());
            signal.send(Interruption::Signal).expect("the run listens");
        })
    })
    .await;
    assert_eq!(
        signaled.map(|signaled| signaled.elapsed().as_secs()),
        Some(SIGNALED_EXIT_BOUND.as_secs())
    );
    assert!(interrupted(&left), "{left:?}");
    assert!(
        logged.text().contains("of the signal; exiting"),
        "{}",
        logged.text()
    );
}

/// The session a run holds, once its turn has streamed: the handle the run's runtime holds it by.
async fn held_session(fixture: &Fixture, runtime: &Runtime) -> SessionHandle {
    let id = fixture
        .store()
        .await
        .last_session_id(None)
        .await
        .expect("the sessions read")
        .expect("a session");
    runtime.lookup(id).expect("resident").0
}

/// A signal bounds the way out whatever holds it, a session stuck in a call included: the run
/// leaves at the bound rather than waiting on the session's answer to the stop.
#[tokio::test(start_paused = true)]
async fn a_signal_bounds_the_way_out_of_a_session_stuck_in_a_call() {
    let gate = CancellationToken::new();
    let mut fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let runtime = fixture
        .opened
        .as_ref()
        .expect("not run yet")
        .runtime
        .clone();
    let (signal, running) = fixture.run("go");
    let mut running = std::pin::pin!(running);
    tokio::select! {
        left = &mut running => panic!("the run ended before its turn streamed: {left:?}"),
        () = fixture.provider.streams_reach(1) => {}
    }
    let go_on = held_session(&fixture, &runtime).await.stall_for_test();
    let signaled = Instant::now();
    signal.send(Interruption::Signal).expect("the run listens");
    let left = within(running).await;
    drop(go_on);
    assert_eq!(signaled.elapsed(), SIGNALED_EXIT_BOUND);
    assert!(interrupted(&left), "{left:?}");
}

/// The ladder's third press leaves whatever holds the session, a session stuck in a call
/// included: no press waits on the session's answer to the one before it.
#[tokio::test(start_paused = true)]
async fn the_third_press_leaves_a_session_stuck_in_a_call() {
    let gate = CancellationToken::new();
    let mut fixture = Fixture::new(vec![held_reply(&gate)], true).await;
    let runtime = fixture
        .opened
        .as_ref()
        .expect("not run yet")
        .runtime
        .clone();
    let (press, running) = fixture.run("go");
    let mut running = std::pin::pin!(running);
    tokio::select! {
        left = &mut running => panic!("the run ended before its turn streamed: {left:?}"),
        () = fixture.provider.streams_reach(1) => {}
    }
    let go_on = held_session(&fixture, &runtime).await.stall_for_test();
    let pressed = Instant::now();
    for _ in 0..3 {
        press.send(Interruption::Press).expect("the run listens");
    }
    let left = within(running).await;
    drop(go_on);
    assert_eq!(pressed.elapsed(), Duration::ZERO);
    assert!(interrupted(&left), "{left:?}");
}

/// The press that leaves waits for nothing: what the second press stopped was recorded as it was
/// stopped and dies with the process, so the run leaves at once, background work the stop has not
/// reached yet included, here behind a session stuck in a call.
#[tokio::test(start_paused = true)]
async fn the_press_that_leaves_waits_for_no_background_task() {
    let (logged, _guard) = logged();
    let gate = CancellationToken::new();
    let mut fixture = Fixture::new(building_then(held_reply(&gate)), true).await;
    let runtime = fixture
        .opened
        .as_ref()
        .expect("not run yet")
        .runtime
        .clone();
    let (press, running) = fixture.run("go");
    let (provider, build) = (Arc::clone(&fixture.provider), Arc::clone(&fixture.build));
    let mut running = std::pin::pin!(running);
    tokio::select! {
        left = &mut running => panic!("the run ended before its turn streamed: {left:?}"),
        () = async {
            build.reached.notified().await;
            provider.streams_reach(2).await;
        } => {}
    }
    let go_on = held_session(&fixture, &runtime).await.stall_for_test();
    let pressed = Instant::now();
    for _ in 0..3 {
        press.send(Interruption::Press).expect("the run listens");
    }
    let left = within(running).await;
    drop(go_on);
    assert_eq!(pressed.elapsed(), Duration::ZERO, "{}", logged.text());
    assert!(interrupted(&left), "{left:?}");
}

/// A gap in what the session tells fails the run with its own sentence, and nothing of the turn is
/// printed as its answer.
#[test]
fn a_gap_in_the_turn_s_events_fails_the_run() {
    assert!(told(vec![text("whole")]).lost().is_ok());
    let error = told(vec![text("part"), Event::Gap {
        missed: Some(3),
        behind: true,
    }])
    .lost()
    .expect_err("refused");
    assert_eq!(
        error.to_string(),
        "the run fell behind its turn's events and lost part of its answer"
    );
}

/// What `tracing` logs on this thread, at `info` and up, for a test that reads what the run said,
/// and what wakes one that waits for a line.
#[derive(Clone, Default)]
struct Logged(Arc<std::sync::Mutex<Vec<u8>>>, Arc<Notify>);

impl std::io::Write for Logged {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        meka_base::sync::lock(&self.0).extend_from_slice(bytes);
        self.1.notify_waiters();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logged {
    fn text(&self) -> String {
        String::from_utf8_lossy(&meka_base::sync::lock(&self.0)).into_owned()
    }
}

/// A round of more deltas than an observer's buffer holds, published whole before the run reads
/// one of them, reaches the run whole: it is never behind, so it never fails for a part of its
/// answer lost.
#[tokio::test(start_paused = true)]
async fn a_round_longer_than_an_observer_s_buffer_reaches_the_run_whole() {
    let mut round: Vec<MockEvent> = (0..300)
        .map(|_| MockEvent::Text {
            text: ".".to_string(),
        })
        .collect();
    round.push(MockEvent::MessageEnd {
        stop_reason: MockStopReason::EndTurn,
    });
    let mut fixture = Fixture::new(vec![round], true).await;
    let (_press, running) = fixture.run("go");
    let mut running = std::pin::pin!(running);
    let provider = Arc::clone(&fixture.provider);
    tokio::select! {
        left = &mut running => panic!("the run ended before its turn streamed: {left:?}"),
        () = provider.streams_reach(1) => {}
    }
    // The run is not polled, so it reads nothing, until the session has published the round: under
    // a paused clock a sleep ends only once nothing else can run.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let left = within(running).await;
    assert!(left.is_ok(), "{left:?}");
}

/// What the session tells once the turn has ended, a plain run still says: an approval a detached
/// run asks for during the wait at exit is refused, and the run says so.
#[tokio::test(start_paused = true)]
async fn a_plain_run_says_what_the_session_tells_after_its_turn() {
    let (logged, _guard) = logged();
    let rounds = building_then(text_round("started"));
    let mut fixture = Fixture::with(rounds, true, Asks::OnceTold).await;
    let (_press, running) = fixture.run("go");
    let build = Arc::clone(&fixture.build);
    let (left, ()) = within(async {
        tokio::join!(running, async {
            said(&logged, "waiting for 1 background task(s)").await;
            build.told.notify_one();
        })
    })
    .await;
    assert!(left.is_ok(), "{left:?}");
    assert!(
        logged.text().contains("'build' was refused without asking"),
        "{}",
        logged.text()
    );
}

/// A compacted session's prompts are this run's to answer, whatever its row says: on a row whose
/// client answers when it returns, the approval its checkpoint asks is refused at once rather than
/// left open for that client, the compaction is recorded, and the row says what it said. The
/// checkpoint is asked to keep the instructions in mind.
#[tokio::test(start_paused = true)]
async fn a_compacted_session_s_prompts_are_this_run_s_whatever_its_row_says() {
    let rounds = vec![
        tool_round(vec![call(
            "c1",
            "file_read",
            serde_json::json!({"path": "notes.txt"}),
        )]),
        tool_round(vec![call(
            "c2",
            "context_replace",
            serde_json::json!({"summary": "the summary"}),
        )]),
    ];
    let mut fixture = Fixture::compacting(
        rounds,
        "\n[tools.tool_permissions]\nfile_read = \"workspace\"\n",
    )
    .await;
    let id = fixture
        .stored_exchange(true, ClientAnswers {
            approvals: true,
            elicitations: false,
            on_return: true,
            shows_reasoning: false,
        })
        .await;
    let recorded = |store: meka_store::Store| async move {
        store
            .session_info(id)
            .await
            .expect("the row reads")
            .expect("the row")
            .capabilities_json
    };
    let before = recorded(fixture.store().await).await;
    let (_press, compacting) = fixture.compact(id, Some("keep the greeting"));
    let started = Instant::now();
    let left = within(compacting).await;
    assert!(left.is_ok(), "{left:?}");
    assert!(
        started.elapsed() < meka_base::ports::APPROVAL_TIMEOUT,
        "the approval was not left waiting: {:?}",
        started.elapsed()
    );
    assert_eq!(
        fixture.provider.completions().len(),
        2,
        "both checkpoint rounds ran"
    );
    assert!(
        format!("{:?}", fixture.provider.completions()[0]).contains("keep the greeting"),
        "the checkpoint was asked to keep the instructions in mind"
    );
    let store = fixture.store().await;
    assert_eq!(store.count_compactions(id).await.expect("counted"), 1);
    assert_eq!(
        recorded(store).await,
        before,
        "the row's answers are not this run's to write"
    );
}

/// A press while the session opens stops the run before anything is asked of its provider: the
/// run leaves as an interrupted one, and nothing is compacted.
#[tokio::test(start_paused = true)]
async fn a_press_while_the_session_opens_compacts_nothing() {
    let mut fixture = Fixture::compacting(vec![text_round("never asked")], "").await;
    let id = fixture
        .stored_exchange(false, ClientAnswers::default())
        .await;
    let (press, compacting) = fixture.compact(id, None);
    press.send(Interruption::Press).expect("the run listens");
    let left = within(compacting).await;
    assert!(interrupted(&left), "{left:?}");
    assert!(
        fixture.provider.streams().is_empty() && fixture.provider.completions().is_empty(),
        "nothing was asked of the provider"
    );
    let store = fixture.store().await;
    assert_eq!(store.count_compactions(id).await.expect("counted"), 0);
}

/// A press heard while the session opens, whose stop the session serves only after it has
/// answered the opening's status, still stops the run before anything is compacted, as a press
/// whose answer came first does.
#[tokio::test(start_paused = true)]
async fn a_press_while_the_session_opens_answered_after_it_compacts_nothing() {
    let mut fixture = Fixture::compacting(vec![text_round("never asked")], "").await;
    let id = fixture
        .stored_exchange(false, ClientAnswers::default())
        .await;
    let runtime = fixture
        .opened
        .as_ref()
        .expect("not run yet")
        .runtime
        .clone();
    let (press, compacting) = fixture.compact(id, None);
    let mut compacting = std::pin::pin!(compacting);
    // Until the run has opened the session and asked for its status.
    let handle = loop {
        if let Some((handle, _)) = runtime.lookup(id) {
            break handle;
        }
        tokio::select! {
            left = &mut compacting => panic!("the run ended before it opened: {left:?}"),
            () = tokio::task::yield_now() => {}
        }
    };
    // The session answers the status, then is busy a moment before it serves the press's stop.
    let go_on = handle.stall_for_test();
    press.send(Interruption::Press).expect("the run listens");
    let ended = tokio::select! {
        left = &mut compacting => Some(left),
        () = tokio::time::sleep(Duration::from_millis(50)) => None,
    };
    drop(go_on);
    let left = match ended {
        Some(left) => left,
        None => within(compacting).await,
    };
    let asked = fixture.provider.streams().len() + fixture.provider.completions().len();
    assert_eq!(
        asked, 0,
        "nothing was asked of the provider after the press: {left:?}"
    );
    assert!(interrupted(&left), "{left:?}");
}
