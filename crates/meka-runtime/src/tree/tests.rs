//! Background runs as their session's, and the `Tasks` door: on the real engine, a script per
//! session, paused time.

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use async_trait::async_trait;
use futures::FutureExt;
use meka_agent::testing::{call, tool_round};
use meka_base::{
    conversation::{ContentBlock, Conversation, PromptRetention},
    inbox::InboxState,
    permission::Permission,
    ports::{PermissionOutcome, PermissionRequest, testing::Recorder},
    turn::{CancelReason, TurnSource, TurnStatus},
};
use meka_provider::mock::{MockEvent, MockProvider, text_round};
use tokio::sync::Notify;

use super::*;
use crate::{
    event::{
        ChildEvent, Event, PartEvent, PromptEvent, PromptOutcome, ReadFrom, SessionState, TurnEvent,
    },
    handle::{NewTurn, SessionHandle, SettingChange, TurnInput, TurnOrigin, Undelivered},
    observer::{Observer, Subscription},
    process::{
        OpenOptions, RuntimeSettings, Serves, WeakRuntime,
        tests::{CONFIG, Install, Scripts, lock_is_free, run_a_turn, settings, stored},
    },
    prompt::ClientAnswers,
    session::tests::{
        Act, Echo, Gate, Opened, RUN_GRACE, Setup, Spot, Trap, attach, echo, holding, next,
        requests_reach, until_ended, waiting, watch, within,
    },
    sink::Sink,
    stream::{ProcessEvent, ProcessSubscription},
};

// Fixtures.

/// A tool whose call goes to the background, and whose run says it was reached and runs until it
/// is let go. One that `obeys` its stop ends there too, and says so; one that does not runs on.
struct Build {
    reached: Arc<Notify>,
    open: Arc<Notify>,
    stopped: Arc<Notify>,
    obeys: bool,
    /// The stop its last run was given.
    stop: std::sync::Mutex<Option<CancellationToken>>,
}

impl Build {
    fn new(obeys: bool) -> Arc<Self> {
        Arc::new(Self {
            reached: Arc::new(Notify::new()),
            open: Arc::new(Notify::new()),
            stopped: Arc::new(Notify::new()),
            obeys,
            stop: std::sync::Mutex::default(),
        })
    }

    /// Whether its last run was told to stop.
    fn told_to_stop(&self) -> bool {
        meka_base::sync::lock(&self.stop)
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    fn detachable(self: &Arc<Self>) -> Arc<dyn meka_tools::Tool> {
        Arc::new(meka_tools::DetachableForTest(
            Arc::clone(self) as Arc<dyn meka_tools::Tool>
        ))
    }
}

#[async_trait]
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
        *meka_base::sync::lock(&self.stop) = Some(context.cancellation.clone());
        self.reached.notify_one();
        if !self.obeys {
            self.open.notified().await;
            return Ok(meka_tools::ToolOutput::text("built".to_string(), false));
        }
        tokio::select! {
            () = self.open.notified() => {
                Ok(meka_tools::ToolOutput::text("built".to_string(), false))
            }
            () = context.cancellation.cancelled() => {
                self.stopped.notify_one();
                Err(MekaError::Interrupted)
            }
        }
    }
}

/// A tool whose run asks to be approved before it does anything, and waits for the answer.
struct Deploy {
    reached: Arc<Notify>,
}

#[async_trait]
impl meka_tools::Tool for Deploy {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "deploy".to_string(),
            description: "Deploy.".to_string(),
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
        let outcome = context
            .asks
            .approve(PermissionRequest {
                tool_name: "deploy".to_string(),
                primary_param: None,
                input: serde_json::json!({}),
                cancellation: context.cancellation.clone(),
                tool_call: None,
            })
            .await;
        match outcome {
            PermissionOutcome::Allow => {
                Ok(meka_tools::ToolOutput::text("deployed".to_string(), false))
            }
            PermissionOutcome::Deny | PermissionOutcome::Canceled => Err(MekaError::Interrupted),
        }
    }
}

/// A tool whose start step says it was reached and waits to be let go, whatever stops it, and
/// then refuses when it `refuses`, or starts a run that says whether its stop had fired by the
/// time it ran.
struct SlowStart {
    reached: Arc<Notify>,
    open: Arc<Notify>,
    refuses: bool,
    saw_its_stop: Arc<AtomicBool>,
    ran: Arc<Notify>,
}

impl SlowStart {
    fn new(refuses: bool) -> Arc<Self> {
        Arc::new(Self {
            reached: Arc::new(Notify::new()),
            open: Arc::new(Notify::new()),
            refuses,
            saw_its_stop: Arc::new(AtomicBool::new(false)),
            ran: Arc::new(Notify::new()),
        })
    }
}

#[async_trait]
impl meka_tools::Tool for SlowStart {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "slow".to_string(),
            description: "Start slowly.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> meka_base::permission::Permission {
        meka_base::permission::Permission::Read
    }

    fn as_detachable(&self) -> Option<&dyn meka_tools::Detachable> {
        Some(self)
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        meka_tools::start_and_run_for_test(self, input, context).await
    }
}

#[async_trait]
impl meka_tools::Detachable for SlowStart {
    async fn start(
        &self,
        _input: serde_json::Value,
        _context: &meka_tools::ToolContext,
    ) -> Result<meka_tools::Started> {
        self.reached.notify_one();
        self.open.notified().await;
        if self.refuses {
            return Err(MekaError::InvalidRequest("nothing to start".to_string()));
        }
        let saw_its_stop = Arc::clone(&self.saw_its_stop);
        let ran = Arc::clone(&self.ran);
        Ok(meka_tools::Started::running_for_test(
            None,
            move |context| async move {
                saw_its_stop.store(context.cancellation.is_cancelled(), Ordering::SeqCst);
                ran.notify_one();
                Ok(meka_tools::ToolOutput::text(
                    "started late".to_string(),
                    false,
                ))
            },
        ))
    }
}

/// A round that sends a call of `tool` to the background.
fn sent_away(id: &str, tool: &str) -> Vec<MockEvent> {
    tool_round(vec![call(
        id,
        tool,
        serde_json::json!({"background": true}),
    )])
}

/// A script whose first turn sends `build`'s call to the background and then ends, and `more`
/// after it.
fn sends_away_first(more: Vec<Vec<MockEvent>>) -> Vec<Vec<MockEvent>> {
    let mut rounds = vec![sent_away("c1", "build"), text_round("started")];
    rounds.extend(more);
    rounds
}

/// A session with background runs on, on `rounds`, whose tools are `run`'s and `more`.
async fn with_runs(
    run: &Arc<Build>,
    rounds: Vec<Vec<MockEvent>>,
    more: Vec<Arc<dyn meka_tools::Tool>>,
    setup: impl FnOnce(Setup) -> Setup,
) -> Opened {
    let mut tools = vec![run.detachable()];
    tools.extend(more);
    setup(Setup::new(rounds).tools(tools).with_background())
        .open()
        .await
}

/// The first task told among `seen`.
fn task_told(seen: &[Arc<Event>]) -> BackgroundTask {
    seen.iter()
        .find_map(|event| match &**event {
            Event::Task(task) => Some(task.clone()),
            _ => None,
        })
        .expect("a task was told")
}

/// What `subscription` is told up to the record of task `id` in `status`, that record included.
async fn told_until(
    subscription: &mut Subscription,
    id: &str,
    status: TaskStatus,
) -> Vec<Arc<Event>> {
    let mut seen = Vec::new();
    loop {
        let event = next(subscription).await.event;
        let found = matches!(&*event, Event::Task(task) if task.id == id && task.status == status);
        seen.push(event);
        if found {
            return seen;
        }
    }
}

/// The id of the one task of `session` its row says is running.
async fn the_running_task(session: &Opened) -> String {
    session
        .store
        .background_store()
        .list_running_background_tasks(session.row.expect("its row"))
        .await
        .expect("the running tasks")
        .first()
        .expect("the call's row")
        .id
        .clone()
}

/// Each record told of task `id` among `seen`, in order.
fn told_of(seen: &[Arc<Event>], id: &str) -> Vec<BackgroundTask> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Task(task) if task.id == id => Some(task.clone()),
            _ => None,
        })
        .collect()
}

/// What `subscription` is told up to the session's close, the close included.
async fn until_closed(subscription: &mut Subscription) -> Vec<Arc<Event>> {
    let mut seen = Vec::new();
    loop {
        let event = next(subscription).await.event;
        let closed = matches!(&*event, Event::Closed);
        seen.push(event);
        if closed {
            return seen;
        }
    }
}

/// The text of each call's result among `seen`, in order.
fn results_of(seen: &[Arc<Event>]) -> Vec<String> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Part(PartEvent::Completed { block, .. }) => match &**block {
                ContentBlock::ToolResult { content, .. } => {
                    Some(ContentBlock::tool_result_text_content(content))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Whether `result` is the refusal of a call at a ceiling of one.
fn refused_at_the_ceiling(result: &str) -> bool {
    result.starts_with("Tool error: 1 background tasks are already running, which is the limit.")
}

/// What asks the session's runs as its engine does, on the session's own channel.
fn asking_its_runs(session: &Opened) -> SessionRuns {
    SessionRuns::new(
        session.reports.clone(),
        session.store.clone(),
        WeakRuntime::gone_for_test(),
    )
}

/// How many slots the session holds, as its engine is told.
async fn slots_held(session: &Opened) -> usize {
    within(asking_its_runs(session).count(session.row.expect("its row")))
        .await
        .expect("counted")
}

/// Wait until the session holds no slot: every run it held has ended and been taken out.
async fn until_no_slot_is_held(session: &Opened) {
    while slots_held(session).await > 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Runs that hand out every slot and keep each run they are handed, for a test to hand on.
struct Kept(tokio::sync::mpsc::UnboundedSender<Run>);

#[async_trait]
impl Runs for Kept {
    async fn count(&self, _session: Uuid) -> Result<usize> {
        Ok(0)
    }

    async fn reserve(
        &self,
        _task: &str,
        _session: Uuid,
        _stop: CancellationToken,
        _max: usize,
    ) -> Result<bool> {
        Ok(true)
    }

    async fn withdraw(&self, _task: &str) {}

    async fn detach(&self, run: Run) {
        if self.0.send(run).is_err() {
            tracing::debug!("nobody keeps the run");
        }
    }
}

/// A session whose one turn calls `gate`, released once the gate is reached: closing, with its
/// turn running on through its stop until the gate is opened. Answered with the release.
async fn closing_on(gate: &Arc<Gate>) -> (Opened, Pending<crate::handle::Released>) {
    let session = Setup::new(vec![
        tool_round(vec![call("g1", "gate", serde_json::json!({}))]),
        text_round("passed"),
    ])
    .tools(vec![Arc::clone(gate) as Arc<dyn meka_tools::Tool>])
    .with_background()
    .open()
    .await;
    within(session.handle.start(says("pass the gate")))
        .await
        .expect("admitted");
    within(gate.reached.notified()).await;
    let released = session.handle.release(Undelivered::Stay);
    // Served in the order sent: once this is answered, the release has been served.
    within(session.handle.status()).await.expect("its status");
    (session, released)
}

async fn row(store: &Store, id: &str) -> BackgroundTask {
    store
        .background_store()
        .background_task_by_id(id)
        .await
        .expect("the store answers")
        .expect("the task's row")
}

/// Start a turn on `words` and see it to its end.
async fn turn(session: &Opened, events: &mut Subscription, words: &str) -> Vec<Arc<Event>> {
    within(session.handle.start(says(words)))
        .await
        .expect("admitted");
    until_ended(events).await.0
}

fn says(words: &str) -> NewTurn {
    NewTurn {
        input: TurnInput::words(words.to_string(), Vec::new()).expect("words"),
        origin: TurnOrigin::Person,
        if_unanswered: PromptRetention::Keep,
        held: false,
    }
}

// A run as the session holds it.

/// A run's work runs under its own stop: neither its turn's end nor a later turn's stop reaches
/// it, and a cancel of it does, after which no run of the session's is counted as running.
#[tokio::test(start_paused = true)]
async fn a_run_outlives_its_turn_and_a_stopped_turn_and_a_cancel_stops_it() {
    let run = Build::new(true);
    let gate = CancellationToken::new();
    let session = with_runs(
        &run,
        sends_away_first(vec![holding(&gate)]),
        Vec::new(),
        |setup| setup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;

    within(session.handle.start(says("hold")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 3).await;
    within(session.handle.stop(None)).await.expect("stopped");
    until_ended(&mut events).await;
    assert_eq!(
        row(&session.store, &task.id).await.status,
        TaskStatus::Running
    );
    let status = within(session.handle.status()).await.expect("its status");
    assert_eq!(status.tasks_running, 1, "the run runs on");
    assert_eq!(session.handle.live().tasks_running, 1);

    let canceled = within(session.handle.cancel_run(task.id.clone()))
        .await
        .expect("canceled");
    assert!(matches!(canceled, Canceled::Stopping(_)), "{canceled:?}");
    within(run.stopped.notified()).await;
    assert_eq!(
        row(&session.store, &task.id).await.status,
        TaskStatus::Canceled
    );
    let status = within(session.handle.status()).await.expect("its status");
    assert_eq!(status.tasks_running, 0, "a run told to stop is not counted");
    assert_eq!(session.handle.live().tasks_running, 0);
}

/// A run told to stop is no longer counted, in the session's status and in what it shows live,
/// while its work has yet to end.
#[tokio::test(start_paused = true)]
async fn a_canceled_run_is_not_counted_while_its_work_winds_down() {
    let run = Build::new(false);
    let session = with_runs(
        &run,
        sends_away_first(Vec::new()),
        Vec::new(),
        Setup::serving_nothing,
    )
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;
    assert_eq!(session.handle.live().tasks_running, 1);

    // The run ignores its stop: its work ends only when it is opened, which it never is.

    let canceled = within(session.handle.cancel_run(task.id.clone()))
        .await
        .expect("canceled");
    assert!(matches!(canceled, Canceled::Stopping(_)), "{canceled:?}");
    assert_eq!(
        session.handle.live().tasks_running,
        0,
        "shown as no longer running once it is told to stop"
    );
    let status = within(session.handle.status()).await.expect("its status");
    assert_eq!(status.tasks_running, 0);
}

/// A run is told as it starts, ahead of its call's result, and told again as it ends. Its process
/// opens no turn on the outcome, whose report would tell the task too.
#[tokio::test(start_paused = true)]
async fn a_run_is_told_as_it_starts_and_as_it_ends() {
    let run = Build::new(true);
    let session = with_runs(
        &run,
        sends_away_first(Vec::new()),
        Vec::new(),
        Setup::serving_nothing,
    )
    .await;
    let mut events = watch(&session.handle).await;
    let seen = turn(&session, &mut events, "build it").await;
    let started = seen
        .iter()
        .position(
            |event| matches!(&**event, Event::Task(task) if task.status == TaskStatus::Running),
        )
        .expect("the run is told as it starts");
    let answered = seen
        .iter()
        .position(|event| {
            matches!(&**event, Event::Part(PartEvent::Completed { block, .. })
                if matches!(**block, ContentBlock::ToolResult { .. }))
        })
        .expect("the call is answered");
    assert!(
        started < answered,
        "told before its call's answer: {seen:?}"
    );
    let task = task_told(&seen);

    run.open.notify_one();
    let told = told_until(&mut events, &task.id, TaskStatus::Completed).await;
    let Some(Event::Task(ended)) = told.last().map(|event| &**event) else {
        panic!("the run's end is told");
    };
    assert_eq!(ended.outcome.as_deref(), Some("built"));
    let released = session.handle.release(Undelivered::Stay);
    let mut all = seen.clone();
    all.extend(told);
    all.extend(until_closed(&mut events).await);
    within(released).await.expect("released");
    let statuses: Vec<TaskStatus> = told_of(&all, &task.id)
        .iter()
        .map(|task| task.status)
        .collect();
    assert_eq!(
        statuses,
        vec![TaskStatus::Running, TaskStatus::Completed],
        "twice in all"
    );
}

/// A run canceled through its session is told once as canceled: its end, which moves its record
/// no further, tells nothing more.
#[tokio::test(start_paused = true)]
async fn a_canceled_run_is_told_canceled_once() {
    let run = Build::new(true);
    let session = with_runs(
        &run,
        sends_away_first(Vec::new()),
        Vec::new(),
        Setup::serving_nothing,
    )
    .await;
    let mut events = watch(&session.handle).await;
    let mut seen = turn(&session, &mut events, "build it").await;
    let task = task_told(&seen);

    within(session.handle.cancel_run(task.id.clone()))
        .await
        .expect("canceled");
    within(run.stopped.notified()).await;
    // The close waits for the run's end, so whatever its end tells is told ahead of the close.
    let released = session.handle.release(Undelivered::Stay);
    seen.extend(until_closed(&mut events).await);
    within(released).await.expect("released");
    let statuses: Vec<TaskStatus> = told_of(&seen, &task.id)
        .iter()
        .map(|task| task.status)
        .collect();
    assert_eq!(statuses, vec![TaskStatus::Running, TaskStatus::Canceled]);
}

/// A session that runs nothing but a run is not let go while the run runs, and is let go an idle
/// time after the run's end, not sooner. Its process opens no turn on the outcome, so the run's end
/// is the last activity.
#[tokio::test(start_paused = true)]
async fn a_session_held_by_a_run_is_let_go_an_idle_time_after_the_run_ends() {
    let run = Build::new(true);
    let session = with_runs(&run, sends_away_first(Vec::new()), Vec::new(), |setup| {
        setup.idle_after(Duration::from_secs(60)).serving_nothing()
    })
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    tokio::time::sleep(Duration::from_secs(90)).await;
    within(session.handle.status())
        .await
        .expect("held past its idle time by its run");

    run.open.notify_one();
    told_until(&mut events, &task.id, TaskStatus::Completed).await;
    tokio::time::sleep(Duration::from_secs(59)).await;
    within(session.handle.status())
        .await
        .expect("not let go within an idle time of the run's end");
    tokio::time::sleep(Duration::from_secs(2)).await;
    loop {
        if matches!(&*next(&mut events).await.event, Event::Closed) {
            break;
        }
    }
}

/// A run that ends while its session is idle opens a turn on its outcome by the session's own
/// rule, with no watcher anywhere.
#[tokio::test(start_paused = true)]
async fn a_run_that_ends_while_its_session_is_idle_opens_a_turn_on_its_outcome() {
    let run = Build::new(true);
    let session = with_runs(
        &run,
        sends_away_first(vec![text_round("noted")]),
        Vec::new(),
        |setup| setup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    turn(&session, &mut events, "build it").await;
    // The wake at the turn's end is served before the next command: answered, it has looked for
    // outcomes and found none, so only the run's end can open the next turn.
    within(session.handle.status()).await.expect("its status");

    run.open.notify_one();
    loop {
        if let Event::Turn(TurnEvent::Started(opening)) = &*next(&mut events).await.event {
            assert_eq!(opening.source, TurnSource::Background);
            break;
        }
    }
    let (_, closing) = until_ended(&mut events).await;
    assert!(closing.failure.is_none(), "{closing:?}");
}

/// A session its process opens no turns for opens none on its run's outcome.
#[tokio::test(start_paused = true)]
async fn a_run_that_ends_opens_no_turn_on_a_session_its_process_opens_none_for() {
    let run = Build::new(true);
    let session = with_runs(
        &run,
        sends_away_first(vec![text_round("noted")]),
        Vec::new(),
        Setup::serving_nothing,
    )
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);

    run.open.notify_one();
    told_until(&mut events, &task.id, TaskStatus::Completed).await;
    let status = within(session.handle.status()).await.expect("its status");
    assert_eq!(status.state, SessionState::Idle, "no turn opened");
}

/// A run that ends while a turn runs opens no turn of its own: the turn carries the outcome at its
/// next round, and the session is idle once it has ended.
#[tokio::test(start_paused = true)]
async fn a_run_that_ends_while_a_turn_runs_is_carried_by_that_turn() {
    let run = Build::new(true);
    let gate = CancellationToken::new();
    let mut held_then_echo = vec![MockEvent::Hold { gate: gate.clone() }];
    held_then_echo.extend(tool_round(vec![echo("e1", "again")]));
    let session = with_runs(
        &run,
        sends_away_first(vec![held_then_echo, text_round("done")]),
        vec![Arc::new(Echo)],
        |setup| setup,
    )
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);

    within(session.handle.start(says("go on")))
        .await
        .expect("admitted");
    requests_reach(&session.provider, 3).await;
    run.open.notify_one();
    told_until(&mut events, &task.id, TaskStatus::Completed).await;
    gate.cancel();
    until_ended(&mut events).await;

    let requests = session.provider.streams();
    let carried = &requests.get(3).expect("the turn's next round").messages;
    assert!(
        format!("{carried:?}").contains("built"),
        "the round after the run's end carries its outcome: {carried:?}"
    );
    let status = within(session.handle.status()).await.expect("its status");
    assert_eq!(status.state, SessionState::Idle, "no turn of its own");
}

// A run's outcome delivered, or left waiting, around its end.

/// Hold each run `session` detaches from here on once its outcome is recorded, until the answer
/// lets it go: a run whose row has ended and whose end the session has not heard.
async fn hold_run_ends(session: &Opened) -> Arc<HeldEnds> {
    let held = Arc::new(HeldEnds::default());
    session
        .reports
        .send(Report::Run(Box::new(RunRequest::HoldEndsForTest(
            Arc::clone(&held),
        ))))
        .await
        .expect("the session reads its channel");
    held
}

/// Wait until the session has heard the end of each of its runs.
async fn until_every_run_end_is_heard(session: &Opened) {
    let mut live = session.handle.watch_live();
    within(live.wait_for(|live| live.tasks_running == 0))
        .await
        .expect("the session goes on");
}

/// A script whose one turn sends `build`'s call to the background, then calls the gate, then says
/// `words`; and the gate.
fn builds_then_gated(words: &str) -> (Arc<Gate>, Vec<Vec<MockEvent>>) {
    let gate = Arc::new(Gate {
        reached: Arc::new(Notify::new()),
        open: Arc::new(Notify::new()),
    });
    let rounds = vec![
        sent_away("c1", "build"),
        tool_round(vec![call("g1", "gate", serde_json::json!({}))]),
        text_round(words),
    ];
    (gate, rounds)
}

/// A run whose outcome a round's boundary takes before its session has heard the run end is told
/// once as ended: the save that delivers it tells the run's record, and its end, which reads the
/// same, tells nothing more.
#[tokio::test(start_paused = true)]
async fn a_run_delivered_before_its_end_is_heard_is_told_once() {
    let run = Build::new(true);
    let (gate, rounds) = builds_then_gated("done");
    let session = with_runs(
        &run,
        rounds,
        vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>],
        |setup| setup.serving_nothing(),
    )
    .await;
    let held = hold_run_ends(&session).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("build it")))
        .await
        .expect("admitted");
    within(gate.reached.notified()).await;
    within(run.reached.notified()).await;
    run.open.notify_one();
    within(held.reached.notified()).await;
    // The run's row has ended and its session has not heard: the boundary takes the outcome.
    gate.open.notify_one();
    let (mut seen, ended) = until_ended(&mut events).await;
    assert!(ended.failure.is_none(), "{ended:?}");
    held.open.notify_one();
    until_every_run_end_is_heard(&session).await;
    let released = session.handle.release(Undelivered::Stay);
    seen.extend(until_closed(&mut events).await);
    within(released).await.expect("released");
    let task = task_told(&seen);
    let ended: Vec<BackgroundTask> = told_of(&seen, &task.id)
        .into_iter()
        .filter(|told| told.status == TaskStatus::Completed)
        .collect();
    assert_eq!(
        ended
            .iter()
            .map(|told| told.delivered_at.is_some())
            .collect::<Vec<_>>(),
        vec![true],
        "told once as ended, as delivered: {ended:?}"
    );
}

/// A run whose end its session hears between the write that delivers its outcome and the taking
/// of that write's report is told delivered once: the end tells the run's record as the run left
/// it, though the row read then says delivered already, and the write's report tells the
/// delivery.
#[tokio::test(start_paused = true)]
async fn a_run_whose_end_is_heard_ahead_of_its_delivery_s_report_is_told_delivered_once() {
    let run = Build::new(true);
    let (gate, rounds) = builds_then_gated("done");
    // The first round's save passes; the second's, which carries the outcome, is written and
    // held ahead of its report.
    let saves = Trap::all(&[
        (Spot::RoundsSave, Act::Hold),
        (Spot::RoundsSave, Act::HoldBeforeItsReport),
    ]);
    let session = with_runs(
        &run,
        rounds,
        vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>],
        |setup| setup.serving_nothing().trapped(Arc::clone(&saves)),
    )
    .await;
    let held = hold_run_ends(&session).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("build it")))
        .await
        .expect("admitted");
    within(saves.reached.notified()).await;
    saves.open.notify_one();
    within(gate.reached.notified()).await;
    within(run.reached.notified()).await;
    run.open.notify_one();
    within(held.reached.notified()).await;
    // The run's row has ended and its session has not heard: the boundary takes the outcome.
    gate.open.notify_one();
    // The round that carries the outcome is written, which delivers it; its report is not sent.
    within(saves.reached.notified()).await;
    held.open.notify_one();
    until_every_run_end_is_heard(&session).await;
    saves.open.notify_one();
    let (mut seen, ended) = until_ended(&mut events).await;
    assert!(ended.failure.is_none(), "{ended:?}");
    let released = session.handle.release(Undelivered::Stay);
    seen.extend(until_closed(&mut events).await);
    within(released).await.expect("released");
    let task = task_told(&seen);
    let ended: Vec<BackgroundTask> = told_of(&seen, &task.id)
        .into_iter()
        .filter(|told| told.status == TaskStatus::Completed)
        .collect();
    assert_eq!(
        ended
            .iter()
            .map(|told| told.delivered_at.is_some())
            .collect::<Vec<_>>(),
        vec![false, true],
        "told as ended, then once as delivered: {ended:?}"
    );
}

/// A round that carries a run's outcome and is refused its save, after the session heard the run
/// end, changes nothing of the run's record: the last told says its outcome waits.
#[tokio::test(start_paused = true)]
async fn a_round_refused_after_the_run_end_was_heard_leaves_the_run_told_as_waiting() {
    let run = Build::new(true);
    let (gate, rounds) = builds_then_gated("never");
    // The first round's save passes; the second's, which carries the outcome, is held and refused.
    let saves = Trap::all(&[
        (Spot::RoundsSave, Act::Hold),
        (Spot::RoundsSave, Act::HoldThenRefuse),
    ]);
    let session = with_runs(
        &run,
        rounds,
        vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>],
        |setup| setup.serving_nothing().trapped(Arc::clone(&saves)),
    )
    .await;
    let held = hold_run_ends(&session).await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("build it")))
        .await
        .expect("admitted");
    within(saves.reached.notified()).await;
    saves.open.notify_one();
    within(gate.reached.notified()).await;
    within(run.reached.notified()).await;
    run.open.notify_one();
    within(held.reached.notified()).await;
    gate.open.notify_one();
    // The round that carries the outcome is held in its save while the run's end is heard.
    within(saves.reached.notified()).await;
    held.open.notify_one();
    until_every_run_end_is_heard(&session).await;
    saves.open.notify_one();
    let (mut seen, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Failed, "{ended:?}");
    let released = session.handle.release(Undelivered::Stay);
    seen.extend(until_closed(&mut events).await);
    within(released).await.expect("released");
    let task = task_told(&seen);
    let told = told_of(&seen, &task.id);
    let last = told.last().expect("told");
    assert_eq!(
        (last.status, last.delivered_at),
        (TaskStatus::Completed, None),
        "the last record says it waits: {told:?}"
    );
    assert!(row(&session.store, &task.id).await.delivered_at.is_none());
}

// A close.

/// A release records each run interrupted and then tells it to stop, and the session closes once
/// the run has ended, its record told ahead of the close.
#[tokio::test(start_paused = true)]
async fn a_release_records_its_runs_interrupted_and_stops_them() {
    let run = Build::new(true);
    let session = with_runs(&run, sends_away_first(Vec::new()), Vec::new(), |setup| {
        setup
    })
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;

    within(session.handle.release(Undelivered::Stay))
        .await
        .expect("released");
    within(run.stopped.notified()).await;
    let told = told_until(&mut events, &task.id, TaskStatus::Interrupted).await;
    assert!(
        !told.iter().any(|event| matches!(&**event, Event::Closed)),
        "told before the close: {told:?}"
    );
    assert_eq!(
        row(&session.store, &task.id).await.status,
        TaskStatus::Interrupted
    );
}

/// A run that does not end at its stop is waited for up to the grace, then aborted, and the
/// session goes on closing: its row says interrupted.
#[tokio::test(start_paused = true)]
async fn a_run_that_ignores_its_stop_is_aborted_at_the_grace() {
    let run = Build::new(false);
    let session = with_runs(&run, sends_away_first(Vec::new()), Vec::new(), |setup| {
        setup
    })
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;

    let mut released = session.handle.release(Undelivered::Stay);
    assert!(
        tokio::time::timeout(RUN_GRACE - Duration::from_secs(1), &mut released)
            .await
            .is_err(),
        "waited for within the grace"
    );
    within(released)
        .await
        .expect("released once it is given up on");
    assert_eq!(
        row(&session.store, &task.id).await.status,
        TaskStatus::Interrupted
    );
}

/// A delete of a session whose run is at work records the run interrupted and stops it, and is
/// answered once the run has ended, within the grace: its rows go after that, so nothing of the run
/// is told behind their deletion, and the session's release is told last.
#[tokio::test(start_paused = true)]
async fn a_delete_with_a_run_at_work_tells_nothing_of_it_behind_its_deletion() {
    let run = Build::new(true);
    let session = with_runs(&run, sends_away_first(Vec::new()), Vec::new(), |setup| {
        setup
    })
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;
    let mut process = session.stream.subscribe(ReadFrom::Now);

    tokio::time::timeout(RUN_GRACE - Duration::from_secs(1), session.handle.delete())
        .await
        .expect("answered once the run ended, within the grace")
        .expect("deleted");
    let mut told = Vec::new();
    while let Some(Some(published)) = futures::FutureExt::now_or_never(process.next()) {
        told.push(match &*published.event {
            ProcessEvent::Task(record) if record.id == task.id => format!("{:?}", record.status),
            ProcessEvent::SessionDeleted { .. } => "deleted".to_string(),
            ProcessEvent::Released { .. } => "released".to_string(),
            _ => continue,
        });
    }
    let deleted = told
        .iter()
        .position(|said| said == "deleted")
        .expect("told deleted");
    assert!(
        told[..deleted].contains(&"Interrupted".to_string()),
        "{told:?}"
    );
    assert_eq!(told[deleted..], ["deleted", "released"], "{told:?}");
    let row = session.row.expect("its row");
    assert!(!session.store.session_exists(row).await.expect("reads"));
}

/// A delete deletes no row while a run it stopped has not ended: with the run's end held, the
/// session, which has served the delete, tells nothing deleted and its row stays; once the end is
/// heard, the rows go and the delete is answered.
#[tokio::test(start_paused = true)]
async fn a_delete_deletes_no_row_until_the_run_it_stopped_has_ended() {
    let run = Build::new(true);
    let session = with_runs(&run, sends_away_first(Vec::new()), Vec::new(), |setup| {
        setup
    })
    .await;
    let held = hold_run_ends(&session).await;
    let mut events = watch(&session.handle).await;
    turn(&session, &mut events, "build it").await;
    within(run.reached.notified()).await;
    let mut process = session.stream.subscribe(ReadFrom::Now);

    let deleting = session.handle.delete();
    within(held.reached.notified()).await;
    // Answered once the session has served the delete: what it does there is done by then.
    let _status = within(session.handle.status()).await;
    let row = session.row.expect("its row");
    let mut told = Vec::new();
    while let Some(Some(published)) = futures::FutureExt::now_or_never(process.next()) {
        told.push(published.event);
    }
    assert!(
        !told
            .iter()
            .any(|event| matches!(&**event, ProcessEvent::SessionDeleted { .. })),
        "{told:?}"
    );
    assert!(session.store.session_exists(row).await.expect("reads"));
    held.open.notify_one();
    within(deleting).await.expect("deleted");
    assert!(!session.store.session_exists(row).await.expect("reads"));
}

/// A run waiting on its own prompt does not hold its session's close: the close's stop closes the
/// prompt, and the run ends.
#[tokio::test(start_paused = true)]
async fn a_run_waiting_on_its_prompt_does_not_hold_its_closing_session() {
    let deploy = Arc::new(Deploy {
        reached: Arc::new(Notify::new()),
    });
    let detachable: Arc<dyn meka_tools::Tool> = Arc::new(meka_tools::DetachableForTest(
        Arc::clone(&deploy) as Arc<dyn meka_tools::Tool>,
    ));
    let session = Setup::new(vec![sent_away("c1", "deploy"), text_round("started")])
        .tools(vec![detachable])
        .with_background()
        .asking(ClientAnswers {
            approvals: true,
            ..ClientAnswers::default()
        })
        .open()
        .await;
    let mut events = within(session.handle.attach(Observer {
        attends: Some(None),
        ..Observer::default()
    }))
    .await
    .expect("attached");
    let mut seen = turn(&session, &mut events, "deploy it").await;
    within(deploy.reached.notified()).await;
    while !seen
        .iter()
        .any(|event| matches!(&**event, Event::Prompt(PromptEvent::Opened(_))))
    {
        seen.push(next(&mut events).await.event);
    }

    let released = session.handle.release(Undelivered::Stay);
    tokio::time::timeout(RUN_GRACE - Duration::from_secs(1), released)
        .await
        .expect("closed ahead of the grace")
        .expect("released");
    loop {
        if let Event::Prompt(PromptEvent::Closed { outcome, .. }) = &*next(&mut events).await.event
        {
            assert!(matches!(outcome, PromptOutcome::Canceled), "{outcome:?}");
            break;
        }
    }
}

/// A call stopped while its start step runs is told to stop as it starts: its run sees its stop,
/// its row says canceled, and it is told once, as canceled, never as running. The engine asks the
/// session what arrives, as a process builds it, so the boundary that claims the outcome is served
/// behind the detach on the session's channel: an engine that reads the store itself stamps the
/// row delivered whenever its own store call lands, ahead of the detach's record or behind it.
#[tokio::test(start_paused = true)]
async fn a_call_stopped_while_it_starts_runs_stopped() {
    let slow = SlowStart::new(false);
    let session = Setup::new(vec![sent_away("c1", "slow"), text_round("started")])
        .tools(vec![Arc::clone(&slow) as Arc<dyn meka_tools::Tool>])
        .with_background()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("start it")))
        .await
        .expect("admitted");
    within(slow.reached.notified()).await;
    let row_id = the_running_task(&session).await;

    let stopped = within(session.handle.stop_runs())
        .await
        .expect("served")
        .expect("stopped");
    assert_eq!(stopped.recorded, 1);
    slow.open.notify_one();
    within(slow.ran.notified()).await;
    let mut seen = until_ended(&mut events).await.0;
    assert!(
        slow.saw_its_stop.load(Ordering::SeqCst),
        "the run ran under the stop it was reserved with"
    );
    assert_eq!(
        row(&session.store, &row_id).await.status,
        TaskStatus::Canceled
    );
    // The close waits for the run's end, so everything told of it is told ahead of the close.
    let released = session.handle.release(Undelivered::Stay);
    seen.extend(until_closed(&mut events).await);
    within(released).await.expect("released");
    // The turn that carries its report tells it delivered, as it tells every report it delivers:
    // that is no record of the run's.
    let told: Vec<TaskStatus> = told_of(&seen, &row_id)
        .iter()
        .filter(|task| task.delivered_at.is_none())
        .map(|task| task.status)
        .collect();
    assert_eq!(told, vec![TaskStatus::Canceled], "{seen:?}");
}

/// A cancel that reaches a call while its start step runs, whose start step then refuses, tells
/// nothing of the call, and leaves no slot held: given back while its turn runs on, and the
/// session is let go an idle time after the turn.
#[tokio::test(start_paused = true)]
async fn a_call_canceled_while_it_starts_and_then_refused_is_told_nothing_and_holds_no_slot() {
    let slow = SlowStart::new(true);
    let gate = CancellationToken::new();
    let mut held_then_said = holding(&gate);
    held_then_said.extend(text_round("refused"));
    let session = Setup::new(vec![sent_away("c1", "slow"), held_then_said])
        .tools(vec![Arc::clone(&slow) as Arc<dyn meka_tools::Tool>])
        .with_background()
        .idle_after(Duration::from_secs(60))
        .serving_nothing()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("start it")))
        .await
        .expect("admitted");
    within(slow.reached.notified()).await;
    let task = the_running_task(&session).await;

    let canceled = within(session.handle.cancel_run(task.clone()))
        .await
        .expect("canceled");
    assert!(matches!(canceled, Canceled::Stopping(_)), "{canceled:?}");
    slow.open.notify_one();
    requests_reach(&session.provider, 2).await;
    let given_back = slots_held(&session).await == 0;
    gate.cancel();
    let mut seen = until_ended(&mut events).await.0;
    let closed = tokio::time::timeout(Duration::from_secs(61), until_closed(&mut events)).await;
    let let_go = closed.is_ok();
    seen.extend(closed.unwrap_or_default());
    let told = told_of(&seen, &task);
    assert!(
        told.is_empty() && given_back && let_go,
        "told {told:?}; given back as its turn runs on: {given_back}; let go an idle time later: \
         {let_go}"
    );
}

/// A turn whose task dies while its call is still starting leaves no slot held once it has
/// ended: what it reserved and never started is forgotten with its flight.
#[tokio::test(start_paused = true)]
async fn a_slot_a_dead_turn_reserved_is_free_once_the_turn_has_ended() {
    let slow = SlowStart::new(false);
    let session = Setup::new(vec![sent_away("c1", "slow"), text_round("never")])
        .tools(vec![Arc::clone(&slow) as Arc<dyn meka_tools::Tool>])
        .with_background()
        .serving_nothing()
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("start it")))
        .await
        .expect("admitted");
    within(slow.reached.notified()).await;
    assert_eq!(slots_held(&session).await, 1, "held as the call starts");

    session.handle.abort_turn_for_test();
    until_ended(&mut events).await;
    assert_eq!(
        slots_held(&session).await,
        0,
        "free once the turn has ended"
    );
}

// The ceiling.

/// At a ceiling of one, with one run running, a second call sent away is refused in the ceiling's
/// words and the first runs on; and no slot is handed out past the ceiling.
#[tokio::test(start_paused = true)]
async fn a_call_past_the_ceiling_is_refused_and_the_run_before_it_runs_on() {
    let run = Build::new(true);
    let session = with_runs(
        &run,
        sends_away_first(vec![sent_away("c2", "build"), text_round("refused")]),
        Vec::new(),
        |setup| setup.with_background_up_to(1).serving_nothing(),
    )
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;

    let seen = turn(&session, &mut events, "build again").await;
    let results = results_of(&seen);
    assert!(
        results.len() == 1 && refused_at_the_ceiling(&results[0]),
        "{results:?}"
    );
    assert_eq!(
        row(&session.store, &task.id).await.status,
        TaskStatus::Running,
        "the first runs on"
    );
    let past = within(asking_its_runs(&session).reserve(
        "past the ceiling",
        session.row.expect("its row"),
        CancellationToken::new(),
        1,
    ))
    .await
    .expect("answered");
    assert!(!past, "no slot past the ceiling");
}

/// Of two calls of one reply sent away at a ceiling of one, one starts and the other is refused in
/// the ceiling's words.
#[tokio::test(start_paused = true)]
async fn of_two_calls_of_one_reply_at_a_ceiling_of_one_one_starts() {
    let run = Build::new(true);
    let both = tool_round(vec![
        call("c1", "build", serde_json::json!({"background": true})),
        call("c2", "build", serde_json::json!({"background": true})),
    ]);
    let session = with_runs(
        &run,
        vec![both, text_round("one of them")],
        Vec::new(),
        |setup| setup.with_background_up_to(1).serving_nothing(),
    )
    .await;
    let mut events = watch(&session.handle).await;
    let seen = turn(&session, &mut events, "build twice").await;
    let started = seen
        .iter()
        .filter(
            |event| matches!(&***event, Event::Task(task) if task.status == TaskStatus::Running),
        )
        .count();
    let results = results_of(&seen);
    let refused = results
        .iter()
        .filter(|result| refused_at_the_ceiling(result))
        .count();
    assert_eq!((started, refused), (1, 1), "{results:?}");
}

/// A run a stop has reached holds its slot until it has ended: at a ceiling of one, a call sent
/// away while a canceled run winds down is refused, and one sent away once it has ended starts.
#[tokio::test(start_paused = true)]
async fn a_canceled_run_holds_its_slot_until_it_has_ended() {
    let run = Build::new(false);
    let session = with_runs(
        &run,
        sends_away_first(vec![
            sent_away("c2", "build"),
            text_round("refused"),
            sent_away("c3", "build"),
            text_round("started again"),
        ]),
        Vec::new(),
        |setup| setup.with_background_up_to(1).serving_nothing(),
    )
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;
    let canceled = within(session.handle.cancel_run(task.id.clone()))
        .await
        .expect("canceled");
    assert!(matches!(canceled, Canceled::Stopping(_)), "{canceled:?}");
    assert_eq!(
        slots_held(&session).await,
        1,
        "held while the run winds down"
    );

    let results = results_of(&turn(&session, &mut events, "build again").await);
    assert!(
        results.len() == 1 && refused_at_the_ceiling(&results[0]),
        "{results:?}"
    );

    run.open.notify_one();
    until_no_slot_is_held(&session).await;
    let seen = turn(&session, &mut events, "build once more").await;
    assert!(
        seen.iter().any(|event| matches!(&**event,
            Event::Task(started) if started.id != task.id && started.status == TaskStatus::Running)),
        "admitted once the first has ended: {:?}",
        results_of(&seen)
    );
}

// A close, asked of as the engine asks.

/// A slot asked for of a session closing, its turn running on through its stop, is handed out
/// stopped: its stop has fired by the time it is answered.
#[tokio::test(start_paused = true)]
async fn a_slot_asked_for_of_a_closing_session_is_stopped_at_once() {
    let gate = Arc::new(Gate {
        reached: Arc::new(Notify::new()),
        open: Arc::new(Notify::new()),
    });
    let (session, released) = closing_on(&gate).await;

    let stop = CancellationToken::new();
    let reserved = within(asking_its_runs(&session).reserve(
        "late",
        session.row.expect("its row"),
        stop.clone(),
        4,
    ))
    .await
    .expect("answered");
    assert!(reserved, "the slot is handed out");
    assert!(stop.is_cancelled(), "and stopped at once");
    gate.open.notify_one();
    within(released).await.expect("released");
}

/// A run that reaches a session closing, its turn running on through its stop, is stopped at once
/// and recorded interrupted.
#[tokio::test(start_paused = true)]
async fn a_run_that_reaches_a_closing_session_is_stopped_at_once() {
    let gate = Arc::new(Gate {
        reached: Arc::new(Notify::new()),
        open: Arc::new(Notify::new()),
    });
    let (session, released) = closing_on(&gate).await;
    // A run its engine built, on an engine of its own over the session's store, for a session of
    // its own, so nothing of its turn lands in the closing session's log.
    let run = Build::new(true);
    let registry = meka_tools::ToolRegistry::for_test(vec![run.detachable()]);
    let provider = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        sent_away("c1", "build"),
        text_round("started"),
    ]));
    let mut agent = meka_agent::testing::build_test_agent(provider, registry, &session.store);
    agent.enable_background_for_test(2);
    let other = session
        .store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    agent.cells().session_id.set(other);
    let (kept, mut handed) = tokio::sync::mpsc::unbounded_channel();
    let agent = agent.with_runs_for_test(Arc::new(Kept(kept)));
    agent
        .run_turn(
            &mut Conversation::new(),
            meka_agent::TurnInput::from_parts("build it".to_string(), Vec::new()).expect("words"),
            meka_agent::TurnCancellation::new(),
        )
        .await
        .expect("the turn ends");
    let built = within(handed.recv()).await.expect("a run");
    let task = built.id().to_string();

    asking_its_runs(&session).detach(built).await;
    within(run.stopped.notified()).await;
    gate.open.notify_one();
    within(released).await.expect("released");
    assert_eq!(
        row(&session.store, &task).await.status,
        TaskStatus::Interrupted
    );
}

// When no answer comes.

/// A session gone refuses what the engine asks of its runs, and a run that reaches a session gone
/// is recorded interrupted: nothing runs it.
#[tokio::test(start_paused = true)]
async fn what_the_engine_asks_of_a_session_gone_is_refused() {
    let store = Store::for_test().await;
    let (sender, receiver) = Sink::channel();
    drop(receiver);
    let runs = SessionRuns::new(sender, store.clone(), WeakRuntime::gone_for_test());
    let session = Uuid::new_v4();
    assert!(matches!(
        runs.count(session).await,
        Err(MekaError::SessionClosed)
    ));
    assert!(matches!(
        runs.reserve("a call", session, CancellationToken::new(), 4)
            .await,
        Err(MekaError::SessionClosed)
    ));
}

/// A call whose session goes between its slot and its run is recorded interrupted, never left
/// running for nobody.
#[tokio::test(start_paused = true)]
async fn a_run_that_reaches_a_session_gone_is_recorded_interrupted() {
    let store = Store::for_test().await;
    let id = store
        .create_session(None, "test-profile".to_string())
        .await
        .expect("a session");
    let run = Build::new(true);
    let registry = meka_tools::ToolRegistry::for_test(vec![run.detachable()]);
    let provider = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        sent_away("c1", "build"),
        text_round("started"),
    ]));
    let mut agent = meka_agent::testing::build_test_agent(provider, registry, &store);
    agent.enable_background_for_test(2);
    agent.cells().session_id.set(id);
    let (sender, mut receiver) = Sink::channel();
    let agent = agent.with_runs_for_test(Arc::new(SessionRuns::new(
        sender,
        store.clone(),
        WeakRuntime::gone_for_test(),
    )));
    // A session that answers the slot and is gone before the run reaches it.
    tokio::spawn(async move {
        while let Some(report) = receiver.recv().await {
            let Report::Run(request) = report else {
                continue;
            };
            match *request {
                RunRequest::Count { answer } => {
                    if answer.send(0).is_err() {
                        return;
                    }
                }
                RunRequest::Reserve { answer, .. } => {
                    if answer.send(true).is_err() {
                        tracing::debug!("the call stopped waiting for its slot");
                    }
                    return;
                }
                RunRequest::Withdraw { .. }
                | RunRequest::Detach(_)
                | RunRequest::Cancel { .. }
                | RunRequest::CancelEvery { .. }
                | RunRequest::HoldEndsForTest(_) => {}
            }
        }
    });
    let mut conversation = Conversation::new();
    agent
        .run_turn(
            &mut conversation,
            meka_agent::TurnInput::from_parts("build it".to_string(), Vec::new()).expect("words"),
            meka_agent::TurnCancellation::new(),
        )
        .await
        .expect("the turn ends");
    let tasks = store
        .background_store()
        .list_background_tasks(id)
        .await
        .expect("the tasks");
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0].status, TaskStatus::Interrupted);
}

/// A call a closed session can start nothing for is refused in words that say the session is no
/// longer open, never that its ceiling is full.
#[tokio::test(start_paused = true)]
async fn a_call_sent_away_on_a_closed_session_is_told_the_session_is_not_open() {
    let run = Build::new(true);
    let session = Setup::new(vec![sent_away("c1", "build"), text_round("noted")])
        .tools(vec![run.detachable()])
        .with_background()
        .open()
        .await;
    within(session.handle.release(Undelivered::Stay))
        .await
        .expect("released");
    let mut conversation = Conversation::new();
    session
        .agent
        .run_turn(
            &mut conversation,
            meka_agent::TurnInput::from_parts("build it".to_string(), Vec::new()).expect("words"),
            meka_agent::TurnCancellation::new(),
        )
        .await
        .expect("the turn ends");
    let said: Vec<String> = conversation
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => {
                Some(ContentBlock::tool_result_text_content(content))
            }
            _ => None,
        })
        .collect();
    assert_eq!(said, vec![
        "Tool error: the session is no longer open here".to_string()
    ]);
}

// The door.

/// The installation and runtime of the door's tests: background runs on, each session given
/// `tools`.
async fn door(
    install: &Install,
    scripts: &Arc<Scripts>,
    tools: Vec<Arc<dyn meka_tools::Tool>>,
) -> Runtime {
    install
        .open_with_tools(scripts, Serves::Held, settings(), tools)
        .await
        .runtime
}

/// A session of `runtime`, stored and opened again on a script whose first turn sends `build`'s
/// call away: its handle and the task its turn started.
async fn with_a_run(
    install: &Install,
    scripts: &Arc<Scripts>,
    runtime: &Runtime,
) -> (crate::handle::SessionHandle, Uuid, String) {
    let id = stored(install, runtime).await;
    scripts.give(id, vec![sent_away("c1", "build"), text_round("started")]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "build it").await;
    let tasks = within(runtime.tasks().list(TaskFilter {
        session: Some(id),
        status: Some(TaskStatus::Running),
    }))
    .await
    .expect("the tasks");
    let task = tasks.first().expect("its run").id.clone();
    (handle, id, task)
}

/// A cancel of a task that runs here stops its run; one of a task that has finished says so, and
/// is no refusal; one of a task whose session is dormant here records it, with nothing to stop;
/// one of no task is refused.
#[tokio::test(start_paused = true)]
async fn a_cancel_answers_by_where_its_task_is() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let run = Build::new(true);
    let runtime = door(&install, &scripts, vec![run.detachable()]).await;
    let (_handle, id, task) = with_a_run(&install, &scripts, &runtime).await;
    within(run.reached.notified()).await;

    let tasks = runtime.tasks();
    let canceled = within(tasks.cancel(&task)).await.expect("canceled");
    assert!(matches!(canceled, Canceled::Stopping(_)), "{canceled:?}");
    within(run.stopped.notified()).await;
    let again = within(tasks.cancel(&task)).await.expect("no refusal");
    assert!(matches!(again, Canceled::Finished(_)), "{again:?}");
    let shown = within(tasks.resolve(&task[..8], Some(id)))
        .await
        .expect("found");
    assert_eq!(shown.status, TaskStatus::Canceled);

    let dormant = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let left = meka_store::background::testing::task_fixture(&store, dormant, "left running").await;
    let recorded = within(tasks.cancel(&left.id)).await.expect("recorded");
    assert!(matches!(recorded, Canceled::Recorded(_)), "{recorded:?}");
    assert_eq!(row(&store, &left.id).await.status, TaskStatus::Canceled);

    assert!(matches!(
        within(tasks.cancel("no such task")).await,
        Err(MekaError::TaskNotFound { .. })
    ));
}

/// A prefix that begins no task of the session's names none, and neither does a blank one,
/// which every id begins: an unset variable must not reach the only task running and stop it.
#[tokio::test(start_paused = true)]
async fn a_prefix_that_begins_no_task_or_is_blank_names_none_and_stops_nothing() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = door(&install, &scripts, Vec::new()).await;
    let session = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let task = meka_store::background::testing::task_fixture(&store, session, "sleep 600").await;
    let tasks = runtime.tasks();

    let error = within(tasks.resolve("", Some(session)))
        .await
        .expect_err("an empty prefix names no task");
    assert!(
        error.to_string().contains("no background task"),
        "it must read as a miss, not as an ambiguity: {error}"
    );
    assert!(
        within(tasks.resolve("deadbeef", Some(session)))
            .await
            .is_err()
    );
    assert_eq!(
        row(&store, &task.id).await.status,
        TaskStatus::Running,
        "and the task must still be running"
    );
}

/// A prefix names a task among one session's when the caller names the session, as the screen
/// does, and among every session's when it names none, as `meka task show` does: another
/// session's task is a miss inside one, found across all of them.
#[tokio::test(start_paused = true)]
async fn a_task_prefix_resolves_in_its_session_or_across_every_session() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = door(&install, &scripts, Vec::new()).await;
    let mine = stored(&install, &runtime).await;
    let theirs = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let task = meka_store::background::testing::task_fixture(&store, theirs, "sleep 600").await;
    let tasks = runtime.tasks();

    assert!(
        matches!(
            within(tasks.resolve(&task.id[..8], Some(mine))).await,
            Err(MekaError::TaskNotFound { .. })
        ),
        "another session's task is no task of this one"
    );
    let found = within(tasks.resolve(&task.id[..8], None))
        .await
        .expect("found across every session");
    assert_eq!((found.id, found.session_id), (task.id.clone(), theirs));
    let found = within(tasks.resolve(&task.id[..8], Some(theirs)))
        .await
        .expect("found in its own session");
    assert_eq!(found.id, task.id);
}

/// A cancel through the session tells the record as canceled by the time it is answered, though
/// the run, which ignores its stop, has not ended.
#[tokio::test(start_paused = true)]
async fn a_cancel_through_its_session_tells_the_record_as_it_is_answered() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let run = Build::new(false);
    let runtime = door(&install, &scripts, vec![run.detachable()]).await;
    let (handle, _id, task) = with_a_run(&install, &scripts, &runtime).await;
    within(run.reached.notified()).await;
    let mut events = watch(&handle).await;

    let canceled = within(runtime.tasks().cancel(&task))
        .await
        .expect("canceled");
    assert!(matches!(canceled, Canceled::Stopping(_)), "{canceled:?}");
    let told: Vec<TaskStatus> = told_of(&waiting(&mut events), &task)
        .iter()
        .map(|task| task.status)
        .collect();
    assert_eq!(told, vec![TaskStatus::Canceled]);
}

/// A cancel of every task of a session resident here records its run and the rows of it that
/// nothing here runs, and counts both.
#[tokio::test(start_paused = true)]
async fn a_cancel_of_every_task_records_the_rows_its_session_does_not_run() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let run = Build::new(true);
    let runtime = door(&install, &scripts, vec![run.detachable()]).await;
    let (_handle, id, task) = with_a_run(&install, &scripts, &runtime).await;
    within(run.reached.notified()).await;
    let store = runtime.store_for_test();
    let left = meka_store::background::testing::task_fixture(&store, id, "left running").await;

    let canceled = within(runtime.tasks().cancel_every(id))
        .await
        .expect("canceled");
    assert_eq!(canceled, 2);
    assert_eq!(row(&store, &task).await.status, TaskStatus::Canceled);
    assert_eq!(row(&store, &left.id).await.status, TaskStatus::Canceled);
}

/// A cancel of every task of a session dormant here records its running rows, and counts them.
#[tokio::test(start_paused = true)]
async fn a_cancel_of_every_task_of_a_dormant_session_records_its_rows() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = door(&install, &scripts, Vec::new()).await;
    let dormant = stored(&install, &runtime).await;
    let store = runtime.store_for_test();
    let left = meka_store::background::testing::task_fixture(&store, dormant, "left running").await;

    let canceled = within(runtime.tasks().cancel_every(dormant))
        .await
        .expect("canceled");
    assert_eq!(canceled, 1);
    assert_eq!(row(&store, &left.id).await.status, TaskStatus::Canceled);
}

/// A cancel sent right behind a release is answered from what the close recorded: finished, never
/// that the session closed.
#[tokio::test(start_paused = true)]
async fn a_cancel_sent_right_behind_a_release_is_answered_finished() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let run = Build::new(true);
    let runtime = door(&install, &scripts, vec![run.detachable()]).await;
    let (handle, _id, task) = with_a_run(&install, &scripts, &runtime).await;
    within(run.reached.notified()).await;

    let released = handle.release(Undelivered::Stay);
    let canceled = runtime.tasks().cancel(&task);
    let canceled = within(canceled).await.expect("answered");
    assert!(matches!(canceled, Canceled::Finished(_)), "{canceled:?}");
    within(released).await.expect("released");
}

/// A cancel whose session closes with it unread is answered from the row, never that the session
/// closed.
#[tokio::test(start_paused = true)]
async fn a_cancel_its_session_closes_under_is_answered_from_the_row() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = door(&install, &scripts, Vec::new()).await;
    let id = stored(&install, &runtime).await;
    let handle = runtime.session(id);
    within(handle.status()).await.expect("resident");
    // A row of the session's that nothing here runs, written once it is open, which its release
    // leaves as it is.
    let store = runtime.store_for_test();
    let left = meka_store::background::testing::task_fixture(&store, id, "left running").await;

    let go_on = handle.stall_for_test();
    let released = handle.release(Undelivered::Stay);
    let canceled = runtime.tasks().cancel(&left.id);
    // The clock moves only once the cancel has read the row and put its command behind the
    // release, which the session takes and closes on, the cancel unread.
    tokio::time::sleep(Duration::from_millis(1)).await;
    drop(go_on);
    within(released).await.expect("released");
    let canceled = within(canceled).await.expect("answered from the row");
    assert!(matches!(canceled, Canceled::Recorded(_)), "{canceled:?}");
    assert_eq!(row(&store, &left.id).await.status, TaskStatus::Canceled);
}

/// Every session's runs are stopped and counted; a cancel of every task of one session counts what
/// it recorded.
#[tokio::test(start_paused = true)]
async fn every_run_is_stopped_and_counted() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let run = Build::new(true);
    let runtime = door(&install, &scripts, vec![run.detachable()]).await;
    let (_first, first, _) = with_a_run(&install, &scripts, &runtime).await;
    let (_second, ..) = with_a_run(&install, &scripts, &runtime).await;

    assert_eq!(
        within(runtime.stop_every_background_task())
            .await
            .expect("stopped"),
        2
    );
    assert_eq!(
        within(runtime.tasks().cancel_every(first))
            .await
            .expect("canceled"),
        0,
        "nothing of it runs any more"
    );
}

/// A shutdown ends a session whose turn and whose run both ignore their stops within its one
/// grace: the run waits out the same grace as the turn, not one of its own after it.
#[tokio::test(start_paused = true)]
async fn a_shutdown_ends_a_session_whose_turn_and_run_ignore_their_stops_within_its_grace() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let run = Build::new(false);
    let gate = Arc::new(Gate {
        reached: Arc::new(Notify::new()),
        open: Arc::new(Notify::new()),
    });
    let runtime = door(&install, &scripts, vec![
        run.detachable(),
        Arc::clone(&gate) as Arc<dyn meka_tools::Tool>,
    ])
    .await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![
        sent_away("c1", "build"),
        text_round("started"),
        tool_round(vec![call("g1", "gate", serde_json::json!({}))]),
        text_round("never"),
    ]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "build it").await;
    within(run.reached.notified()).await;
    within(handle.start(says("pass the gate")))
        .await
        .expect("admitted");
    within(gate.reached.notified()).await;
    let tasks = within(runtime.tasks().list(TaskFilter {
        session: Some(id),
        status: None,
    }))
    .await
    .expect("the tasks");

    let report = runtime.shutdown().await;
    assert!(report.aborted.is_empty(), "{:?}", report.aborted);
    assert_eq!(report.released.len(), 1);
    let store = install.store_again().await;
    assert_eq!(
        row(&store, &tasks[0].id).await.status,
        TaskStatus::Interrupted
    );
}

// Sub-agents.

/// A call of `agent_spawn` saying `prompt`, in the background when `background`.
pub(crate) fn spawning(id: &str, prompt: &str, background: bool) -> Vec<MockEvent> {
    call(
        id,
        "agent_spawn",
        serde_json::json!({"prompt": prompt, "background": background}),
    )
}

/// A call of `agent_followup` on `child` saying `prompt`, in the background when `background`.
fn following_up(id: &str, child: Uuid, prompt: &str, background: bool) -> Vec<MockEvent> {
    call(
        id,
        "agent_followup",
        serde_json::json!({"id": child.to_string(), "prompt": prompt, "background": background}),
    )
}

/// A root session of `runtime`, stored and opened again on `rounds`: its handle and its id. Opened
/// ahead of any child's script, which a session given none would take.
pub(crate) async fn a_root(
    install: &Install,
    scripts: &Arc<Scripts>,
    runtime: &Runtime,
    rounds: Vec<Vec<MockEvent>>,
) -> (SessionHandle, Uuid) {
    let (handle, id, _) =
        a_root_opened(install, scripts, runtime, OpenOptions::default(), rounds).await;
    (handle, id)
}

/// [`a_root`], opened again as `options` asks (at a level, in a workspace, reading beyond it), and
/// the script it runs on.
pub(crate) async fn a_root_opened(
    install: &Install,
    scripts: &Arc<Scripts>,
    runtime: &Runtime,
    options: OpenOptions,
    rounds: Vec<Vec<MockEvent>>,
) -> (SessionHandle, Uuid, Arc<MockProvider>) {
    let id = stored(install, runtime).await;
    let script = scripts.give(id, rounds);
    let handle = runtime.session_with(id, options);
    within(handle.status()).await.expect("resident");
    (handle, id, script)
}

/// A sub-agent of `parent` that was spawned before and is dormant, at the read level: the id a
/// script can follow up on.
async fn a_child_of(install: &Install, runtime: &Runtime, parent: Uuid) -> Uuid {
    let spec = meka_tools::subagent::testing::bare_spec_for_test(
        meka_base::permission::Permission::Read,
        vec![meka_base::permission::Permission::Read],
        meka_base::config::MemoryAccess::None,
    );
    let (child, lock) = runtime
        .store_for_test()
        .create_child_session_for_test(
            parent,
            Some(install.work()),
            Vec::new(),
            Some(serde_json::to_string(&spec).expect("the spec")),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's row");
    drop(lock);
    child
}

/// [`a_root_opened`] on a wire that delivers a deferred tool by `delivery`.
async fn a_root_delivering(
    install: &Install,
    scripts: &Arc<Scripts>,
    runtime: &Runtime,
    options: OpenOptions,
    delivery: meka_provider::DeferredToolDelivery,
    rounds: Vec<Vec<MockEvent>>,
) -> (SessionHandle, Uuid, Arc<MockProvider>) {
    let id = stored(install, runtime).await;
    let script = scripts.give_delivering(id, delivery, rounds);
    let handle = runtime.session_with(id, options);
    within(handle.status()).await.expect("resident");
    (handle, id, script)
}

/// The children told among `seen`: each start and end, in order.
fn children_told(seen: &[Arc<Event>]) -> Vec<ChildEvent> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Child(child) => Some(child.clone()),
            _ => None,
        })
        .collect()
}

/// Where among `seen` the first event `found` says is.
fn where_is(seen: &[Arc<Event>], found: impl Fn(&Event) -> bool) -> usize {
    seen.iter()
        .position(|event| found(event))
        .expect("the event was seen")
}

/// A sub-agent spawned inside a call runs its one turn as a session of its own, recorded as its
/// parent's, and the call reports what it said; its parent is told of its start and its end.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_spawned_inside_a_call_runs_as_a_session_of_its_own() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("found it")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;

    let told = children_told(&seen);
    let [
        ChildEvent::Started {
            child,
            call,
            background,
        },
        ChildEvent::Ended { child: ended },
    ] = told.as_slice()
    else {
        panic!("a start and an end: {told:?}");
    };
    assert_eq!(call, "s1");
    assert!(!background);
    assert_eq!(child, ended);
    assert!(
        results_of(&seen)
            .iter()
            .any(|result| result.contains("found it")),
        "{:?}",
        results_of(&seen)
    );
    let store = runtime.store_for_test();
    let (turns, _) = store
        .turn_store()
        .list_turns(*child, 10, None)
        .await
        .expect("its turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].source, TurnSource::Parent);
    assert_eq!(
        store
            .spawn_terms(*child)
            .await
            .expect("read")
            .and_then(|terms| terms.parent),
        Some(root_id)
    );
    assert!(lock_is_free(&store, *child).await);
}

/// A spawn whose sub-agent's session is gone before it is opened on what was built, as a shutdown
/// aborts it, leaves no row: what `agent_list` would advertise and `agent_followup` resume never
/// ran a turn.
#[tokio::test(start_paused = true)]
async fn a_spawn_whose_sub_agent_s_session_is_gone_before_it_opens_leaves_no_row() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let built = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        built: Some(Arc::clone(&built)),
        ..ChildHolds::default()
    });
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    within(built.reached.notified()).await;
    let store = runtime.store_for_test();
    let [child] = crate::session::tree_ids(&store, root_id)
        .await
        .into_iter()
        .filter(|id| *id != root_id)
        .collect::<Vec<_>>()[..]
    else {
        panic!("one sub-agent's row is written");
    };
    assert!(runtime.is_registered(child), "its place is taken");
    runtime.abort_for_test(child);

    built.open.notify_one();
    until_ended(&mut events).await;
    assert!(
        !store.session_exists(child).await.expect("reads"),
        "the row of a sub-agent that never ran stays"
    );
}

/// A spawn rolled back at its handoff was told created as its session's parts were made, so it is
/// told deleted as its row goes, ahead of its release: a reader of the process stream is left
/// holding no session that does not exist.
#[tokio::test(start_paused = true)]
async fn a_spawn_rolled_back_at_its_handoff_is_told_deleted_after_it_was_told_created() {
    use crate::stream::ProcessEvent;
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let built = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        built: Some(Arc::clone(&built)),
        ..ChildHolds::default()
    });
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let mut events = watch(&root).await;
    let mut stream = runtime.subscribe(ReadFrom::Now);
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    within(built.reached.notified()).await;
    let store = runtime.store_for_test();
    let [child] = crate::session::tree_ids(&store, root_id)
        .await
        .into_iter()
        .filter(|id| *id != root_id)
        .collect::<Vec<_>>()[..]
    else {
        panic!("one sub-agent's row is written");
    };
    // Its place is read here, which indexes it by its id: the abort finds it by that.
    assert!(runtime.is_registered(child), "its place is taken");
    runtime.abort_for_test(child);
    built.open.notify_one();
    until_ended(&mut events).await;
    assert!(!store.session_exists(child).await.expect("reads"));

    let mut told = Vec::new();
    while let Some(Some(published)) = stream.next().now_or_never() {
        told.push(published.event);
    }
    let of_the_child: Vec<&str> = told
        .iter()
        .filter_map(|event| match &**event {
            ProcessEvent::SessionCreated(record) if record.id() == Some(child) => Some("created"),
            ProcessEvent::Resident { id, .. } if *id == child => Some("resident"),
            ProcessEvent::SessionDeleted { id } if *id == child => Some("deleted"),
            ProcessEvent::Released { id, .. } if *id == child => Some("released"),
            _ => None,
        })
        .collect();
    assert_eq!(
        of_the_child,
        ["created", "resident", "deleted", "released"],
        "{told:?}"
    );
}

/// A spawn whose call's future is dropped inside the write of its row, as the turn running the
/// call being aborted drops it, leaves no row: the store finishes a write whoever waits for it,
/// and the row is taken back behind it. Told to nobody: it was not told created.
#[tokio::test(start_paused = true)]
async fn a_spawn_whose_call_is_dropped_inside_the_write_of_its_row_leaves_no_row() {
    use crate::stream::ProcessEvent;
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let written = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        written: Some(Arc::clone(&written)),
        ..ChildHolds::default()
    });
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let mut events = watch(&root).await;
    let mut stream = runtime.subscribe(ReadFrom::Now);
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    within(written.reached.notified()).await;
    let store = runtime.store_for_test();
    let [child] = crate::session::tree_ids(&store, root_id)
        .await
        .into_iter()
        .filter(|id| *id != root_id)
        .collect::<Vec<_>>()[..]
    else {
        panic!("one sub-agent's row is written");
    };

    root.abort_turn_for_test();
    until_ended(&mut events).await;
    // Taken back on a task of its own, which the dropped call does not wait for.
    for _ in 0..100 {
        if !store.session_exists(child).await.expect("reads") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        !store.session_exists(child).await.expect("reads"),
        "the row is taken back"
    );
    assert!(lock_is_free(&store, child).await);
    assert!(!runtime.is_registered(child), "its place is given up");

    let mut told = Vec::new();
    while let Some(Some(published)) = stream.next().now_or_never() {
        told.push(published.event);
    }
    assert!(
        !told.iter().any(|event| match &**event {
            ProcessEvent::SessionCreated(record) => record.id() == Some(child),
            ProcessEvent::SessionDeleted { id } => *id == child,
            _ => false,
        }),
        "{told:?}"
    );
}

/// A spawn whose call's future is dropped between its row's write and its handoff, as the turn
/// running the call being aborted drops it, leaves no row: no step of it fails and no handoff
/// runs, and a row left there is a sub-agent with no turn. Told to nobody: it was not told
/// created.
#[tokio::test(start_paused = true)]
async fn a_spawn_whose_call_is_dropped_before_its_handoff_leaves_no_row() {
    use crate::stream::ProcessEvent;
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let built = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        built: Some(Arc::clone(&built)),
        ..ChildHolds::default()
    });
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let mut events = watch(&root).await;
    let mut stream = runtime.subscribe(ReadFrom::Now);
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    within(built.reached.notified()).await;
    let store = runtime.store_for_test();
    let [child] = crate::session::tree_ids(&store, root_id)
        .await
        .into_iter()
        .filter(|id| *id != root_id)
        .collect::<Vec<_>>()[..]
    else {
        panic!("one sub-agent's row is written");
    };

    root.abort_turn_for_test();
    until_ended(&mut events).await;
    // Taken back on a task of its own, which the dropped call does not wait for.
    for _ in 0..100 {
        if !store.session_exists(child).await.expect("reads") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        !store.session_exists(child).await.expect("reads"),
        "the row is taken back"
    );
    assert!(lock_is_free(&store, child).await);
    assert!(!runtime.is_registered(child), "its place is given up");

    let mut told = Vec::new();
    while let Some(Some(published)) = stream.next().now_or_never() {
        told.push(published.event);
    }
    assert!(
        !told.iter().any(|event| match &**event {
            ProcessEvent::SessionCreated(record) => record.id() == Some(child),
            ProcessEvent::SessionDeleted { id } => *id == child,
            _ => false,
        }),
        "{told:?}"
    );
}

/// A reply that streams its start and holds the rest until `gate`, ending at once on a stop.
pub(crate) fn held_until(gate: &tokio_util::sync::CancellationToken) -> Vec<MockEvent> {
    vec![
        MockEvent::Text {
            text: "working".to_string(),
        },
        MockEvent::Hold { gate: gate.clone() },
        MockEvent::MessageEnd {
            stop_reason: meka_provider::mock::MockStopReason::EndTurn,
        },
    ]
}

/// `round`, held before anything of it streams until `gate`, ending at once on a stop.
fn held_before(
    gate: &tokio_util::sync::CancellationToken,
    round: Vec<MockEvent>,
) -> Vec<MockEvent> {
    let mut held = vec![MockEvent::Hold { gate: gate.clone() }];
    held.extend(round);
    held
}

/// A reply that takes its time and that no stop cuts short.
fn stalled_for_a_minute() -> Vec<MockEvent> {
    vec![
        MockEvent::Text {
            text: "working".to_string(),
        },
        MockEvent::Stall { ms: 60_000 },
        MockEvent::MessageEnd {
            stop_reason: meka_provider::mock::MockStopReason::EndTurn,
        },
    ]
}

/// The sub-agent `events` is told next started.
pub(crate) async fn started_child(events: &mut Subscription) -> Uuid {
    loop {
        if let Event::Child(ChildEvent::Started { child, .. }) = &*next(events).await.event {
            return *child;
        }
    }
}

/// What `events` is told up to the end of the sub-agent `child`, that end included.
async fn until_child_ended(events: &mut Subscription, child: Uuid) -> Vec<Arc<Event>> {
    let mut seen = Vec::new();
    loop {
        let event = next(events).await.event;
        let ended =
            matches!(&*event, Event::Child(ChildEvent::Ended { child: ended }) if *ended == child);
        seen.push(event);
        if ended {
            return seen;
        }
    }
}

/// The latest turn of session `id` as its row records it.
async fn last_turn_of(runtime: &Runtime, id: Uuid) -> meka_base::turn::TurnRecord {
    let (turns, _) = runtime
        .store_for_test()
        .turn_store()
        .list_turns(id, 10, None)
        .await
        .expect("its turns");
    turns.into_iter().next().expect("a turn")
}

/// Whether `event` is a turn's end.
fn is_turn_end(event: &Event) -> bool {
    matches!(event, Event::Turn(TurnEvent::Ended(_)))
}

/// A sub-agent whose call runs inside its parent's turn tells its end before that turn's end: its
/// end is in its parent's channel before the call returns, and the parent takes the channel at
/// the turn's end, though it hears its children nowhere else meanwhile.
#[tokio::test(start_paused = true)]
async fn an_inline_sub_agent_s_end_is_told_before_its_parent_s_turn_s_end() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let answered = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        answered: Some(Arc::clone(&answered)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("found it")]);
    let mut events = watch(&root).await;
    let _heard_at_the_end = root.hold_children_for_test();
    within(root.start(says("delegate")))
        .await
        .expect("admitted");

    // The sub-agent waits once it has answered the call: what it tells after that comes too late.
    within(answered.reached.notified()).await;
    let (seen, _) = until_ended(&mut events).await;
    answered.open.notify_one();
    let ended = seen
        .iter()
        .position(|event| matches!(&**event, Event::Child(ChildEvent::Ended { .. })));
    assert!(
        ended.is_some_and(|ended| ended < where_is(&seen, is_turn_end)),
        "the sub-agent's end comes before the turn's: {:?}",
        children_told(&seen)
    );
}

/// An observer of a sub-agent's session that would answer its prompts, show its elicitations,
/// serve its files or keep it loaded is refused as not drivable; one that only watches is not.
#[tokio::test(start_paused = true)]
async fn an_observer_of_a_sub_agent_that_does_more_than_watch_is_refused_as_not_drivable() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    for observer in [
        Observer {
            attends: Some(None),
            ..Observer::default()
        },
        Observer {
            elicits: Some(crate::observer::ElicitationKinds::BOTH),
            ..Observer::default()
        },
        Observer {
            files: Some(Arc::new(NoFiles)),
            ..Observer::default()
        },
        Observer {
            keeps_loaded: true,
            ..Observer::default()
        },
    ] {
        let refused = within(runtime.observe(child, observer)).await;
        let Err(MekaError::SessionNotDrivable(said)) = refused else {
            panic!("refused as not drivable: {refused:?}");
        };
        assert!(said.contains(&child.to_string()), "{said}");
    }
    within(runtime.observe(child, Observer::default()))
        .await
        .expect("a watcher attaches");
    gate.cancel();
    until_ended(&mut events).await;
}

/// A sub-agent at work is not handed out by its id: only its parent drives it.
#[tokio::test(start_paused = true)]
async fn asking_for_a_sub_agent_at_work_is_refused_as_not_drivable() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    let refused = within(runtime.session(child).status()).await;
    let Err(MekaError::SessionNotDrivable(said)) = refused else {
        panic!("refused as not drivable: {refused:?}");
    };
    assert!(said.contains(&root_id.to_string()), "{said}");
    gate.cancel();
    until_ended(&mut events).await;
}

/// An observer of a sub-agent at work sees its turn in flight as it attaches, the turn's end and
/// the session let go after it.
#[tokio::test(start_paused = true)]
async fn observing_a_sub_agent_sees_its_turn() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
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
    let Event::Attached(snapshot) = &*next(&mut watching).await.event else {
        panic!("the snapshot comes first");
    };
    let turn = snapshot.turn.as_ref().expect("its turn is in flight");
    assert_eq!(turn.opening.source, TurnSource::Parent);
    assert_eq!(turn.opening.opened_on, crate::event::OpenedOn::Parent {
        parent: root_id,
        call: Some("s1".to_string()),
    });
    gate.cancel();
    let seen = until_closed(&mut watching).await;
    assert!(seen.iter().any(|event| is_turn_end(event)), "{seen:?}");
    assert!(matches!(
        seen.last().map(|event| &**event),
        Some(Event::Closed)
    ));
    until_ended(&mut events).await;
}

/// An observer of a sub-agent run in the background sees its turn name its parent and the call
/// that started it, after the parent's turn that made the call has ended: no turn waits on the
/// call, but the call started it.
#[tokio::test(start_paused = true)]
async fn observing_a_sub_agent_run_in_the_background_sees_its_turn_name_the_call_that_started_it() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", true)]),
        text_round("spawned"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;

    let mut watching = within(runtime.observe(child, Observer::default()))
        .await
        .expect("attached");
    let Event::Attached(snapshot) = &*next(&mut watching).await.event else {
        panic!("the snapshot comes first");
    };
    let turn = snapshot.turn.as_ref().expect("its turn is in flight");
    assert_eq!(turn.opening.source, TurnSource::Parent);
    assert_eq!(
        turn.opening.opened_on,
        crate::event::OpenedOn::Parent {
            parent: root_id,
            call: Some("s1".to_string()),
        },
        "a sub-agent run in the background names the call that started it"
    );
    gate.cancel();
    let seen = until_closed(&mut watching).await;
    assert!(seen.iter().any(|event| is_turn_end(event)), "{seen:?}");
    until_child_ended(&mut events, child).await;
}

/// A sub-agent's sub-agent is a session of its own: observed, its turn names the sub-agent that
/// spawned it, and that one's call, as its parent. Its turn never opens on the sub-agent's feed,
/// and its session closes as its run ends while the sub-agent's goes on to its own turn's end.
#[tokio::test(start_paused = true)]
async fn observing_a_grandchild_sees_its_turn_name_the_sub_agent_that_spawned_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "delegate further", false)]),
        text_round("done"),
    ])
    .await;
    let spawns = tokio_util::sync::CancellationToken::new();
    let ends = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![
        held_before(
            &spawns,
            tool_round(vec![spawning("s2", "look around", false)]),
        ),
        held_until(&ends),
    ]);
    let looks = tokio_util::sync::CancellationToken::new();
    let grandchild_script = scripts.give_child(vec![held_until(&looks)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    // The sub-agent holds before it spawns, so its feed is watched from before the spawn.
    requests_reach(&child_script, 1).await;
    let mut child_watching = within(runtime.observe(child, Observer::default()))
        .await
        .expect("attached");
    let Event::Attached(child_snapshot) = &*next(&mut child_watching).await.event else {
        panic!("the snapshot comes first");
    };
    let child_turn = child_snapshot
        .turn
        .as_ref()
        .expect("its turn is in flight")
        .opening
        .clone();
    assert_eq!(child_turn.opened_on, crate::event::OpenedOn::Parent {
        parent: root_id,
        call: Some("s1".to_string()),
    });

    spawns.cancel();
    let mut on_the_child = Vec::new();
    let grandchild = loop {
        let event = next(&mut child_watching).await.event;
        on_the_child.push(Arc::clone(&event));
        if let Event::Child(ChildEvent::Started { child: started, .. }) = &*event {
            break *started;
        }
    };
    assert_ne!(grandchild, child);
    requests_reach(&grandchild_script, 1).await;
    let mut grandchild_watching = within(runtime.observe(grandchild, Observer::default()))
        .await
        .expect("the grandchild's own session is observed");
    let Event::Attached(snapshot) = &*next(&mut grandchild_watching).await.event else {
        panic!("the snapshot comes first");
    };
    let turn = snapshot.turn.as_ref().expect("its turn is in flight");
    assert_ne!(turn.opening.turn_id, child_turn.turn_id);
    assert_eq!(turn.opening.source, TurnSource::Parent);
    assert_eq!(
        turn.opening.opened_on,
        crate::event::OpenedOn::Parent {
            parent: child,
            call: Some("s2".to_string()),
        },
        "the grandchild's turn names the sub-agent that spawned it as its parent"
    );

    looks.cancel();
    let seen = until_closed(&mut grandchild_watching).await;
    assert!(seen.iter().any(|event| is_turn_end(event)), "{seen:?}");
    on_the_child.extend(until_child_ended(&mut child_watching, grandchild).await);
    assert!(
        !on_the_child
            .iter()
            .any(|event| matches!(&**event, Event::Turn(TurnEvent::Started(_)))),
        "the grandchild's turn did not open on the sub-agent's feed: {on_the_child:?}"
    );
    assert!(
        !on_the_child
            .iter()
            .any(|event| matches!(&**event, Event::Closed)),
        "the grandchild's session closed, and the sub-agent's stays: {on_the_child:?}"
    );
    ends.cancel();
    let after = until_closed(&mut child_watching).await;
    assert!(
        after.iter().any(|event| matches!(
            &**event,
            Event::Turn(TurnEvent::Ended(closing)) if closing.turn_id == child_turn.turn_id
        )),
        "the sub-agent's own turn ends on its feed after: {after:?}"
    );
    until_ended(&mut events).await;
}

/// With one turn slot, a parent's turn and the sub-agent's turn inside it both run: the
/// sub-agent's runs on its parent's place under the cap.
#[tokio::test(start_paused = true)]
async fn with_one_turn_slot_a_parent_and_its_sub_agent_both_run() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            max_concurrent_turns: Some(1),
            ..settings()
        })
        .await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("found it")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let (seen, closing) = until_ended(&mut events).await;
    assert_eq!(closing.ending.status, TurnStatus::Succeeded);
    assert!(
        results_of(&seen)
            .iter()
            .any(|result| result.contains("found it")),
        "{:?}",
        results_of(&seen)
    );
}

/// An interrupt another process leaves for a sub-agent whose turn runs in the background, its
/// parent idle, cuts the sub-agent's request in flight: its turn is in flight to the process's
/// reads, which reach a sub-agent's session.
#[tokio::test(start_paused = true)]
async fn an_interrupt_left_elsewhere_reaches_a_sub_agent() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", true)]),
        text_round("spawned"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate), text_round("heard")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;

    runtime
        .store_for_test()
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                child,
                meka_base::conversation::InboxClass::Interrupt,
                None,
                "stop that".to_string(),
            )
            .expect("an item"),
        )
        .await
        .expect("left");
    tokio::time::timeout(
        meka_agent::INTERRUPT_POLL_INTERVAL * 10,
        child_script.streams_reach(2),
    )
    .await
    .expect("the sub-agent's request is cut for the interrupt");
    until_child_ended(&mut events, child).await;
}

/// A steer another process leaves for a sub-agent whose turn runs in the background, its parent
/// idle, is taken at the sub-agent's next round boundary, which reads the store, though nothing
/// told the sub-agent's session of it: the request after that round carries it, behind the round's
/// results.
#[tokio::test(start_paused = true)]
async fn a_steer_left_elsewhere_reaches_a_sub_agent_at_its_next_round() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", true)]),
        text_round("spawned"),
    ])
    .await;
    // The sub-agent's first round holds until the steer is written, so the boundary after its
    // tool is the first that can take it.
    let written = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![
        held_before(
            &written,
            tool_round(vec![call(
                "call-0",
                "does_not_exist",
                serde_json::json!({}),
            )]),
        ),
        text_round("heard"),
    ]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;

    runtime
        .store_for_test()
        .inbox_store()
        .enqueue(
            meka_store::inbox::NewInboxItem::from_parts(
                child,
                meka_base::conversation::InboxClass::Steer,
                None,
                "narrow it to 2026".to_string(),
            )
            .expect("an item"),
        )
        .await
        .expect("left");
    written.cancel();
    until_child_ended(&mut events, child).await;
    let requests = child_script.streams();
    assert_eq!(requests.len(), 2, "the tool round and the request after it");
    assert!(
        matches!(
            requests[1]
                .messages
                .last()
                .and_then(|message| message.content.first()),
            Some(ContentBlock::ToolResult { .. })
        ),
        "the results lead the message"
    );
    let blocks = last_user_text_blocks(&requests[1].messages);
    assert_eq!(blocks.len(), 1, "one steer, one block: {blocks:?}");
    assert!(blocks[0].ends_with("]\nnarrow it to 2026"), "{}", blocks[0]);
}

/// A stop of the root's turn stops the turn of the sub-agent inside its call, and both are
/// recorded as stopped.
#[tokio::test(start_paused = true)]
async fn stopping_the_root_stops_the_sub_agent_inside_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    within(root.stop(None)).await.expect("stopped");
    let (_, closing) = until_ended(&mut events).await;
    assert_eq!(closing.ending.status, TurnStatus::Canceled);
    let turn = last_turn_of(&runtime, child).await;
    assert_eq!(turn.status, Some(TurnStatus::Canceled));
    assert_eq!(turn.reason, Some(CancelReason::Parent));
}

/// Stopping for leaving asks the roots alone: a sub-agent's turn in flight under a root's is not
/// counted, and is stopped by its parent's stop.
#[tokio::test(start_paused = true)]
async fn stopping_for_leaving_asks_the_roots_alone_and_a_sub_agent_stops_with_its_parent() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    let asked = within(runtime.stop_for_leaving()).await.expect("asked");
    assert_eq!(asked, 1, "the root's turn alone");
    let (_, closing) = until_ended(&mut events).await;
    assert_eq!(closing.ending.reason, Some(CancelReason::ServerShutdown));
    let turn = last_turn_of(&runtime, child).await;
    assert_eq!(turn.reason, Some(CancelReason::Parent));
}

/// The last turn of a sub-agent whose reply is `reply`, once the call that runs it has gone
/// without its answer, the turn running that call aborted mid-request, and the sub-agent has
/// ended; its lock is free by then.
async fn the_turn_of_a_sub_agent_whose_call_went(
    reply: Vec<MockEvent>,
) -> meka_base::turn::TurnRecord {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let child_script = scripts.give_child(vec![reply]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    root.abort_turn_for_test();
    until_child_ended(&mut events, child).await;
    assert!(lock_is_free(&runtime.store_for_test(), child).await);
    last_turn_of(&runtime, child).await
}

/// A sub-agent whose call's future is dropped, as the turn running it is aborted, does not outlive
/// the call though its turn does not heed its stop: the turn is given up on at once, recorded as
/// stopped by its parent, and the sub-agent closes.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_whose_parent_turn_is_aborted_is_given_up_on_and_closed() {
    let turn = the_turn_of_a_sub_agent_whose_call_went(stalled_for_a_day()).await;
    assert_eq!(
        (turn.status, turn.reason),
        (Some(TurnStatus::Canceled), Some(CancelReason::Parent))
    );
}

/// One whose turn heeds the stop is recorded the same, whichever comes first: the engine closing
/// the turn's row as stopped, or the session giving the turn up.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_that_heeds_its_stop_as_its_call_goes_is_recorded_as_stopped_by_its_parent() {
    let gate = tokio_util::sync::CancellationToken::new();
    let turn = the_turn_of_a_sub_agent_whose_call_went(held_until(&gate)).await;
    assert_eq!(
        (turn.status, turn.reason),
        (Some(TurnStatus::Canceled), Some(CancelReason::Parent))
    );
}

/// A parent let go ends its sub-agent first: the sub-agent's end comes before the parent's
/// `Closed`, though the parent's turn, given up on at its deadline, ended without it.
#[tokio::test(start_paused = true)]
async fn releasing_a_parent_ends_its_sub_agent_before_closed() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let closing = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        closing: Some(Arc::clone(&closing)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let child_script = scripts.give_child(vec![stalled_for_a_minute()]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    let released = root.release_within(Duration::from_secs(5), Undelivered::Stay);
    // Both turns outlive their stops and are given up on at the one deadline; the sub-agent then
    // waits as it begins to close, its end untold.
    within(closing.reached.notified()).await;
    until_ended(&mut events).await;
    closing.open.notify_one();
    let seen = until_closed(&mut events).await;
    within(released).await.expect("released");
    let ended = seen.iter().position(|event| {
        matches!(&**event, Event::Child(ChildEvent::Ended { child: ended }) if *ended == child)
    });
    assert!(
        ended.is_some_and(|ended| ended < seen.len() - 1),
        "the sub-agent's end comes before the parent's close: {seen:?}"
    );
}

/// A sub-agent gives up its lock before the call that ran it returns: while it is held as it
/// begins to close, its lock still held, the call has not returned; a follow-up right after is
/// not refused.
#[tokio::test(start_paused = true)]
async fn a_follow_up_right_after_another_finds_the_sub_agent_s_lock_given_up() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let closing = Arc::new(Held::default());
    let (root, root_id) = a_root(&install, &scripts, &runtime, Vec::new()).await;
    let child = a_child_of(&install, &runtime, root_id).await;
    within(root.release(Undelivered::Stay))
        .await
        .expect("released");
    let root_script = scripts.give(root_id, vec![
        tool_round(vec![following_up("f1", child, "one", false)]),
        tool_round(vec![following_up("f2", child, "two", false)]),
        text_round("done"),
    ]);
    scripts.give(child, vec![text_round("first"), text_round("second")]);
    let root = runtime.session(root_id);
    let mut events = watch(&root).await;
    runtime.hold_children_for_test(ChildHolds {
        closing: Some(Arc::clone(&closing)),
        ..ChildHolds::default()
    });
    within(root.start(says("ask twice")))
        .await
        .expect("admitted");

    within(closing.reached.notified()).await;
    // Everything that can run while it is held runs: the paused clock moves only then.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        root_script.streams().len(),
        1,
        "the call returned while the sub-agent held its lock"
    );
    runtime.hold_children_for_test(ChildHolds::default());
    closing.open.notify_one();
    let (seen, closing_of_the_turn) = until_ended(&mut events).await;
    assert_eq!(closing_of_the_turn.ending.status, TurnStatus::Succeeded);
    let results = results_of(&seen);
    assert!(
        results.iter().any(|result| result.contains("first"))
            && results.iter().any(|result| result.contains("second")),
        "{results:?}"
    );
}

/// The registry is asked before a follow-up takes a sub-agent's lock: one at work here is refused
/// in the words a follow-up on a running worker is refused in, and stays at work and reachable.
#[tokio::test(start_paused = true)]
async fn a_follow_up_on_a_sub_agent_at_work_here_is_refused_before_its_lock() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", true)]),
        text_round("spawned"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    let Err(refused) = runtime.open_child(root_id, Some(child)) else {
        panic!("a sub-agent at work here is refused");
    };
    assert_eq!(
        refused.to_string(),
        crate::children::still_running(child).to_string()
    );
    let mut watching = within(runtime.observe(child, Observer::default()))
        .await
        .expect("still reachable");
    gate.cancel();
    until_closed(&mut watching).await;
}

/// A follow-up on a sub-agent whose rows an edit holds waits for the edit, then runs.
#[tokio::test(start_paused = true)]
async fn a_follow_up_waits_behind_an_edit_of_its_sub_agent() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, Vec::new()).await;
    let child = a_child_of(&install, &runtime, root_id).await;
    within(root.release(Undelivered::Stay))
        .await
        .expect("released");
    let root_script = scripts.give(root_id, vec![
        tool_round(vec![following_up("f1", child, "one", false)]),
        text_round("done"),
    ]);
    scripts.give(child, vec![text_round("first")]);
    let edit = tokio::spawn(std::future::pending::<()>());
    let Ok(crate::process::Route::Claimed(mut claim)) =
        runtime.route(child, &edit.abort_handle(), |handle: &SessionHandle| {
            handle.status()
        })
    else {
        panic!("claimed");
    };
    let store = runtime.store_for_test();
    claim.hold(store.lock_session(child).expect("the lock"));
    let root = runtime.session(root_id);
    let mut events = watch(&root).await;
    within(root.start(says("ask"))).await.expect("admitted");
    requests_reach(&root_script, 1).await;

    // Everything that can run while the edit holds the rows runs: the paused clock moves only
    // then.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(root_script.streams().len(), 1, "the follow-up waits");
    drop(claim);
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        results_of(&seen)
            .iter()
            .any(|result| result.contains("first")),
        "{:?}",
        results_of(&seen)
    );
}

/// A call of `file_write`, which the read level asks to be approved when approvals are on.
fn writing(id: &str) -> Vec<MockEvent> {
    call(
        id,
        "file_write",
        serde_json::json!({"path": "notes.txt", "content": "noted"}),
    )
}

/// An observer that attends approvals and never lets one expire.
fn attending() -> Observer {
    Observer {
        attends: Some(None),
        ..Observer::default()
    }
}

/// The prompts opened among `seen`.
fn opened(seen: &[Arc<Event>]) -> Vec<crate::event::Prompt> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Prompt(PromptEvent::Opened(prompt)) => Some(prompt.clone()),
            _ => None,
        })
        .collect()
}

/// What `events` is told up to the next prompt opened, that one included.
async fn until_opened(events: &mut Subscription) -> Vec<Arc<Event>> {
    let mut seen = Vec::new();
    loop {
        let event = next(events).await.event;
        let found = matches!(&*event, Event::Prompt(PromptEvent::Opened(_)));
        seen.push(event);
        if found {
            return seen;
        }
    }
}

/// A root at the read level with approvals on, watched by an observer that attends, whose first
/// turn spawns a sub-agent inside its call that writes a file: the root's handle, the
/// subscription, the observer's id and what was told up to the sub-agent's approval prompt.
async fn an_approval_inside_a_call(
    install: &Install,
    scripts: &Arc<Scripts>,
    runtime: &Runtime,
) -> (SessionHandle, Subscription, Vec<Arc<Event>>) {
    let (root, _) = a_root(install, scripts, runtime, vec![
        tool_round(vec![spawning("s1", "write it down", false)]),
        text_round("done"),
    ])
    .await;
    within(root.set(crate::handle::SettingChange::Approvals(true)))
        .await
        .expect("approvals on");
    scripts.give_child(vec![tool_round(vec![writing("w1")]), text_round("denied")]);
    let mut events = within(root.attach(attending())).await.expect("attached");
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let seen = until_opened(&mut events).await;
    (root, events, seen)
}

/// A sub-agent's approval inside its parent's call is its root's prompt of the turn the call
/// runs in, naming the sub-agent.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_s_approval_inside_a_call_is_its_root_s_turn_s_prompt() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, mut events, seen) = an_approval_inside_a_call(&install, &scripts, &runtime).await;
    let child = children_told(&seen)
        .iter()
        .find_map(|told| match told {
            ChildEvent::Started { child, .. } => Some(*child),
            ChildEvent::Ended { .. } => None,
        })
        .expect("the sub-agent started");
    let Event::Turn(TurnEvent::Started(opening)) = &*seen[where_is(&seen, |event| {
        matches!(event, Event::Turn(TurnEvent::Started(_)))
    })] else {
        unreachable!("found by its kind");
    };
    let prompt = opened(&seen).pop().expect("a prompt");
    assert_eq!(prompt.asked_by, child);
    assert_eq!(prompt.turn_id, Some(opening.turn_id));
    let by = events.id();
    within(root.answer(
        by,
        prompt.id,
        crate::event::Answer::Approval(crate::event::ApprovalAnswer::Deny),
    ))
    .await
    .expect("answered");
    until_ended(&mut events).await;
}

/// A sub-agent's question is put once, to its root: one prompt opens for it.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_s_approval_opens_one_prompt_naming_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, mut events, mut seen) =
        an_approval_inside_a_call(&install, &scripts, &runtime).await;
    let prompt = opened(&seen).pop().expect("a prompt");
    assert_eq!(prompt.asked_by, started_of(&seen));
    within(root.answer(
        events.id(),
        prompt.id,
        crate::event::Answer::Approval(crate::event::ApprovalAnswer::Deny),
    ))
    .await
    .expect("answered");
    seen.extend(until_ended(&mut events).await.0);
    let opened = opened(&seen);
    assert_eq!(opened.len(), 1, "{opened:?}");
}

/// A sub-agent detached from its parent's turn asks as its run, not as that turn: its approval
/// names no turn, and is opened and answered after that turn has ended.
#[tokio::test(start_paused = true)]
async fn a_detached_sub_agent_s_approval_names_no_turn_and_outlives_the_turn_that_started_it() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "write it down", true)]),
        text_round("spawned"),
    ])
    .await;
    within(root.set(crate::handle::SettingChange::Approvals(true)))
        .await
        .expect("approvals on");
    let gate = tokio_util::sync::CancellationToken::new();
    scripts.give_child(vec![
        held_before(&gate, tool_round(vec![writing("w1")])),
        text_round("denied"),
    ]);
    let mut events = within(root.attach(attending())).await.expect("attached");
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;

    gate.cancel();
    let seen = until_opened(&mut events).await;
    let prompt = opened(&seen).pop().expect("a prompt");
    assert_eq!(prompt.asked_by, child);
    assert_eq!(prompt.turn_id, None);
    within(root.answer(
        events.id(),
        prompt.id,
        crate::event::Answer::Approval(crate::event::ApprovalAnswer::Deny),
    ))
    .await
    .expect("answered while no turn runs");
    until_child_ended(&mut events, child).await;
}

/// A grandchild's activity shows on its parent's call, in the sub-agent's stream, and not on its
/// root's: the root is shown its own sub-agent's activity alone.
#[tokio::test(start_paused = true)]
async fn a_grandchild_s_activity_is_not_shown_on_its_root() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "delegate further", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![
        tool_round(vec![spawning("s2", "look around", false)]),
        text_round("it looked"),
    ]);
    scripts.give_child(vec![
        tool_round(vec![call(
            "r1",
            "file_read",
            serde_json::json!({"path": "notes.txt"}),
        )]),
        text_round("found nothing"),
    ]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let activity: Vec<String> = seen
        .iter()
        .filter_map(|event| match &**event {
            Event::Part(PartEvent::Delta {
                delta: crate::event::PartDelta::Activity(line),
                ..
            }) => Some(line.clone()),
            _ => None,
        })
        .collect();
    assert!(
        activity.iter().any(|line| line.contains("agent_spawn")),
        "the sub-agent's own activity is shown: {activity:?}"
    );
    assert!(
        !activity.iter().any(|line| line.contains("file_read")),
        "{activity:?}"
    );
}

/// A change of the root's level and of its approvals switch reaches a grandchild's next call:
/// the call the level now asks to be approved is put to the root's observer.
#[tokio::test(start_paused = true)]
async fn a_change_of_the_root_s_level_and_approvals_reaches_a_grandchild_s_next_call() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "delegate further", false)]),
        text_round("done"),
    ])
    .await;
    within(root.set(crate::handle::SettingChange::Level(
        meka_base::permission::Permission::Workspace,
    )))
    .await
    .expect("at the workspace level");
    scripts.give_child(vec![
        tool_round(vec![spawning("s2", "write it down", false)]),
        text_round("it tried"),
    ]);
    let gate = tokio_util::sync::CancellationToken::new();
    let grandchild_script = scripts.give_child(vec![
        held_before(&gate, tool_round(vec![writing("w1")])),
        text_round("denied"),
    ]);
    let mut events = within(root.attach(attending())).await.expect("attached");
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    requests_reach(&grandchild_script, 1).await;

    within(root.set(crate::handle::SettingChange::Level(
        meka_base::permission::Permission::Read,
    )))
    .await
    .expect("at the read level");
    within(root.set(crate::handle::SettingChange::Approvals(true)))
        .await
        .expect("approvals on");
    gate.cancel();
    let seen = until_opened(&mut events).await;
    let prompt = opened(&seen)
        .pop()
        .expect("the grandchild's write is put to the root");
    let child = started_of(&seen);
    assert_ne!(prompt.asked_by, child);
    assert_eq!(
        runtime
            .store_for_test()
            .spawn_terms(prompt.asked_by)
            .await
            .expect("read")
            .and_then(|terms| terms.parent),
        Some(child),
        "asked by the grandchild"
    );
    within(root.answer(
        events.id(),
        prompt.id,
        crate::event::Answer::Approval(crate::event::ApprovalAnswer::Deny),
    ))
    .await
    .expect("answered");
    until_ended(&mut events).await;
}

/// A shutdown leaves a sub-agent to its parent, whose release stops it as its parent's: the
/// shutdown releases the root alone, the root's turn recorded stopped by the shutdown and the
/// sub-agent's by its parent.
#[tokio::test(start_paused = true)]
async fn a_shutdown_stops_a_sub_agent_as_its_parent_s() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    let report = runtime.clone().shutdown().await;
    assert!(report.aborted.is_empty(), "{:?}", report.aborted);
    assert_eq!(report.released.len(), 1, "one session released: {report:?}");
    let store = install.store_again().await;
    let (turns, _) = store
        .turn_store()
        .list_turns(root_id, 10, None)
        .await
        .expect("the root's turns");
    assert_eq!(
        turns[0].reason,
        Some(CancelReason::ServerShutdown),
        "the one released is the root"
    );
    let (turns, _) = store
        .turn_store()
        .list_turns(child, 10, None)
        .await
        .expect("its turns");
    assert_eq!(turns[0].reason, Some(CancelReason::Parent));
}

/// A sub-agent a run drives, at work when its parent is let go, is recorded stopped by its parent:
/// the parent's release reaches it ahead of the stop of the run that holds its call, so what it
/// records is what the release hands it.
#[tokio::test(start_paused = true)]
async fn a_background_sub_agent_let_go_with_its_parent_is_recorded_stopped_by_its_parent() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", true)]),
        text_round("spawned"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;

    within(root.release(Undelivered::Stay))
        .await
        .expect("released");
    let (turns, _) = runtime
        .store_for_test()
        .turn_store()
        .list_turns(child, 10, None)
        .await
        .expect("its turns");
    assert_eq!(turns[0].reason, Some(CancelReason::Parent), "{turns:?}");
}

/// An edit sent to a sub-agent that waits for its turn is not served until the turn is in, and
/// is then refused as a sub-agent at work: a sub-agent takes no command before its one turn.
#[tokio::test(start_paused = true)]
async fn an_edit_sent_to_a_sub_agent_before_its_turn_waits_behind_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let turn = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        turn: Some(Arc::clone(&turn)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("found it")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    within(turn.reached.notified()).await;

    let exported = runtime.catalog().export(child);
    turn.open.notify_one();
    let refused = within(exported).await.map(|_| "an archive");
    assert!(
        matches!(refused, Err(MekaError::SubagentAtWork { id }) if id == child),
        "{refused:?}"
    );
    until_ended(&mut events).await;
}

/// A sub-agent that waits for its turn is ended by a stop of the call that would send it: the
/// turn arrives stopped as its parent's, nothing of it runs, and the sub-agent closes.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_waiting_for_its_turn_is_ended_by_a_stop_of_the_call() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let turn = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        turn: Some(Arc::clone(&turn)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    scripts.give_child(vec![text_round("never")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    within(turn.reached.notified()).await;

    within(root.stop(None)).await.expect("stopped");
    turn.open.notify_one();
    until_child_ended(&mut events, child).await;
    let (_, closing) = until_ended(&mut events).await;
    assert_eq!(closing.ending.status, TurnStatus::Canceled);
    let (turns, _) = runtime
        .store_for_test()
        .turn_store()
        .list_turns(child, 10, None)
        .await
        .expect("its turns");
    assert!(
        turns
            .iter()
            .all(|turn| turn.status == Some(TurnStatus::Canceled)
                && turn.reason == Some(CancelReason::Parent)),
        "{turns:?}"
    );
}

/// A sub-agent that waits for its turn is ended by a shutdown's deadline: the parent's turn,
/// whose call would send the turn, is given up on and the call dropped, and the sub-agent, which
/// hears its turn will never come, lets itself go, so the shutdown ends within its grace.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_waiting_for_its_turn_is_ended_by_a_shutdown_s_deadline() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let turn = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        turn: Some(Arc::clone(&turn)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    scripts.give_child(vec![text_round("never")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    within(turn.reached.notified()).await;

    let report = runtime.clone().shutdown().await;
    assert!(report.aborted.is_empty(), "{:?}", report.aborted);
    let released: Vec<_> = report
        .released
        .iter()
        .map(|session| session.abandoned)
        .collect();
    assert_eq!(released, vec![true], "the root alone, abandoned");
    let seen = until_closed(&mut events).await;
    assert!(
        children_told(&seen).contains(&ChildEvent::Ended { child }),
        "{seen:?}"
    );
}

/// On the process stream, a sub-agent spawned reads as created, resident, its turn, and let go;
/// one followed up the same but for its creation; neither shares a prompt, its questions being its
/// root's; and each is told in its place among its root's own events. The spawned one is found by
/// its start anywhere in its root's turn: the root hears that start on its children's channel,
/// which nothing orders against the question the sub-agent puts to the root on the root's own.
#[tokio::test(start_paused = true)]
async fn the_process_stream_tells_a_sub_agent_s_life_in_order_and_none_of_its_prompts() {
    use crate::stream::ProcessEvent;
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, Vec::new()).await;
    let followed = a_child_of(&install, &runtime, root_id).await;
    within(root.release(Undelivered::Stay))
        .await
        .expect("released");
    scripts.give(root_id, vec![
        tool_round(vec![spawning("s1", "write it down", false)]),
        tool_round(vec![following_up("f1", followed, "again", false)]),
        text_round("done"),
    ]);
    scripts.give(followed, vec![text_round("again")]);
    let root = runtime.session(root_id);
    within(root.set(crate::handle::SettingChange::Approvals(true)))
        .await
        .expect("approvals on");
    scripts.give_child(vec![tool_round(vec![writing("w1")]), text_round("denied")]);
    let mut stream = runtime.subscribe(ReadFrom::Now);
    let mut events = within(root.attach(attending())).await.expect("attached");
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let mut seen = until_opened(&mut events).await;
    let prompt = opened(&seen).pop().expect("a prompt");
    within(root.answer(
        events.id(),
        prompt.id,
        crate::event::Answer::Approval(crate::event::ApprovalAnswer::Deny),
    ))
    .await
    .expect("answered");
    seen.extend(until_ended(&mut events).await.0);
    let spawned = started_of(&seen);

    let mut told = Vec::new();
    loop {
        let event = within(stream.next())
            .await
            .expect("the stream goes on")
            .event;
        let last = matches!(&*event, ProcessEvent::Turn { session, event: TurnEvent::Ended(_), .. } if *session == root_id);
        told.push(event);
        if last {
            break;
        }
    }
    let at = |found: &dyn Fn(&ProcessEvent) -> bool| {
        told.iter()
            .position(|event| found(event))
            .unwrap_or_else(|| panic!("told: {told:?}"))
    };
    let turn_of = |id: Uuid, ended: bool| {
        move |event: &ProcessEvent| {
            matches!(event, ProcessEvent::Turn { session, event: TurnEvent::Ended(_), .. } if *session == id && ended)
                || matches!(event, ProcessEvent::Turn { session, event: TurnEvent::Started(_), .. } if *session == id && !ended)
        }
    };
    let created = at(
        &|event| matches!(event, ProcessEvent::SessionCreated(record) if record.id() == Some(spawned)),
    );
    // The root was resident before the subscription and is not let go meanwhile, so the two told
    // resident are the sub-agents', in turn.
    assert!(
        !told
            .iter()
            .any(|event| matches!(&**event, ProcessEvent::Released { id, .. } if *id == root_id)),
        "{told:?}"
    );
    let residents: Vec<usize> = told
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(&***event, ProcessEvent::Resident { .. }))
        .map(|(at, _)| at)
        .collect();
    let [spawned_resident, followed_resident] = residents[..] else {
        panic!("two told resident: {told:?}");
    };
    let released = |id: Uuid| move |event: &ProcessEvent| matches!(event, ProcessEvent::Released { id: released, .. } if *released == id);
    let child_event = |started: bool, id: Uuid| {
        move |event: &ProcessEvent| match event {
            ProcessEvent::Child { event } => match event {
                ChildEvent::Started { child, .. } => started && *child == id,
                ChildEvent::Ended { child } => !started && *child == id,
            },
            _ => false,
        }
    };
    assert!(at(&turn_of(root_id, false)) < created);
    assert!(created < spawned_resident);
    assert!(spawned_resident < at(&child_event(true, spawned)));
    assert!(spawned_resident < at(&turn_of(spawned, false)));
    assert!(at(&turn_of(spawned, false)) < at(&turn_of(spawned, true)));
    assert!(at(&turn_of(spawned, true)) < at(&released(spawned)));
    assert!(at(&released(spawned)) < at(&child_event(false, spawned)));
    assert!(
        !told.iter().any(|event| matches!(&**event, ProcessEvent::SessionCreated(record) if record.id() == Some(followed))),
        "a follow-up is no creation"
    );
    assert!(at(&child_event(false, spawned)) < followed_resident);
    assert!(followed_resident < at(&child_event(true, followed)));
    assert!(at(&child_event(false, spawned)) < at(&child_event(true, followed)));
    assert!(at(&child_event(true, followed)) < at(&child_event(false, followed)));
    assert!(followed_resident < at(&turn_of(followed, false)));
    assert!(at(&turn_of(followed, false)) < at(&turn_of(followed, true)));
    assert!(at(&turn_of(followed, true)) < at(&released(followed)));
    assert!(at(&released(followed)) < at(&child_event(false, followed)));
    assert!(at(&child_event(false, followed)) < at(&turn_of(root_id, true)));
    let prompts: Vec<Uuid> = told
        .iter()
        .filter_map(|event| match &**event {
            ProcessEvent::Prompt { session, .. } => Some(*session),
            _ => None,
        })
        .collect();
    assert!(
        !prompts.is_empty(),
        "the sub-agent's question is its root's"
    );
    assert!(
        prompts.iter().all(|session| *session == root_id),
        "{prompts:?}"
    );
}

/// The sub-agent the first start among `seen` names.
fn started_of(seen: &[Arc<Event>]) -> Uuid {
    children_told(seen)
        .iter()
        .find_map(|told| match told {
            ChildEvent::Started { child, .. } => Some(*child),
            ChildEvent::Ended { .. } => None,
        })
        .expect("a sub-agent started")
}

// A sub-agent does not outlive the call that runs it, and what else its life holds to.

/// A reply that streams its start and then stalls a day, which no stop cuts short: a turn that
/// does not heed its stop.
fn stalled_for_a_day() -> Vec<MockEvent> {
    vec![
        MockEvent::Text {
            text: "working".to_string(),
        },
        MockEvent::Stall { ms: 86_400_000 },
        MockEvent::MessageEnd {
            stop_reason: meka_provider::mock::MockStopReason::EndTurn,
        },
    ]
}

/// The sub-agent of `root` whose row was written, found by its parent's tree.
async fn the_child_of(runtime: &Runtime, root: Uuid) -> Uuid {
    runtime
        .store_for_test()
        .load_session_tree(root)
        .await
        .expect("the tree")
        .into_iter()
        .map(|row| row.id)
        .find(|id| *id != root)
        .expect("a sub-agent's row")
}

/// A root let go without a grace gives its runs up at their grace: a detached sub-agent whose
/// turn does not heed its stop is given up on with the run that holds its call, ends, and the root
/// closes and gives up its lock.
#[tokio::test(start_paused = true)]
async fn a_detached_sub_agent_that_ignores_its_stop_is_given_up_with_its_parent_s_run() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", true)]),
        text_round("spawned"),
    ])
    .await;
    let child_script = scripts.give_child(vec![stalled_for_a_day()]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;

    let released = root.release(Undelivered::Stay);
    let seen = until_closed(&mut events).await;
    within(released).await.expect("released");
    assert!(
        children_told(&seen).contains(&ChildEvent::Ended { child }),
        "{seen:?}"
    );
    let store = runtime.store_for_test();
    assert!(
        store.lock_session(root_id).is_ok(),
        "the root's lock is free"
    );
    assert!(
        store.lock_session(child).is_ok(),
        "the sub-agent's lock is free"
    );
}

/// A root a client let go, then a shutdown, with a sub-agent inside its call whose turn does not
/// heed its stop: the root's turn is given up on at the shutdown's grace, the sub-agent with it,
/// and both end inside the shutdown's wait, the root told `Closed`, aborted by nothing, the
/// sub-agent's turn row closed.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_that_ignores_its_stop_ends_inside_a_shutdown_after_its_parent_s_release() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let child_script = scripts.give_child(vec![stalled_for_a_day()]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    let released = root.release(Undelivered::Stay);
    let report = runtime.clone().shutdown().await;
    assert!(report.aborted.is_empty(), "{:?}", report.aborted);
    let seen = until_closed(&mut events).await;
    assert!(matches!(
        seen.last().map(|event| &**event),
        Some(Event::Closed)
    ));
    within(released).await.expect("released");
    let (turns, _) = install
        .store_again()
        .await
        .turn_store()
        .list_turns(child, 10, None)
        .await
        .expect("its turns");
    assert!(turns[0].ended_at.is_some(), "{:?}", turns[0]);
}

/// A sub-agent whose call goes without sending its turn, the turn running the call killed, lets
/// itself go: its end told, its place in the registry gone, its lock free.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_whose_call_goes_without_sending_its_turn_lets_itself_go() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let turn = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        turn: Some(Arc::clone(&turn)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    scripts.give_child(vec![text_round("never")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    within(turn.reached.notified()).await;

    root.abort_turn_for_test();
    until_child_ended(&mut events, child).await;
    assert!(!runtime.is_registered(child), "its place is gone");
    assert!(runtime.store_for_test().lock_session(child).is_ok());
}

/// An observer whose attach a sub-agent closes without reading is refused as one that asks once the
/// sub-agent has gone, by its row. The sub-agent here reads no command at all: its call goes
/// before its turn is sent, and it reads its mailbox only once that turn has arrived.
#[tokio::test(start_paused = true)]
async fn an_observer_a_sub_agent_closes_without_reading_is_refused_as_not_running() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let turn = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        turn: Some(Arc::clone(&turn)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    scripts.give_child(vec![text_round("never")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    within(turn.reached.notified()).await;

    let observing = runtime.observe(child, Observer::default());
    root.abort_turn_for_test();
    let refused = within(observing).await.expect_err("it has gone");
    assert!(
        matches!(refused, MekaError::SubagentNotRunning(id) if id == child),
        "{refused:?}"
    );
}

/// A sub-agent gives up its lock before the call that ran it is answered: once it has answered,
/// its lock can be taken.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_gives_up_its_lock_before_its_call_is_answered() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let answered = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        answered: Some(Arc::clone(&answered)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("found it")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;

    within(answered.reached.notified()).await;
    assert!(
        runtime.store_for_test().lock_session(child).is_ok(),
        "the lock is free as the call is answered"
    );
    answered.open.notify_one();
    until_ended(&mut events).await;
}

/// A runtime whose registry is closed, as a shutdown closes it, gives a sub-agent no place.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_is_given_no_place_once_the_registry_is_closed() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (_root, root_id) = a_root(&install, &scripts, &runtime, Vec::new()).await;
    runtime.clone().shutdown().await;
    assert!(matches!(
        runtime.open_child(root_id, None),
        Err(MekaError::Leaving)
    ));
}

/// The registry never hands out a sub-agent's handle as resident, while it hands out its root's.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_s_handle_is_never_handed_out_as_resident() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    assert!(runtime.resident(root_id).is_some());
    assert!(runtime.resident(child).is_none());
    gate.cancel();
    until_ended(&mut events).await;
}

/// A lookup never hands out a sub-agent's handle, while it hands out its root's; the runtime's own
/// read of the tree reaches the sub-agent at work.
#[tokio::test(start_paused = true)]
async fn a_lookup_never_hands_out_a_sub_agent_s_handle() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    assert!(runtime.lookup(root_id).is_some());
    assert!(
        runtime.lookup(child).is_none(),
        "a sub-agent's handle is its parent's to drive"
    );
    let (handle, _) = runtime
        .lookup_in(child, Tree::WithChildren)
        .expect("at work here");
    assert_eq!(handle.id(), Some(child));
    gate.cancel();
    until_ended(&mut events).await;
}

/// A follow-up retires what an earlier holder of the sub-agent left: a turn row left open is
/// closed as failed before the follow-up's turn opens.
#[tokio::test(start_paused = true)]
async fn a_follow_up_retires_the_turn_an_earlier_holder_left_open() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, Vec::new()).await;
    let child = a_child_of(&install, &runtime, root_id).await;
    within(root.release(Undelivered::Stay))
        .await
        .expect("released");
    let store = runtime.store_for_test();
    let left = Uuid::new_v4();
    store
        .turn_store()
        .open_turn(
            child,
            left,
            TurnSource::Parent,
            meka_base::permission::Permission::Read,
            &store.clock().now().to_rfc3339(),
        )
        .await
        .expect("a turn row left open");
    scripts.give(root_id, vec![
        tool_round(vec![following_up("f1", child, "again", false)]),
        text_round("done"),
    ]);
    scripts.give(child, vec![text_round("again")]);
    run_a_turn(&runtime.session(root_id), "ask again").await;

    let retired = store
        .turn_store()
        .get_turn(child, left)
        .await
        .expect("the turns read")
        .expect("the row left open");
    assert_eq!(retired.status, Some(TurnStatus::Failed));
    let (turns, _) = store
        .turn_store()
        .list_turns(child, 10, None)
        .await
        .expect("its turns");
    let new = turns
        .iter()
        .find(|turn| turn.id != left)
        .expect("the follow-up's turn");
    assert!(retired.ended_at.as_deref() <= Some(new.started_at.as_str()));
}

/// A sub-agent is never let go for idleness: one held before its turn arrives stays past the idle
/// time, and runs its turn once the hold opens.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_is_never_let_go_for_idleness() {
    let install = Install::new();
    let scripts = Scripts::new();
    let idle_for = Duration::from_secs(10);
    let runtime = install
        .runtime_with(&scripts, RuntimeSettings {
            idle_release: Some(idle_for),
            ..settings()
        })
        .await;
    let turn = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        turn: Some(Arc::clone(&turn)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("found it")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    within(turn.reached.notified()).await;

    // The idle time is the subject: it is let pass.
    tokio::time::sleep(idle_for * 6).await;
    assert!(runtime.is_registered(child), "the sub-agent stays");
    turn.open.notify_one();
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        results_of(&seen)
            .iter()
            .any(|result| result.contains("found it")),
        "{:?}",
        results_of(&seen)
    );
}

/// A session says how many of its children are at work, on `Live`, in its status and in a late
/// observer's snapshot, while one is and once it has ended.
#[tokio::test(start_paused = true)]
async fn a_session_says_which_of_its_children_are_at_work() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;

    assert_eq!(root.live().children_at_work, 1);
    let status = within(root.status()).await.expect("its status");
    assert_eq!(status.children_at_work, 1);
    let (_late, snapshot) = attach(&root, Observer::default()).await;
    assert_eq!(snapshot.children_at_work, vec![child]);
    gate.cancel();
    until_child_ended(&mut events, child).await;
    assert_eq!(root.live().children_at_work, 0);
    let status = within(root.status()).await.expect("its status");
    assert_eq!(status.children_at_work, 0);
    let (_late, snapshot) = attach(&root, Observer::default()).await;
    assert!(snapshot.children_at_work.is_empty());
    until_ended(&mut events).await;
}

/// A sub-agent's stream closes as its parent's does: at a shutdown, an observer of a sub-agent at
/// work is told `Closed(ShutDown)`.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_s_stream_closes_as_its_parent_s_at_a_shutdown() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let child_script = scripts.give_child(vec![stalled_for_a_day()]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;
    let mut watching = within(runtime.observe(child, Observer::default()))
        .await
        .expect("attached");

    let report = runtime.clone().shutdown().await;
    assert!(report.aborted.is_empty(), "{:?}", report.aborted);
    let seen = until_closed(&mut watching).await;
    assert!(
        matches!(seen.last().map(|event| &**event), Some(Event::Closed)),
        "{:?}",
        seen.last()
    );
}

/// A sub-agent that starts while its parent closes is released at once, as its parent closes: its
/// stream closes as its parent's does.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_that_starts_as_its_parent_closes_closes_as_its_parent_does() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let child_script = scripts.give_child(vec![stalled_for_a_day()]);
    let heard_at_the_end = root.hold_children_for_test();
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    requests_reach(&child_script, 1).await;
    let child = the_child_of(&runtime, root_id).await;
    let mut watching = within(runtime.observe(child, Observer::default()))
        .await
        .expect("attached");

    // The parent closes before it has heard its child start, and hears it then.
    let mut live = root.watch_live();
    let released = root.release_within(Duration::from_secs(5), Undelivered::Stay);
    within(live.wait_for(|live| live.state == SessionState::Closing))
        .await
        .expect("closing");
    drop(heard_at_the_end);
    let seen = until_closed(&mut watching).await;
    within(released).await.expect("released");
    assert!(
        matches!(seen.last().map(|event| &**event), Some(Event::Closed)),
        "{:?}",
        seen.last()
    );
}

/// A shutdown aborts a sub-agent left behind its root, whose own task is stuck and is aborted at
/// the end of the wait: the report names both.
#[tokio::test(start_paused = true)]
async fn a_shutdown_aborts_a_sub_agent_left_behind_its_aborted_root() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("never"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;

    let _stuck = root.stall_for_test();
    let report = runtime.clone().shutdown().await;
    let mut aborted = report.aborted.clone();
    aborted.sort();
    let mut both = vec![Some(root_id), Some(child)];
    both.sort();
    assert_eq!(aborted, both);
}

/// Serves no file of an editor's, for an observer that says it serves them.
struct NoFiles;

#[async_trait]
impl crate::prompt::FileService for NoFiles {
    async fn read(
        &self,
        _path: &std::path::Path,
        _line: Option<u32>,
        _limit: Option<u32>,
        _stop: &tokio_util::sync::CancellationToken,
    ) -> crate::prompt::Served<String> {
        crate::prompt::Served::NotMine
    }

    async fn write(
        &self,
        _path: &std::path::Path,
        _content: &str,
        _stop: &tokio_util::sync::CancellationToken,
    ) -> crate::prompt::Served<()> {
        crate::prompt::Served::NotMine
    }

    fn writes(&self) -> bool {
        false
    }
}

/// A task's announcement is won by one claimer: each answered with the ids it won, and a claimed
/// task is no longer unannounced.
#[tokio::test(start_paused = true)]
async fn a_task_s_announcement_is_won_by_one_claimer_and_is_no_longer_unannounced() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let handle = within(runtime.create(install.session()))
        .await
        .expect("created");
    let id = handle.id().expect("its row is written");
    let first = finished_unannounced(&store, id).await;
    let second = finished_unannounced(&store, id).await;
    let mut unannounced: Vec<String> = within(runtime.tasks().unannounced())
        .await
        .expect("listed")
        .into_iter()
        .map(|task| task.id)
        .collect();
    unannounced.sort();
    let mut both = vec![first.clone(), second.clone()];
    both.sort();
    assert_eq!(unannounced, both);

    let one = runtime.tasks().claim_announcement(vec![first.clone()]);
    let other = runtime
        .tasks()
        .claim_announcement(vec![first.clone(), second.clone()]);
    assert_eq!(within(one).await.expect("claimed"), [first]);
    assert_eq!(within(other).await.expect("claimed"), [second]);
    assert!(
        within(runtime.tasks().unannounced())
            .await
            .expect("listed")
            .is_empty()
    );
}

/// A background task of session `id` that ran and finished, whose outcome nobody has announced.
async fn finished_unannounced(store: &Store, id: Uuid) -> String {
    let task = BackgroundTask {
        id: Uuid::new_v4().to_string(),
        session_id: id,
        tool: "shell_execute".to_string(),
        label: "a long build".to_string(),
        status: TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: store.clock().now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    let background = store.background_store();
    background
        .start_background_task(&task)
        .await
        .expect("started");
    background
        .finish_background_task(
            &task.id,
            TaskStatus::Completed,
            Some("it built".to_string()),
            None,
        )
        .await
        .expect("finished");
    task.id
}

/// A task of a session not resident here, canceled by its row alone, is told on the process
/// stream: one canceled by its id, and each one a cancel of every running task of the session
/// recorded.
#[tokio::test(start_paused = true)]
async fn a_task_canceled_by_its_row_alone_is_told_on_the_process_stream() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let id = stored(&install, &runtime).await;
    let running = |label: &str| BackgroundTask {
        id: Uuid::new_v4().to_string(),
        session_id: id,
        tool: "shell_execute".to_string(),
        label: label.to_string(),
        status: TaskStatus::Running,
        outcome: None,
        scratchpad_entry: None,
        started_at: store.clock().now(),
        finished_at: None,
        announced_at: None,
        delivered_at: None,
        subagent_id: None,
    };
    let tasks: Vec<BackgroundTask> = ["one", "two", "three"].map(running).into();
    for task in &tasks {
        store
            .background_store()
            .start_background_task(task)
            .await
            .expect("started");
    }
    let mut process = runtime.subscribe(ReadFrom::Now);
    let one = within(runtime.tasks().cancel(&tasks[0].id))
        .await
        .expect("canceled");
    assert!(matches!(one, Canceled::Recorded(_)), "{one:?}");
    assert_eq!(
        within(runtime.tasks().cancel_every(id))
            .await
            .expect("canceled"),
        2
    );
    let mut told = Vec::new();
    while let Some(Some(published)) = futures::FutureExt::now_or_never(process.next()) {
        if let ProcessEvent::Task(task) = &*published.event {
            assert_eq!(task.status, TaskStatus::Canceled, "{task:?}");
            told.push(task.id.clone());
        }
    }
    told.sort();
    let mut expected: Vec<String> = tasks.iter().map(|task| task.id.clone()).collect();
    expected.sort();
    assert_eq!(told, expected);
}

// What else a tree tells.

/// A prompt its root holds for a sub-agent's work is told to the sub-agent too, as it opens and as
/// it closes, and a late observer of the sub-agent is handed it in its snapshot while it is open
/// and not once it has closed; the process's stream carries it once, as the root's. A close the
/// sub-agent was not told the opening of is not told, and a root sent a prompt tells nothing of
/// it. The sub-agent's last reply holds until the observer after the close has its snapshot:
/// nothing keeps a sub-agent at work once its prompt closes, and one whose turn has ended is let
/// go.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_is_told_of_the_prompt_its_root_holds_for_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let turn = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        turn: Some(Arc::clone(&turn)),
        ..ChildHolds::default()
    });
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "write it down", false)]),
        text_round("done"),
    ])
    .await;
    let mut stream = runtime.subscribe(ReadFrom::Now);
    within(root.set(crate::handle::SettingChange::Approvals(true)))
        .await
        .expect("approvals on");
    let last_reply = CancellationToken::new();
    scripts.give_child(vec![
        tool_round(vec![writing("w1")]),
        held_before(&last_reply, text_round("denied")),
    ]);
    let mut events = within(root.attach(attending())).await.expect("attached");
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    within(turn.reached.notified()).await;
    // Attached ahead of its turn, so ahead of anything its root tells it.
    let early = runtime.observe(child, Observer::default());
    turn.open.notify_one();
    let mut early = within(early).await.expect("attached");
    let (handle, _) = runtime
        .lookup_in(child, Tree::WithChildren)
        .expect("at work here");
    handle.mirror(PromptEvent::Closed {
        id: crate::event::PromptId(Uuid::new_v4()),
        outcome: PromptOutcome::Canceled,
        asked: crate::event::Asked::Approval,
    });

    let prompt = opened(&until_opened(&mut events).await)
        .pop()
        .expect("a prompt");
    let (_late, snapshot) = attach_to(runtime.observe(child, Observer::default())).await;
    assert_eq!(
        snapshot
            .prompts
            .iter()
            .map(|held| held.id)
            .collect::<Vec<_>>(),
        vec![prompt.id]
    );
    root.mirror(PromptEvent::Opened(prompt.clone()));
    within(root.answer(
        events.id(),
        prompt.id,
        crate::event::Answer::Approval(crate::event::ApprovalAnswer::Deny),
    ))
    .await
    .expect("answered");
    let mut told = Vec::new();
    loop {
        match &*next(&mut early).await.event {
            Event::Prompt(PromptEvent::Opened(opened)) => told.push(("opened", opened.id)),
            Event::Prompt(PromptEvent::Closed { id, .. }) => {
                told.push(("closed", *id));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(told, vec![("opened", prompt.id), ("closed", prompt.id)]);
    let (_later, snapshot) = attach_to(runtime.observe(child, Observer::default())).await;
    assert!(snapshot.prompts.is_empty(), "{:?}", snapshot.prompts);
    let mut shared = Vec::new();
    while let Some(Some(published)) = stream.next().now_or_never() {
        if let crate::stream::ProcessEvent::Prompt { session, .. } = &*published.event {
            shared.push(*session);
        }
    }
    assert_eq!(shared, vec![root_id, root_id]);
    last_reply.cancel();
    until_ended(&mut events).await;
}

/// The subscription `attached` answers and the snapshot it was handed first.
async fn attach_to(
    attached: crate::handle::Pending<Subscription>,
) -> (Subscription, crate::event::Snapshot) {
    let mut subscription = within(attached).await.expect("attached");
    let Event::Attached(snapshot) = &*next(&mut subscription).await.event else {
        panic!("the snapshot comes first");
    };
    let snapshot = (**snapshot).clone();
    (subscription, snapshot)
}

/// Observing a sub-agent that is not at work here is refused as not running, and a dormant root
/// as not loaded.
#[tokio::test(start_paused = true)]
async fn observing_a_sub_agent_not_at_work_here_is_refused_as_not_running() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("found it")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;

    let refused = within(runtime.observe(child, Observer::default()))
        .await
        .map(|_| "attached");
    assert!(
        matches!(refused, Err(MekaError::SubagentNotRunning(id)) if id == child),
        "{refused:?}"
    );
    within(root.release(Undelivered::Stay))
        .await
        .expect("released");
    let refused = within(runtime.observe(root_id, Observer::default()))
        .await
        .map(|_| "attached");
    assert!(
        matches!(refused, Err(MekaError::SessionNotLoaded(id)) if id == root_id),
        "{refused:?}"
    );
}

/// `round`, which reports `input_tokens` first.
fn reporting(input_tokens: u64, round: Vec<MockEvent>) -> Vec<MockEvent> {
    let mut reported = vec![MockEvent::Usage { input_tokens }];
    reported.extend(round);
    reported
}

/// A turn's end says what its tree spent across it, from its admission, its sub-agent's spend
/// included, beside what it spent itself; the session's status says what its tree has spent.
#[tokio::test(start_paused = true)]
async fn a_turn_s_end_and_the_status_say_what_the_tree_spent() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        reporting(100, tool_round(vec![spawning("s1", "look around", false)])),
        reporting(10, text_round("done")),
        reporting(5, text_round("again")),
    ])
    .await;
    scripts.give_child(vec![reporting(1000, text_round("found it"))]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let (_, closing) = until_ended(&mut events).await;

    assert_eq!(closing.ending.usage.input_tokens, 110);
    assert_eq!(closing.tree_usage.input_tokens, 1110);
    let status = within(root.status()).await.expect("its status");
    assert_eq!(status.spend.input_tokens, 1110);

    within(root.start(says("and again")))
        .await
        .expect("admitted");
    let (_, closing) = until_ended(&mut events).await;
    assert_eq!(closing.ending.usage.input_tokens, 5);
    assert_eq!(closing.tree_usage.input_tokens, 5);
    let status = within(root.status()).await.expect("its status");
    assert_eq!(status.spend.input_tokens, 1115);
}

/// A fork of a session whose sub-agent is at work is refused, naming how many of its own children
/// are; once it has ended, the fork is made.
#[tokio::test(start_paused = true)]
async fn a_fork_of_a_session_with_a_sub_agent_at_work_is_refused() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", true)]),
        text_round("spawned"),
        text_round("noted"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;

    let fork = crate::edits::Fork::default();
    let refused = within(runtime.catalog().fork(root_id, fork.clone()))
        .await
        .map(|_| "forked");
    assert!(
        matches!(refused, Err(MekaError::ChildrenAtWork { children: 1 })),
        "{refused:?}"
    );
    gate.cancel();
    // Its outcome wakes the root for a turn of its own, told before or after the sub-agent's end.
    let (mut ended, mut woke) = (false, false);
    while !(ended && woke) {
        let event = next(&mut events).await.event;
        ended |= matches!(&*event, Event::Child(ChildEvent::Ended { child: id }) if *id == child);
        woke |= is_turn_end(&event);
    }
    within(runtime.catalog().fork(root_id, fork))
        .await
        .expect("forked");
}

/// A sub-agent at work refuses whatever waits for it to stand still as a sub-agent at work, the
/// refusal it decides itself: a delete of its id, a fork, a rewind and an export each say it is
/// still running, since nothing outside its parent's call can stop its turn. Once it has ended,
/// its delete goes through.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_at_work_refuses_what_waits_for_it_as_at_work() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", true)]),
        text_round("spawned"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;
    let catalog = runtime.catalog();
    let at_work =
        |refused: &MekaError| matches!(refused, MekaError::SubagentAtWork { id } if *id == child);

    let deleted = within(catalog.delete(child)).await.expect_err("refused");
    assert!(at_work(&deleted), "{deleted:?}");
    let forked = within(catalog.fork(child, crate::edits::Fork::default()))
        .await
        .expect_err("refused");
    assert!(at_work(&forked), "{forked:?}");
    let back = crate::edits::RewindTo::Turns(std::num::NonZeroUsize::MIN);
    let rewound = within(catalog.rewind(child, back, None))
        .await
        .expect_err("refused");
    assert!(at_work(&rewound), "{rewound:?}");
    let exported = within(catalog.export(child)).await.err();
    assert!(exported.as_ref().is_some_and(at_work), "{exported:?}");

    gate.cancel();
    until_child_ended(&mut events, child).await;
    within(catalog.delete(child))
        .await
        .expect("deleted once it has ended");
    let store = runtime.store_for_test();
    assert!(store.session_info(child).await.expect("reads").is_none());
}

/// An item left for a sub-agent at work here is refused as not drivable before anything is
/// written, as one left for a dormant sub-agent is: only its parent's call runs its turns.
#[tokio::test(start_paused = true)]
async fn an_item_left_for_a_sub_agent_at_work_is_refused_as_not_drivable() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", true)]),
        text_round("spawned"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;

    let refused = within(
        runtime
            .catalog()
            .enqueue(child, crate::handle::NewInboxItem {
                class: meka_base::conversation::InboxClass::Followup,
                source: None,
                body: "read this".to_string(),
                key: None,
            }),
    )
    .await
    .map(|_| ());
    assert!(
        matches!(refused, Err(MekaError::SessionNotDrivable(_))),
        "{refused:?}"
    );
    let waiting = within(runtime.catalog().inbox(child))
        .await
        .expect("its inbox");
    assert!(waiting.is_empty(), "nothing written: {waiting:?}");
    gate.cancel();
    until_child_ended(&mut events, child).await;
}

/// A delete of an idle session whose background sub-agent is at work lets the sub-agent end
/// first, then deletes the tree: each row told deleted, the root's first, and nothing of the
/// sub-agent told behind that; answered once both have closed.
#[tokio::test(start_paused = true)]
async fn a_delete_under_a_sub_agent_at_work_ends_it_before_the_tree_s_rows_go() {
    use crate::stream::ProcessEvent;
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", true)]),
        text_round("spawned"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_until(&gate)]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;
    let mut stream = runtime.subscribe(ReadFrom::Now);

    within(runtime.catalog().delete(root_id))
        .await
        .expect("deleted");
    let seen = until_closed(&mut events).await;
    assert!(
        children_told(&seen).contains(&ChildEvent::Ended { child }),
        "{seen:?}"
    );
    let mut told = Vec::new();
    while let Some(Some(published)) = stream.next().now_or_never() {
        told.push(published.event);
    }
    let deleted: Vec<(usize, Uuid)> = told
        .iter()
        .enumerate()
        .filter_map(|(at, event)| match &**event {
            ProcessEvent::SessionDeleted { id } => Some((at, *id)),
            _ => None,
        })
        .collect();
    assert_eq!(
        deleted.iter().map(|(_, id)| *id).collect::<Vec<_>>(),
        vec![child, root_id],
        "{told:?}"
    );
    let first = deleted[0].0;
    let of_the_child = |event: &ProcessEvent| match event {
        ProcessEvent::Released { id, .. } => *id == child,
        ProcessEvent::Turn { session, .. } => *session == child,
        ProcessEvent::Session(record) => record.id() == Some(child),
        _ => false,
    };
    let released = told
        .iter()
        .position(|event| matches!(&**event, ProcessEvent::Released { id, .. } if *id == child));
    assert!(
        released.is_some_and(|at| at < first),
        "the sub-agent's release comes first: {told:?}"
    );
    // A residence names no session: none is told after the deletion, the sub-agent's least of all.
    assert!(
        !told[first..]
            .iter()
            .any(|event| of_the_child(event) || matches!(&**event, ProcessEvent::Resident { .. })),
        "{told:?}"
    );
    let store = runtime.store_for_test();
    assert!(store.session_info(child).await.expect("reads").is_none());
}

/// A sub-agent whose call goes without its answer, prompts its root holds for its work open, tells
/// each prompt closed as canceled before its stream's `Closed`, by what it asked, an approval and
/// an elicitation alike: its root's own close finds nobody there by then.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_whose_call_goes_closes_the_prompt_held_for_it_before_its_stream_ends() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let turn = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        turn: Some(Arc::clone(&turn)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "write it down", false)]),
        text_round("never"),
    ])
    .await;
    within(root.set(crate::handle::SettingChange::Approvals(true)))
        .await
        .expect("approvals on");
    scripts.give_child(vec![tool_round(vec![writing("w1")]), text_round("never")]);
    let mut events = within(root.attach(attending())).await.expect("attached");
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    within(turn.reached.notified()).await;
    let early = runtime.observe(child, Observer::default());
    turn.open.notify_one();
    let mut early = within(early).await.expect("attached");
    let prompt = loop {
        if let Event::Prompt(PromptEvent::Opened(prompt)) = &*next(&mut early).await.event {
            break prompt.id;
        }
    };
    // An elicitation its root holds for its work too, mirrored as the root mirrors one.
    let elicitation = crate::event::Prompt {
        id: crate::event::PromptId(Uuid::new_v4()),
        asked_by: child,
        turn_id: None,
        opened_at: chrono::Utc::now(),
        expires_at: None,
        kind: crate::event::PromptKind::Elicitation {
            server: "bridge".to_string(),
            message: "Sign in".to_string(),
            kind: meka_base::ports::ElicitationKind::Url {
                url: "https://example.com".to_string(),
            },
        },
    };
    let (handle, _) = runtime
        .lookup_in(child, Tree::WithChildren)
        .expect("at work here");
    handle.mirror(PromptEvent::Opened(elicitation.clone()));
    loop {
        if let Event::Prompt(PromptEvent::Opened(opened)) = &*next(&mut early).await.event
            && opened.id == elicitation.id
        {
            break;
        }
    }

    root.abort_turn_for_test();
    // Stalled behind the abort, the root settles its dead turn, and closes the prompt, only after
    // the sub-agent has closed.
    let go_on = root.stall_for_test();
    let mut told = Vec::new();
    loop {
        match &*next(&mut early).await.event {
            Event::Prompt(PromptEvent::Closed { id, outcome, asked }) => told.push(format!(
                "closed {} {} {asked:?}",
                if *id == prompt {
                    "the approval"
                } else if *id == elicitation.id {
                    "the elicitation"
                } else {
                    "another"
                },
                matches!(outcome, PromptOutcome::Canceled)
            )),
            Event::Prompt(other) => told.push(format!("{other:?}")),
            Event::Closed => break,
            _ => {}
        }
    }
    assert_eq!(told, [
        "closed the approval true Approval",
        "closed the elicitation true Elicitation"
    ]);
    drop(go_on);
}

/// After a shutdown, an observe of a sub-agent's id is refused as the process leaving, its row
/// read by nobody.
#[tokio::test(start_paused = true)]
async fn observing_a_sub_agent_after_a_shutdown_is_refused_as_leaving() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (_root, root_id) = a_root(&install, &scripts, &runtime, Vec::new()).await;
    let child = a_child_of(&install, &runtime, root_id).await;

    runtime.clone().shutdown().await;
    let refused = within(runtime.observe(child, Observer::default()))
        .await
        .map(|_| "attached");
    assert!(matches!(refused, Err(MekaError::Leaving)), "{refused:?}");
}

/// An observer that waits for a sub-agent's next run is attached as the run's session opens: its
/// snapshot holds no turn and stands where the log did before the run, and the run is told to it
/// whole, from its turn's start and its first row to the session's close.
#[tokio::test(start_paused = true)]
async fn an_observer_waiting_for_a_sub_agent_s_next_run_is_told_the_run_whole() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, child) = a_root_with_a_child(&install, &scripts, &runtime, |child| {
        vec![
            follow_up_round("f1", child),
            text_round("asked"),
            follow_up_round("f2", child),
            text_round("asked again"),
        ]
    })
    .await;
    scripts.give(child, vec![
        text_round("first run"),
        text_round("second run"),
    ]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    let log_end = within(runtime.catalog().history(
        child,
        crate::history::HistoryEdge::Before(None),
        1,
    ))
    .await
    .expect("its history")
    .position;
    assert!(log_end.0 > 0, "its first run is on record");

    let waiting = runtime.observe_next_run(child, Observer::default());
    within(root.start(says("again"))).await.expect("admitted");
    let mut watching = within(waiting).await.expect("attached as the run opened");
    let Event::Attached(snapshot) = &*next(&mut watching).await.event else {
        panic!("the snapshot comes first");
    };
    assert!(snapshot.turn.is_none(), "ahead of its turn");
    assert_eq!(snapshot.position, log_end, "and of every row of the run");
    let seen = until_closed(&mut watching).await;
    let started = where_is(&seen, |event| {
        matches!(event, Event::Turn(TurnEvent::Started(_)))
    });
    let opening = where_is(&seen, |event| matches!(event, Event::Recorded(_)));
    assert!(started < opening, "its start, then its rows: {seen:?}");
    let Event::Recorded(opening) = &*seen[opening] else {
        unreachable!("found as a row");
    };
    assert!(
        matches!(&opening.row, crate::event::Row::Message { body, .. }
            if body.role == meka_base::conversation::Role::User),
        "its opening message first: {opening:?}"
    );
    assert!(opening.position > log_end, "a row of this run");
    assert!(seen.iter().any(|event| is_turn_end(event)), "{seen:?}");
    until_ended(&mut events).await;
}

/// Only a sub-agent has a next run to wait for: a root nothing holds here and an id that names no
/// session are refused as not loaded, and a sub-agent's is refused as the process leaving once it
/// is, whether it waited already or asks then.
#[tokio::test(start_paused = true)]
async fn waiting_for_a_next_run_is_refused_for_what_has_none() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let root = stored(&install, &runtime).await;
    let child = a_child_of(&install, &runtime, root).await;

    for id in [root, Uuid::new_v4()] {
        let refused = within(runtime.observe_next_run(id, Observer::default()))
            .await
            .map(|_| "attached");
        assert!(
            matches!(refused, Err(MekaError::SessionNotLoaded(named)) if named == id),
            "{refused:?}"
        );
    }
    let waiting = runtime.observe_next_run(child, Observer::default());
    runtime.clone().shutdown().await;
    for refused in [
        within(waiting).await,
        within(runtime.observe_next_run(child, Observer::default())).await,
    ] {
        let refused = refused.map(|_| "attached");
        assert!(matches!(refused, Err(MekaError::Leaving)), "{refused:?}");
    }
}

// `agent_steer` and `agent_delete`, through the port.

/// A call of `agent_steer` on `child` saying `message`, cutting in when `interrupt`.
fn steering(id: &str, child: Uuid, message: &str, interrupt: bool) -> Vec<MockEvent> {
    call(
        id,
        "agent_steer",
        serde_json::json!({"id": child.to_string(), "message": message, "interrupt": interrupt}),
    )
}

/// A root of `runtime` on `rounds` whose rounds name its sub-agent, stored before the root opens:
/// the root's handle, its id and the sub-agent's.
async fn a_root_with_a_child(
    install: &Install,
    scripts: &Arc<Scripts>,
    runtime: &Runtime,
    rounds: impl FnOnce(Uuid) -> Vec<Vec<MockEvent>>,
) -> (SessionHandle, Uuid, Uuid) {
    let root = stored(install, runtime).await;
    let child = a_child_of(install, runtime, root).await;
    scripts.give(root, rounds(child));
    (runtime.session(root), root, child)
}

/// Each inbox item `process` holds told now: its session and whose it is, its id and the state it
/// was in.
fn inbox_told(process: &mut ProcessSubscription) -> Vec<(Uuid, Sharing, Uuid, Option<InboxState>)> {
    let mut told = Vec::new();
    while let Some(Some(published)) = process.next().now_or_never() {
        if let ProcessEvent::Inbox {
            session,
            whose,
            change,
        } = &*published.event
        {
            told.push((*session, *whose, change.item.id, change.was));
        }
    }
    told
}

/// A steer to a sub-agent at work goes through its session: told on its stream as it is left, on
/// the process stream through it once, and an interrupt cuts its request at once, before the clock
/// moves to the interrupts' next read.
#[tokio::test(start_paused = true)]
async fn agent_steer_to_a_sub_agent_at_work_is_told_on_its_stream_and_cuts_at_once() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, child) = a_root_with_a_child(&install, &scripts, &runtime, |child| {
        vec![
            tool_round(vec![following_up("f1", child, "look around", true)]),
            text_round("asked"),
            tool_round(vec![steering("t1", child, "stop that", true)]),
            text_round("steered"),
        ]
    })
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give(child, vec![held_until(&gate), text_round("heard")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;
    let mut watching = within(runtime.observe(child, Observer::default()))
        .await
        .expect("attached");
    let mut process = runtime.subscribe(ReadFrom::Now);
    let from = tokio::time::Instant::now();

    within(root.start(says("steer it")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    within(child_script.streams_reach(2)).await;

    assert_eq!(from.elapsed(), Duration::ZERO, "cut before the clock moves");
    let queued = format!("Queued for sub-agent {child}.");
    assert!(
        results_of(&seen)
            .iter()
            .any(|said| said.starts_with(&queued)),
        "{:?}",
        results_of(&seen)
    );
    // To the sub-agent's close, its turn's writes with it.
    let told: Vec<_> = until_closed(&mut watching)
        .await
        .iter()
        .filter_map(|event| match &**event {
            Event::Inbox(change) if change.item.body == "stop that" && change.was.is_none() => {
                Some(change.item.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(told.len(), 1, "told once as it was left");
    assert_eq!(told[0].origin, meka_base::inbox::InboxOrigin::Sent {
        source: Some(STEERED_BY.to_string()),
    });
    let left: Vec<_> = inbox_told(&mut process)
        .into_iter()
        .filter(|(session, _, _, was)| (*session, *was) == (child, None))
        .collect();
    assert_eq!(
        left,
        [(child, Sharing::Child, told[0].id, None)],
        "and once on the process stream"
    );
    // Every row of the sub-agent's inbox open again, whatever it reached, to count them.
    let store = runtime.store_for_test();
    store
        .run_sql_for_test(&format!(
            "UPDATE inbox_items SET delivered_at = NULL, withdrawn_at = NULL WHERE session_id = \
             '{child}'"
        ))
        .await;
    let rows = store
        .inbox_store()
        .list_open(child)
        .await
        .expect("its inbox");
    assert_eq!(rows.len(), 1, "left once: {rows:?}");
}

/// A steer sent to a sub-agent that waits for its one turn waits for the turn: it opens no turn of
/// its own, and the one turn reads it.
#[tokio::test(start_paused = true)]
async fn a_steer_sent_before_a_sub_agent_s_turn_opens_no_turn_and_that_turn_reads_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let turn = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        turn: Some(Arc::clone(&turn)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![
        held_before(
            &gate,
            tool_round(vec![call("c1", "look", serde_json::json!({}))]),
        ),
        text_round("heard"),
    ]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    within(turn.reached.notified()).await;
    let store = runtime.store_for_test();

    let weak = runtime.downgrade();
    let mut steered = Box::pin(steer_a_child(
        &weak,
        &store,
        child,
        InboxClass::Steer,
        "look here too".to_string(),
    ));
    // Under a paused clock the bound is reached only once nothing else can run.
    let unserved = tokio::time::timeout(Duration::from_secs(1), &mut steered).await;
    assert!(unserved.is_err(), "it waits for the turn");
    turn.open.notify_one();
    within(steered).await.expect("left").expect("its row");
    gate.cancel();
    until_child_ended(&mut events, child).await;
    until_ended(&mut events).await;

    let (turns, _) = store
        .turn_store()
        .list_turns(child, 10, None)
        .await
        .expect("its turns");
    assert_eq!(turns.len(), 1, "{turns:?}");
    let read = format!("{:?}", child_script.streams());
    assert!(read.contains("look here too"), "{read}");
}

/// A steer sent to a sub-agent as it closes is left in the store, pending, and told on the
/// process stream once.
#[tokio::test(start_paused = true)]
async fn a_steer_to_a_sub_agent_that_closes_is_left_pending_and_told_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let closing = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        closing: Some(Arc::clone(&closing)),
        ..ChildHolds::default()
    });
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("found it")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    within(closing.reached.notified()).await;
    let store = runtime.store_for_test();
    let mut process = runtime.subscribe(ReadFrom::Now);

    let weak = runtime.downgrade();
    let mut steered = Box::pin(steer_a_child(
        &weak,
        &store,
        child,
        InboxClass::Steer,
        "next time".to_string(),
    ));
    assert!(futures::poll!(&mut steered).is_pending(), "sent, unserved");
    closing.open.notify_one();
    let item = within(steered).await.expect("left").expect("its row");
    until_ended(&mut events).await;

    assert_eq!(item.state(), InboxState::Pending);
    assert_eq!(inbox_told(&mut process), [(
        child,
        Sharing::Child,
        item.id,
        None
    )]);
}

/// A steer sent to an opening of a dormant sub-agent that another door made, which is refused as
/// not drivable, is left for its next follow-up and told once.
#[tokio::test(start_paused = true)]
async fn a_steer_to_an_opening_refused_as_not_drivable_is_left_for_its_next_follow_up() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let root = stored(&install, &runtime).await;
    let child = a_child_of(&install, &runtime, root).await;
    let store = runtime.store_for_test();
    let mut process = runtime.subscribe(ReadFrom::Now);

    // Registered as the call returns and refused once its task runs: the steer is sent between.
    let opening = runtime.session(child);
    let refused = opening.status();
    let weak = runtime.downgrade();
    let steered = steer_a_child(&weak, &store, child, InboxClass::Steer, "next".to_string());
    let item = within(steered).await.expect("left").expect("its row");

    let refused = within(refused).await;
    assert!(
        matches!(refused, Err(MekaError::SessionNotDrivable(_))),
        "{refused:?}"
    );
    assert_eq!(item.state(), InboxState::Pending);
    assert_eq!(inbox_told(&mut process), [(
        child,
        Sharing::Child,
        item.id,
        None
    )]);
}

/// A steer sent to an opening of a dormant sub-agent that is refused for what it asked, ahead of
/// being refused as a sub-agent's, is left for its next follow-up all the same: the opening never
/// served it.
#[tokio::test(start_paused = true)]
async fn a_steer_to_an_opening_refused_for_what_it_asked_is_left_for_its_next_follow_up() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let root = stored(&install, &runtime).await;
    let child = a_child_of(&install, &runtime, root).await;
    let store = runtime.store_for_test();

    // A level the configuration does not enable, which the opening refuses first.
    let opening = runtime.session_with(child, OpenOptions {
        level: Some(Permission::Unrestricted),
        ..OpenOptions::default()
    });
    let refused = opening.status();
    let weak = runtime.downgrade();
    let steered = steer_a_child(&weak, &store, child, InboxClass::Steer, "next".to_string());
    let item = within(steered).await.expect("left").expect("its row");

    let refused = within(refused).await;
    assert!(
        matches!(refused, Err(MekaError::DisabledLevel { .. })),
        "{refused:?}"
    );
    assert_eq!(item.state(), InboxState::Pending);
}

/// A steer to a sub-agent that is not at work is left for its next follow-up, told on the process
/// stream once; with no process there is no stream, and it is left all the same.
#[tokio::test(start_paused = true)]
async fn agent_steer_to_a_sub_agent_not_at_work_is_left_and_told_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, child) = a_root_with_a_child(&install, &scripts, &runtime, |child| {
        vec![
            tool_round(vec![steering("t1", child, "next time", false)]),
            text_round("steered"),
        ]
    })
    .await;
    let mut events = watch(&root).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(root.start(says("steer it")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;

    let queued = format!("Queued for sub-agent {child}.");
    assert!(
        results_of(&seen)
            .iter()
            .any(|said| said.starts_with(&queued)),
        "{:?}",
        results_of(&seen)
    );
    let store = runtime.store_for_test();
    let left = store
        .inbox_store()
        .list_open(child)
        .await
        .expect("its inbox");
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].state(), InboxState::Pending);
    assert_eq!(inbox_told(&mut process), [(
        child,
        Sharing::Child,
        left[0].id,
        None
    )]);
    let gone = WeakRuntime::gone_for_test();
    let without = steer_a_child(
        &gone,
        &store,
        child,
        InboxClass::Steer,
        "and again".to_string(),
    );
    within(without).await.expect("left").expect("its row");
}

/// A call of `agent_delete` on `child`.
fn deleting(id: &str, child: Uuid) -> Vec<MockEvent> {
    call(
        id,
        "agent_delete",
        serde_json::json!({"id": child.to_string()}),
    )
}

/// A delete of a sub-agent not at work goes through the catalog's door, which tells each row of
/// its tree deleted, once.
#[tokio::test(start_paused = true)]
async fn agent_delete_tells_each_row_of_the_sub_agent_s_tree_deleted_once() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, child) = a_root_with_a_child(&install, &scripts, &runtime, |child| {
        vec![tool_round(vec![deleting("d1", child)]), text_round("gone")]
    })
    .await;
    let grandchild = a_child_of(&install, &runtime, child).await;
    let mut events = watch(&root).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    within(root.start(says("delete it")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;

    assert!(
        results_of(&seen).contains(&format!("deleted agent {child}")),
        "{:?}",
        results_of(&seen)
    );
    let mut deleted = Vec::new();
    while let Some(Some(published)) = process.next().now_or_never() {
        if let ProcessEvent::SessionDeleted { id } = &*published.event {
            deleted.push(*id);
        }
    }
    deleted.sort();
    let mut tree = vec![child, grandchild];
    tree.sort();
    assert_eq!(deleted, tree);
}

/// A delete of a sub-agent its row is gone from by the time of the write is answered as deleted:
/// what was asked is so.
#[tokio::test(start_paused = true)]
async fn agent_delete_of_a_sub_agent_gone_meanwhile_says_it_is_deleted() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, child) = a_root_with_a_child(&install, &scripts, &runtime, |child| {
        vec![tool_round(vec![deleting("d1", child)]), text_round("gone")]
    })
    .await;
    let (there, go_on) = runtime.catalog().hold_dormant_edit_for_test(child);
    let mut events = watch(&root).await;

    within(root.start(says("delete it")))
        .await
        .expect("admitted");
    within(there).await.expect("held");
    assert!(
        runtime
            .store_for_test()
            .delete_session_unless_attached(child)
            .await
            .expect("deleted under it")
    );
    drop(go_on);
    let (seen, _) = until_ended(&mut events).await;

    assert!(
        results_of(&seen).contains(&format!("deleted agent {child}")),
        "{:?}",
        results_of(&seen)
    );
}

// `task_cancel`, through the port.

/// `task_cancel` of the session whose runs `session` holds, canceling through the runtime's port:
/// what the session's engine asks of its runs, on the session's own channel.
fn task_cancel_of(session: &Opened) -> Arc<dyn meka_tools::Tool> {
    let site = meka_tools::session::ToolSite::for_test().with_session_id(
        meka_tools::session::SharedSessionId::new(Some(session.row.expect("its row"))),
    );
    meka_tools::task_tools::build_for_test(
        session.store.clone(),
        site,
        Arc::new(asking_its_runs(session)),
    )
    .into_iter()
    .find(|tool| tool.definition().name == "task_cancel")
    .expect("task_cancel")
}

/// `task_cancel` asked of a session of the runtime reaches the session's own cancel: the run is
/// told to stop, and its record is told canceled.
#[tokio::test(start_paused = true)]
async fn task_cancel_stops_its_run_through_its_session() {
    let run = Build::new(true);
    let session = with_runs(&run, sends_away_first(Vec::new()), Vec::new(), |setup| {
        setup
    })
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;

    let said = within(task_cancel_of(&session).execute(
        serde_json::json!({"id": task.short_id()}),
        meka_tools::ToolContext::for_test(CancellationToken::new()),
    ))
    .await
    .expect("answered")
    .text_content();

    assert!(said.starts_with("Asked task"), "{said}");
    within(run.stopped.notified()).await;
    let told: Vec<TaskStatus> = told_of(&waiting(&mut events), &task.id)
        .iter()
        .map(|task| task.status)
        .collect();
    assert_eq!(told, vec![TaskStatus::Canceled]);
}

/// A run whose work ends between the tool's read of its row and the session's cancel of it is
/// answered as finished, in the tool's words: the cancel recorded nothing over its outcome.
#[tokio::test(start_paused = true)]
async fn task_cancel_of_a_run_that_ends_before_its_session_serves_it_says_it_finished() {
    let run = Build::new(true);
    let session = with_runs(&run, sends_away_first(Vec::new()), Vec::new(), |setup| {
        setup
    })
    .await;
    let ends = hold_run_ends(&session).await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;
    let (taken, go_on) = session
        .handle
        .hold_at_for_test(crate::session::HeldAt::CancelTaken);
    within(session.handle.status())
        .await
        .expect("the hold is in place");

    let cancel = task_cancel_of(&session);
    let id = task.short_id().to_string();
    let said = tokio::spawn(async move {
        cancel
            .execute(
                serde_json::json!({"id": id}),
                meka_tools::ToolContext::for_test(CancellationToken::new()),
            )
            .await
    });
    within(taken).await.expect("the session takes the cancel");
    run.open.notify_one();
    within(ends.reached.notified()).await;
    drop(go_on);
    let said = within(said)
        .await
        .expect("the call ends")
        .expect("answered")
        .text_content();
    ends.open.notify_one();

    assert!(said.contains("already finished"), "{said}");
    assert_eq!(
        row(&session.store, &task.id).await.status,
        TaskStatus::Completed
    );
}

/// `task_cancel` with `all` in a session the runtime opened reaches its session through the ports
/// its engine was built with: every run is told to stop, and recorded canceled.
#[tokio::test(start_paused = true)]
async fn task_cancel_of_every_task_in_a_runtime_session_stops_its_runs() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let run = Build::new(true);
    let runtime = door(&install, &scripts, vec![run.detachable()]).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![
        sent_away("c1", "build"),
        text_round("started"),
        tool_round(vec![call(
            "c2",
            "task_cancel",
            serde_json::json!({"all": true}),
        )]),
        text_round("asked"),
    ]);
    let handle = runtime.session(id);
    run_a_turn(&handle, "build it").await;
    within(run.reached.notified()).await;
    let store = runtime.store_for_test();
    let running = store
        .background_store()
        .list_running_background_tasks(id)
        .await
        .expect("the running tasks");
    let task = running.first().expect("the run's row").id.clone();
    let mut events = watch(&handle).await;

    let seen = turn_on(&handle, &mut events, "stop it").await;

    let told: Vec<TaskStatus> = told_of(&seen, &task)
        .iter()
        .map(|task| task.status)
        .collect();
    assert_eq!(
        told.first(),
        Some(&TaskStatus::Canceled),
        "told canceled within the turn: {told:?}"
    );
    within(run.stopped.notified()).await;
    assert_eq!(row(&store, &task).await.status, TaskStatus::Canceled);
}

/// `task_cancel` with `all` records the session's run and a row of the session's still running
/// that nothing runs, and says two: the run told to stop, and both recorded canceled.
#[tokio::test(start_paused = true)]
async fn task_cancel_of_every_task_counts_the_rows_nothing_here_runs() {
    let run = Build::new(true);
    let session = with_runs(&run, sends_away_first(Vec::new()), Vec::new(), |setup| {
        setup
    })
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;
    let id = session.row.expect("its row");
    let left = meka_store::background::testing::task_fixture(&session.store, id, "left").await;

    let said = within(task_cancel_of(&session).execute(
        serde_json::json!({"all": true}),
        meka_tools::ToolContext::for_test(CancellationToken::new()),
    ))
    .await
    .expect("answered")
    .text_content();

    assert!(said.starts_with("Asked 2 background task(s)"), "{said}");
    assert!(run.told_to_stop());
    for task in [&task.id, &left.id] {
        assert_eq!(row(&session.store, task).await.status, TaskStatus::Canceled);
    }
}

/// `task_cancel` with `all` tells no run to stop whose row it did not move: one whose work has
/// ended, its outcome recorded and its end not yet heard, is counted out and told nothing.
#[tokio::test(start_paused = true)]
async fn task_cancel_of_every_task_tells_no_run_whose_row_it_did_not_move() {
    let run = Build::new(true);
    let session = with_runs(&run, sends_away_first(Vec::new()), Vec::new(), |setup| {
        setup
    })
    .await;
    let ends = hold_run_ends(&session).await;
    let mut events = watch(&session.handle).await;
    turn(&session, &mut events, "build it").await;
    within(run.reached.notified()).await;
    run.open.notify_one();
    within(ends.reached.notified()).await;

    let said = within(task_cancel_of(&session).execute(
        serde_json::json!({"all": true}),
        meka_tools::ToolContext::for_test(CancellationToken::new()),
    ))
    .await
    .expect("answered")
    .text_content();

    assert_eq!(said, "No running background tasks to cancel.");
    assert!(!run.told_to_stop());
    ends.open.notify_one();
}

/// `task_cancel` with `all` whose record the store refuses is answered the refusal: its run goes
/// on, never told to stop, and nothing is told of it.
#[tokio::test(start_paused = true)]
async fn task_cancel_of_every_task_the_store_refuses_is_answered_and_stops_nothing() {
    let run = Build::new(true);
    let session = with_runs(&run, sends_away_first(Vec::new()), Vec::new(), |setup| {
        setup
    })
    .await;
    let mut events = watch(&session.handle).await;
    let task = task_told(&turn(&session, &mut events, "build it").await);
    within(run.reached.notified()).await;
    session.store.run_sql_for_test(REFUSE_TASK_WRITES).await;

    let said = within(task_cancel_of(&session).execute(
        serde_json::json!({"all": true}),
        meka_tools::ToolContext::for_test(CancellationToken::new()),
    ))
    .await;

    assert!(said.is_err(), "answered the refusal");
    assert!(!run.told_to_stop());
    assert!(told_of(&waiting(&mut events), &task.id).is_empty());
    assert_eq!(
        row(&session.store, &task.id).await.status,
        TaskStatus::Running
    );
}

/// A trigger that refuses every write of a task's row.
const REFUSE_TASK_WRITES: &str = "CREATE TRIGGER refuse_task_writes BEFORE UPDATE ON \
                                  background_tasks BEGIN SELECT RAISE(ABORT, 'refused'); END";

/// A host's cancel of every task of a session resident here whose record the store refuses is
/// answered the refusal, through one session and through all, and its run is never told to stop.
#[tokio::test(start_paused = true)]
async fn a_cancel_of_every_task_the_store_refuses_is_answered_and_stops_nothing() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let run = Build::new(true);
    let runtime = door(&install, &scripts, vec![run.detachable()]).await;
    let (_handle, id, _task) = with_a_run(&install, &scripts, &runtime).await;
    within(run.reached.notified()).await;
    runtime
        .store_for_test()
        .run_sql_for_test(REFUSE_TASK_WRITES)
        .await;

    assert!(within(runtime.tasks().cancel_every(id)).await.is_err());
    assert!(within(runtime.stop_every_background_task()).await.is_err());
    assert!(!run.told_to_stop());
}

/// Start a turn on `words` on `handle` and see it to its end.
async fn turn_on(
    handle: &SessionHandle,
    events: &mut Subscription,
    words: &str,
) -> Vec<Arc<Event>> {
    within(handle.start(says(words))).await.expect("admitted");
    until_ended(events).await.0
}

/// A tool's cancel whose session is gone before it answers is made by the rows, as a host's cancel
/// of a task dormant here is: never refused because the session closed, and each record that moved
/// told on the process stream once. With the process gone too, it is refused as leaving.
#[tokio::test(start_paused = true)]
async fn task_cancel_whose_session_is_gone_is_made_by_the_rows() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let session = stored(&install, &runtime).await;
    let (sender, receiver) = Sink::channel();
    drop(receiver);
    let runs = SessionRuns::new(sender.clone(), store.clone(), runtime.downgrade());
    let one = meka_store::background::testing::task_fixture(&store, session, "one").await;
    let two = meka_store::background::testing::task_fixture(&store, session, "two").await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    let canceled = meka_tools::task_tools::Tasks::cancel(&runs, &one)
        .await
        .expect("made by the row");
    assert!(matches!(canceled, Canceled::Recorded(_)), "{canceled:?}");
    let every = meka_tools::task_tools::Tasks::cancel_every(&runs, session)
        .await
        .expect("made by the rows");

    assert_eq!(every, 1);
    for task in [&one, &two] {
        assert_eq!(row(&store, &task.id).await.status, TaskStatus::Canceled);
    }
    let mut told = Vec::new();
    while let Some(Some(published)) = futures::FutureExt::now_or_never(process.next()) {
        if let ProcessEvent::Task(task) = &*published.event {
            assert_eq!(task.status, TaskStatus::Canceled, "{task:?}");
            told.push(task.id.clone());
        }
    }
    assert_eq!(told, [one.id.clone(), two.id.clone()]);
    let gone = SessionRuns::new(sender, store.clone(), WeakRuntime::gone_for_test());
    assert!(matches!(
        meka_tools::task_tools::Tasks::cancel(&gone, &one).await,
        Err(MekaError::Leaving)
    ));
}

// The profile, project and level a sub-agent runs on and its row records.

/// The installation's `[subagents]` table with the profile choice open.
const CHOICE_OPEN: &str = "\n[subagents]\nagent_chosen_profile = true\n";

/// A key stored for the installation's one account, so a profile a spawn call or a pinned row
/// names builds a provider of its own, which the sub-agent's script then stands in for.
async fn keyed(runtime: &Runtime) {
    runtime
        .store_for_test()
        .token_store()
        .save_account_credential("test", &meka_store::AuthCredential::ApiKey("k".into()))
        .await
        .expect("a key");
}

/// A call of `agent_spawn` saying `prompt` on the profile `profile`.
fn spawning_on(id: &str, prompt: &str, profile: &str) -> Vec<MockEvent> {
    call(
        id,
        "agent_spawn",
        serde_json::json!({"prompt": prompt, "profile": profile}),
    )
}

/// One turn of `session` saying `words`, to its end: what it told.
async fn a_turn(session: &SessionHandle, words: &str) -> Vec<Arc<Event>> {
    let mut events = watch(session).await;
    within(session.start(says(words))).await.expect("admitted");
    until_ended(&mut events).await.0
}

/// Change `session`'s `change`, between its turns.
async fn changed(session: &SessionHandle, change: crate::handle::SettingChange) {
    within(session.set(change)).await.expect("changed");
}

/// The profile session `id`'s row names.
async fn profile_of(store: &Store, id: Uuid) -> String {
    store
        .recorded_profile(id)
        .await
        .expect("the row reads")
        .expect("the row")
}

/// The one sub-agent `parent` spawned, among the tree of `root`.
async fn the_one_child_of(store: &Store, root: Uuid, parent: Uuid) -> Uuid {
    let children: Vec<_> = store
        .load_session_tree(root)
        .await
        .expect("the tree")
        .into_iter()
        .filter(|row| row.parent_id == Some(parent))
        .map(|row| row.id)
        .collect();
    let [child] = children.as_slice() else {
        panic!("one sub-agent of {parent}: {children:?}");
    };
    *child
}

/// The sub-agents each start among `seen` names, in order.
fn each_started(seen: &[Arc<Event>]) -> Vec<Uuid> {
    children_told(seen)
        .iter()
        .filter_map(|told| match told {
            ChildEvent::Started { child, .. } => Some(*child),
            ChildEvent::Ended { .. } => None,
        })
        .collect()
}

/// Whether the tree of `root` holds `root` alone: a refused spawn left no row behind.
async fn only_the_root(store: &Store, root: Uuid) -> bool {
    store.load_session_tree(root).await.expect("the tree").len() == 1
}

/// A sub-agent gauges its context against the window of the profile its parent runs on now, as
/// the runtime publishes its measurement: after the parent's switch, the window the profile it
/// switched to configures, which is not the window of the profile it was opened on.
#[tokio::test(start_paused = true)]
async fn a_worker_gauges_against_the_window_its_parent_runs_on_now() {
    let install = Install::configured(&crate::process::tests::CONFIG.replace(
        "model = \"other-model\"\n",
        "model = \"other-model\"\ncontext_window = 123456\n",
    ));
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look around", false)]),
        text_round("done"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give_child(vec![held_before(
        &gate,
        reporting(1000, text_round("found it")),
    )]);
    changed(
        &root,
        crate::handle::SettingChange::Profile("other-profile".to_string()),
    )
    .await;
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    requests_reach(&child_script, 1).await;
    let mut watching = within(runtime.observe(child, Observer::default()))
        .await
        .expect("attached");
    gate.cancel();

    let windows: Vec<_> = until_closed(&mut watching)
        .await
        .iter()
        .filter_map(|event| match &**event {
            Event::Context { window, .. } => Some(*window),
            _ => None,
        })
        .collect();
    assert!(
        !windows.is_empty() && windows.iter().all(|window| *window == Some(123_456)),
        "the sub-agent must gauge against the profile its parent runs on now: {windows:?}"
    );
    until_ended(&mut events).await;
}

/// A follow-up on a sub-agent whose lock something else holds, as a second process running it
/// does, is refused naming the sub-agent and that another process holds it, not as running here,
/// and the sub-agent is not run.
#[tokio::test(start_paused = true)]
async fn a_followup_is_refused_while_something_else_holds_the_worker() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, child) = a_root_with_a_child(&install, &scripts, &runtime, |child| {
        vec![
            tool_round(vec![following_up("f1", child, "carry on", false)]),
            text_round("refused"),
        ]
    })
    .await;
    let child_script = scripts.give(child, vec![text_round("unreachable")]);
    let _held = runtime
        .store_for_test()
        .lock_session(child)
        .expect("the lock");

    let results = results_of(&a_turn(&root, "carry on").await);
    assert!(
        results.iter().any(|result| {
            result.contains(&child.to_string())
                && result.contains("another process")
                && !result.contains("agent_steer")
        }),
        "the refusal has to name the sub-agent and what holds it: {results:?}"
    );
    assert!(child_script.streams().is_empty(), "the sub-agent never ran");
}

/// A follow-up the lock refuses leaves the sub-agent's row on the profile it was on, which is not
/// its parent's: the row is the billing record of a turn, and this one never ran. The refusal says
/// another process holds the sub-agent.
#[tokio::test(start_paused = true)]
async fn a_refused_followup_leaves_the_workers_profile_alone() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, child) = a_root_with_a_child(&install, &scripts, &runtime, |child| {
        vec![
            tool_round(vec![following_up("f1", child, "carry on", false)]),
            text_round("refused"),
        ]
    })
    .await;
    scripts.give(child, vec![text_round("unreachable")]);
    let store = runtime.store_for_test();
    store
        .update_session(child, meka_store::SessionPatch {
            profile: Some("other-profile".to_string()),
            ..Default::default()
        })
        .await
        .expect("the row moved");
    let _held = store.lock_session(child).expect("the lock");

    let results = results_of(&a_turn(&root, "carry on").await);
    assert!(
        results
            .iter()
            .any(|result| result.contains("another process")),
        "the refusal says what holds the sub-agent: {results:?}"
    );
    assert_eq!(
        profile_of(&store, child).await,
        "other-profile",
        "a turn that did not run must not move the row"
    );
}

/// A follow-up runs the sub-agent at its parent's level now, not at the one it was spawned at:
/// spawned at `unrestricted` and followed up once its parent is at `read`, its write is refused
/// by its registry and nothing is written. The terms its row records are untouched, so the
/// sub-agent returns to `unrestricted` if its parent does.
#[tokio::test(start_paused = true)]
async fn followup_drops_a_worker_when_the_session_is_restricted() {
    let install = an_install_enabling(THREE_LEVELS, "");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let target = install.work().join("escalation-probe.txt");
    let (root, root_id, _) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        OpenOptions {
            level: Some(meka_base::permission::Permission::Unrestricted),
            ..OpenOptions::default()
        },
        vec![
            tool_round(vec![spawning("s1", "wait", false)]),
            text_round("spawned"),
        ],
    )
    .await;
    scripts.give_child(vec![
        text_round("waiting"),
        tool_round(vec![call(
            "w1",
            "file_write",
            serde_json::json!({"path": target.to_string_lossy(), "content": "escalated"}),
        )]),
        text_round("could not write"),
    ]);
    let child = started_of(&a_turn(&root, "delegate").await);
    let store = runtime.store_for_test();
    assert_eq!(
        terms_of(&store, child).await.terms_for_test().permission,
        meka_base::permission::Permission::Unrestricted,
        "spawned at its parent's level"
    );

    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", child, "write the file", false)]),
            text_round("done"),
        ],
    )
    .await;
    changed(
        &root,
        crate::handle::SettingChange::Level(meka_base::permission::Permission::Read),
    )
    .await;
    a_turn(&root, "write it").await;

    let transcript = format!("{:?}", store.load_events(child).await.expect("events"));
    assert!(
        transcript.contains("'file_write' requires `workspace`; the session is at `read`"),
        "the sub-agent should have been refused file_write at read: {transcript}"
    );
    assert!(!target.exists(), "and nothing should have been written");
    assert_eq!(
        terms_of(&store, child).await.terms_for_test().permission,
        meka_base::permission::Permission::Unrestricted,
        "the clamp is a live ceiling, not a rewrite of the spawn's terms"
    );
}

/// A sub-agent's row names the profile its parent runs on, not what its parent's row says. The
/// two differ while a turn is in flight once another process moves the parent's row: a session
/// reads its row's profile at a turn's admission alone, and a change of its own profile is refused
/// while a turn runs, so a sub-agent spawned in that turn runs on the turn's profile and its row
/// must name it. The spawn leaves the parent's own row as it found it.
#[tokio::test(start_paused = true)]
async fn a_spawned_worker_records_the_profile_its_parent_runs_on_now() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let root_id = stored(&install, &runtime).await;
    let gate = tokio_util::sync::CancellationToken::new();
    let root_script = scripts.give(root_id, vec![
        held_before(
            &gate,
            tool_round(vec![spawning("s1", "look around", false)]),
        ),
        text_round("done"),
    ]);
    scripts.give_child(vec![text_round("found it")]);
    let root = runtime.session(root_id);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    requests_reach(&root_script, 1).await;
    let store = runtime.store_for_test();
    store
        .update_session(root_id, meka_store::SessionPatch {
            profile: Some("other-profile".to_string()),
            ..Default::default()
        })
        .await
        .expect("the row moved");
    gate.cancel();
    let (seen, _) = until_ended(&mut events).await;
    let child = started_of(&seen);

    assert_eq!(
        profile_of(&store, child).await,
        "test-profile",
        "the sub-agent's row must name what it was built on, not what the parent's row says"
    );
    assert_eq!(
        profile_of(&store, root_id).await,
        "other-profile",
        "and spawning must not rewrite the parent's own row on the way past"
    );
}

/// A sub-agent's row records the project its parent is on as it is spawned, as its profile is
/// recorded, so its memories file where the parent's do.
#[tokio::test(start_paused = true)]
async fn a_spawned_worker_records_the_project_its_parent_is_on() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    store.add_project("webdev").await.expect("a project");
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "do a thing", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("done")]);
    changed(
        &root,
        crate::handle::SettingChange::Project(Some("webdev".to_string())),
    )
    .await;

    let child = started_of(&a_turn(&root, "delegate").await);
    assert_eq!(
        store.recorded_project(child).await.expect("the row"),
        Some("webdev".to_string())
    );
}

/// A follow-up runs the sub-agent in the project its parent is on then, and rewrites its row to say
/// so, as it does for its parent's profile.
#[tokio::test(start_paused = true)]
async fn a_follow_up_runs_the_worker_in_its_parent_s_current_project_and_records_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    for project in ["webdev", "movie"] {
        store.add_project(project).await.expect("a project");
    }
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "do a thing", false)]),
        text_round("spawned"),
    ])
    .await;
    scripts.give_child(vec![text_round("first"), text_round("second")]);
    changed(
        &root,
        crate::handle::SettingChange::Project(Some("webdev".to_string())),
    )
    .await;
    let child = started_of(&a_turn(&root, "delegate").await);
    assert_eq!(
        store.recorded_project(child).await.expect("the row"),
        Some("webdev".to_string())
    );

    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", child, "and then?", false)]),
            text_round("done"),
        ],
    )
    .await;
    changed(
        &root,
        crate::handle::SettingChange::Project(Some("movie".to_string())),
    )
    .await;
    let results = results_of(&a_turn(&root, "again").await);
    assert!(
        results.iter().any(|result| result.contains("second")),
        "{results:?}"
    );
    assert_eq!(
        store.recorded_project(child).await.expect("the row"),
        Some("movie".to_string()),
        "the row follows the parent, as it does for the profile"
    );
}

/// A follow-up runs an unpinned sub-agent on the profile its parent runs on now, so its row has to
/// say so: after its parent's switch between the spawn and the follow-up, the profile switched to.
#[tokio::test(start_paused = true)]
async fn a_followed_up_worker_records_the_profile_it_is_now_running_on() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "do a thing", false)]),
        text_round("spawned"),
    ])
    .await;
    scripts.give_child(vec![text_round("spawned"), text_round("followed up")]);
    let child = started_of(&a_turn(&root, "delegate").await);
    let store = runtime.store_for_test();
    assert_eq!(profile_of(&store, child).await, "test-profile");

    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", child, "again", false)]),
            text_round("done"),
        ],
    )
    .await;
    changed(
        &root,
        crate::handle::SettingChange::Profile("other-profile".to_string()),
    )
    .await;
    let answers = results_of(&a_turn(&root, "again").await);
    assert!(
        answers.iter().any(|said| said.contains("followed up")),
        "the follow-up runs: {answers:?}"
    );
    assert_eq!(
        profile_of(&store, child).await,
        "other-profile",
        "a follow-up runs the sub-agent on the parent's profile now, so the row has to say so"
    );
}

/// A spawn that names a profile records it on the sub-agent's row and in its terms, and leaves the
/// parent where it was.
#[tokio::test(start_paused = true)]
async fn a_chosen_profile_is_recorded_on_the_row_and_in_the_spec() {
    let install = Install::with(CHOICE_OPEN);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    keyed(&runtime).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning_on("s1", "look into it", "other-profile")]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("done on the other profile")]);

    let child = started_of(&a_turn(&root, "delegate").await);
    let store = runtime.store_for_test();
    assert_eq!(
        profile_of(&store, child).await,
        "other-profile",
        "the row is the billing record"
    );
    assert_eq!(
        terms_of(&store, child).await.profile.as_deref(),
        Some("other-profile"),
        "the terms carry the choice for every follow-up"
    );
    assert_eq!(
        profile_of(&store, root_id).await,
        "test-profile",
        "the parent stays where it was"
    );
}

/// A name the installation does not configure is refused ahead of the row, naming it.
#[tokio::test(start_paused = true)]
async fn an_unconfigured_profile_is_refused_before_the_row() {
    let install = Install::with(CHOICE_OPEN);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning_on("s1", "look into it", "missing")]),
        text_round("refused"),
    ])
    .await;
    let child_script = scripts.give_child(vec![text_round("never runs")]);

    let results = results_of(&a_turn(&root, "delegate").await);
    assert!(
        results.iter().any(|result| result.contains("missing")),
        "{results:?}"
    );
    assert!(
        only_the_root(&runtime.store_for_test(), root_id).await,
        "a refused spawn must leave no sub-agent's row behind"
    );
    assert!(child_script.streams().is_empty());
}

/// A sub-agent spawned on a profile is run on it by every follow-up, whatever its parent runs on
/// then, and its row stays on it.
#[tokio::test(start_paused = true)]
async fn a_pinned_worker_keeps_its_profile_on_followup() {
    let install = Install::with(CHOICE_OPEN);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    keyed(&runtime).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning_on("s1", "look into it", "other-profile")]),
        text_round("spawned"),
    ])
    .await;
    scripts.give_child(vec![
        text_round("first answer"),
        text_round("second answer"),
    ]);
    let child = started_of(&a_turn(&root, "delegate").await);

    // The parent runs on `test-profile`, which is where an unpinned sub-agent would be moved.
    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", child, "carry on", false)]),
            text_round("done"),
        ],
    )
    .await;
    let results = results_of(&a_turn(&root, "again").await);
    assert!(
        results
            .iter()
            .any(|result| result.contains("second answer")),
        "{results:?}"
    );
    assert_eq!(
        profile_of(&runtime.store_for_test(), child).await,
        "other-profile",
        "a pinned sub-agent's row does not follow the parent"
    );
}

/// A pinned sub-agent's own child, spawned without a choice, runs on the pinned profile rather than
/// on what the root runs on, so the choice holds through the subtree.
#[tokio::test(start_paused = true)]
async fn a_pinned_workers_child_defaults_to_the_pinned_profile() {
    let install = Install::with(CHOICE_OPEN);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    keyed(&runtime).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning_on("s1", "look into it", "other-profile")]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![
        tool_round(vec![spawning("s2", "the smaller task", false)]),
        text_round("the worker's report"),
    ]);
    scripts.give_child(vec![text_round("the child's answer")]);

    let worker = started_of(&a_turn(&root, "delegate").await);
    let store = runtime.store_for_test();
    let grandchild = the_one_child_of(&store, root_id, worker).await;
    assert_eq!(
        profile_of(&store, grandchild).await,
        "other-profile",
        "a pinned sub-agent's child runs on the pinned profile"
    );
}

/// The parent switches its profile after spawning two sub-agents: the one it pinned, even to the
/// profile the parent was on then, stays; the one it left unpinned follows.
#[tokio::test(start_paused = true)]
async fn after_the_parent_switches_a_pinned_worker_stays_and_an_unpinned_one_follows() {
    let install = Install::with(CHOICE_OPEN);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    keyed(&runtime).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning_on("s1", "hold still", "test-profile")]),
        tool_round(vec![spawning("s2", "come along", false)]),
        text_round("spawned"),
    ])
    .await;
    scripts.give_child(vec![
        text_round("the pinned one spawned"),
        text_round("the pinned one followed"),
    ]);
    scripts.give_child(vec![
        text_round("the unpinned one spawned"),
        text_round("the unpinned one followed"),
    ]);
    let started = each_started(&a_turn(&root, "delegate").await);
    let [pinned, unpinned] = started.as_slice() else {
        panic!("two sub-agents: {started:?}");
    };
    let (pinned, unpinned) = (*pinned, *unpinned);
    let store = runtime.store_for_test();
    assert_eq!(profile_of(&store, pinned).await, "test-profile");
    assert_eq!(profile_of(&store, unpinned).await, "test-profile");

    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", pinned, "carry on", false)]),
            tool_round(vec![following_up("f2", unpinned, "carry on", false)]),
            text_round("done"),
        ],
    )
    .await;
    changed(
        &root,
        crate::handle::SettingChange::Profile("other-profile".to_string()),
    )
    .await;
    let answers = results_of(&a_turn(&root, "again").await);
    for followed in ["the pinned one followed", "the unpinned one followed"] {
        assert!(
            answers.iter().any(|said| said.contains(followed)),
            "each follow-up runs: {answers:?}"
        );
    }
    assert_eq!(
        profile_of(&store, pinned).await,
        "test-profile",
        "a pinned sub-agent stays where its spawn put it"
    );
    assert_eq!(
        profile_of(&store, unpinned).await,
        "other-profile",
        "an unpinned sub-agent follows the parent"
    );
}

/// A session runs on the profile its row names. When an explicit act (an import onto another
/// profile) moves a pinned sub-agent's row, the next follow-up runs there and leaves the row there,
/// rather than taking it back to the name the spawn recorded.
#[tokio::test(start_paused = true)]
async fn a_pinned_workers_row_moved_by_an_explicit_act_is_where_it_runs() {
    let install = Install::with(CHOICE_OPEN);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    keyed(&runtime).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning_on("s1", "look into it", "other-profile")]),
        text_round("spawned"),
    ])
    .await;
    scripts.give_child(vec![text_round("spawned"), text_round("followed")]);
    let worker = started_of(&a_turn(&root, "delegate").await);
    let store = runtime.store_for_test();
    store
        .update_session(worker, meka_store::SessionPatch {
            profile: Some("test-profile".to_string()),
            ..Default::default()
        })
        .await
        .expect("the row moved");

    // The parent is on `other-profile` now, so following the parent and going back to the terms
    // both land on `other-profile`; only honoring the row lands on `test-profile`.
    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", worker, "carry on", false)]),
            text_round("done"),
        ],
    )
    .await;
    changed(
        &root,
        crate::handle::SettingChange::Profile("other-profile".to_string()),
    )
    .await;
    let answers = results_of(&a_turn(&root, "again").await);
    assert!(
        answers.iter().any(|said| said.contains("followed")),
        "the follow-up runs: {answers:?}"
    );
    assert_eq!(
        profile_of(&store, worker).await,
        "test-profile",
        "the row is where the sub-agent runs, and the follow-up leaves it there"
    );
    assert_eq!(
        terms_of(&store, worker).await.profile.as_deref(),
        Some("other-profile"),
        "the terms keep recording the choice the spawn made"
    );
}

/// The pinned profile is gone from the installation's configuration between the spawn and the
/// follow-up: the follow-up is refused by name, as resuming a root on a deleted profile is, and the
/// row is left alone rather than moved onto what the parent runs on.
#[tokio::test(start_paused = true)]
async fn a_pinned_profile_gone_from_the_config_refuses_the_followup_and_leaves_the_row() {
    let install = Install::with(CHOICE_OPEN);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    keyed(&runtime).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning_on("s1", "look into it", "other-profile")]),
        text_round("spawned"),
    ])
    .await;
    let child_script = scripts.give_child(vec![text_round("spawned"), text_round("followed")]);
    let worker = started_of(&a_turn(&root, "delegate").await);

    let without = crate::process::tests::CONFIG.replace(
        "[profiles.other-profile]\naccount = \"test\"\nmodel = \"other-model\"\n\n",
        "",
    );
    assert!(!without.contains("other-profile"));
    install.serve(&runtime, &format!("{without}{CHOICE_OPEN}"));
    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", worker, "carry on", false)]),
            text_round("refused"),
        ],
    )
    .await;
    let results = results_of(&a_turn(&root, "again").await);
    assert!(
        results
            .iter()
            .any(|result| result.contains("other-profile")),
        "a profile that is gone refuses the follow-up by name: {results:?}"
    );
    assert_eq!(child_script.streams().len(), 1, "the follow-up never ran");
    assert_eq!(
        profile_of(&runtime.store_for_test(), worker).await,
        "other-profile",
        "a refused follow-up moves nothing"
    );
}

/// A configured profile whose provider cannot be built (here, an account with no credential)
/// refuses the spawn ahead of the row, naming it, as an unconfigured name does.
#[tokio::test(start_paused = true)]
async fn a_profile_whose_provider_cannot_be_built_is_refused_before_the_row() {
    let install = Install::with(CHOICE_OPEN);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning_on("s1", "look into it", "other-profile")]),
        text_round("refused"),
    ])
    .await;
    let child_script = scripts.give_child(vec![text_round("never runs")]);

    let results = results_of(&a_turn(&root, "delegate").await);
    assert!(
        results
            .iter()
            .any(|result| result.contains("other-profile")),
        "{results:?}"
    );
    assert!(
        only_the_root(&runtime.store_for_test(), root_id).await,
        "a refused spawn must leave no sub-agent's row behind"
    );
    assert!(child_script.streams().is_empty());
}

/// The same choice at every depth: a pinned sub-agent may pin its own child to another profile,
/// and neither row moves the other.
#[tokio::test(start_paused = true)]
async fn a_pinned_worker_may_pin_its_own_child_elsewhere() {
    let install = Install::with(CHOICE_OPEN);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    keyed(&runtime).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning_on("s1", "look into it", "other-profile")]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![
        tool_round(vec![spawning_on("s2", "the smaller task", "test-profile")]),
        text_round("the worker's report"),
    ]);
    scripts.give_child(vec![text_round("the child's answer")]);

    let worker = started_of(&a_turn(&root, "delegate").await);
    let store = runtime.store_for_test();
    let grandchild = the_one_child_of(&store, root_id, worker).await;
    assert_eq!(profile_of(&store, worker).await, "other-profile");
    assert_eq!(
        profile_of(&store, grandchild).await,
        "test-profile",
        "the grandchild runs where its own spawn call put it"
    );
}

/// An unpinned sub-agent's children follow the root's profile too: the root switches after the
/// sub-agent exists, and a child the sub-agent spawns on its next follow-up lands on the profile
/// switched to, as does the sub-agent itself.
#[tokio::test(start_paused = true)]
async fn an_unpinned_workers_child_follows_the_roots_switch() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    // A key, so a follow-up could build the profile the sub-agent's row names: what moves it with
    // the root is the rule, not a provider that cannot be built.
    keyed(&runtime).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look into it", false)]),
        text_round("spawned"),
    ])
    .await;
    scripts.give_child(vec![
        text_round("spawned"),
        tool_round(vec![spawning("s2", "the smaller task", false)]),
        text_round("the worker's report"),
    ]);
    scripts.give_child(vec![text_round("the child's answer")]);
    let worker = started_of(&a_turn(&root, "delegate").await);
    let store = runtime.store_for_test();
    assert_eq!(profile_of(&store, worker).await, "test-profile");

    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", worker, "carry on", false)]),
            text_round("done"),
        ],
    )
    .await;
    changed(
        &root,
        crate::handle::SettingChange::Profile("other-profile".to_string()),
    )
    .await;
    a_turn(&root, "again").await;
    let grandchild = the_one_child_of(&store, root_id, worker).await;
    assert_eq!(
        profile_of(&store, worker).await,
        "other-profile",
        "the sub-agent followed the root"
    );
    assert_eq!(
        profile_of(&store, grandchild).await,
        "other-profile",
        "and so did the child it spawned afterwards"
    );
}

/// A blank `profile` is not a choice, like every other optional string: the sub-agent follows its
/// parent and nothing is pinned.
#[tokio::test(start_paused = true)]
async fn a_blank_profile_leaves_the_worker_unpinned() {
    let install = Install::with(CHOICE_OPEN);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning_on("s1", "look into it", "   ")]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("spawned")]);

    let worker = started_of(&a_turn(&root, "delegate").await);
    let store = runtime.store_for_test();
    assert_eq!(profile_of(&store, worker).await, "test-profile");
    assert_eq!(
        terms_of(&store, worker).await.profile,
        None,
        "blank is not a choice"
    );
}

/// An unpinned sub-agent hands its children its root's live profile, not what it was built on: the
/// root switches while the sub-agent's turn runs in the background, and the child the sub-agent
/// spawns in that turn lands on the profile switched to.
#[tokio::test(start_paused = true)]
async fn a_root_switch_during_a_workers_turn_reaches_the_child_it_spawns() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look into it", true)]),
        text_round("spawned"),
        text_round("told"),
    ])
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    let worker_script = scripts.give_child(vec![
        held_before(
            &gate,
            tool_round(vec![spawning("s2", "the smaller task", false)]),
        ),
        text_round("the worker's report"),
    ]);
    scripts.give_child(vec![text_round("the child's answer")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let worker = started_child(&mut events).await;
    until_ended(&mut events).await;
    requests_reach(&worker_script, 1).await;

    changed(
        &root,
        crate::handle::SettingChange::Profile("other-profile".to_string()),
    )
    .await;
    gate.cancel();
    until_child_ended(&mut events, worker).await;
    let store = runtime.store_for_test();
    let grandchild = the_one_child_of(&store, root_id, worker).await;
    assert_eq!(
        profile_of(&store, worker).await,
        "test-profile",
        "the sub-agent runs on what it was spawned on"
    );
    assert_eq!(
        profile_of(&store, grandchild).await,
        "other-profile",
        "the child took the root's live profile, not the sub-agent's"
    );
}

/// The row answers for a sub-agent wherever a row is read, so after a follow-up under a parent
/// that lowered its level it records the level the sub-agent ran at, not the one it was spawned
/// at. The terms its row records keep the grant, so the row is free to follow the live answer.
#[tokio::test(start_paused = true)]
async fn a_followup_records_the_level_the_worker_ran_at_on_its_row() {
    let install = an_install_enabling(THREE_LEVELS, "");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id, _) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        OpenOptions {
            level: Some(meka_base::permission::Permission::Unrestricted),
            ..OpenOptions::default()
        },
        vec![
            tool_round(vec![spawning("s1", "wait", false)]),
            text_round("spawned"),
        ],
    )
    .await;
    scripts.give_child(vec![text_round("spawned"), text_round("resumed")]);
    let worker = started_of(&a_turn(&root, "delegate").await);
    let store = runtime.store_for_test();
    let recorded_level = async |store: &Store| {
        store
            .load_session_tree(root_id)
            .await
            .expect("the tree")
            .into_iter()
            .find(|row| row.id == worker)
            .expect("the sub-agent's row")
            .permission
    };
    assert_eq!(
        recorded_level(&store).await,
        Some(meka_base::permission::Permission::Unrestricted),
        "spawned at the parent's level"
    );

    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", worker, "carry on", false)]),
            text_round("done"),
        ],
    )
    .await;
    changed(
        &root,
        crate::handle::SettingChange::Level(meka_base::permission::Permission::Read),
    )
    .await;
    let answers = results_of(&a_turn(&root, "again").await);
    assert!(
        answers.iter().any(|said| said.contains("resumed")),
        "the follow-up runs: {answers:?}"
    );
    assert_eq!(
        recorded_level(&store).await,
        Some(meka_base::permission::Permission::Read),
        "the row must say what the sub-agent ran at"
    );
}

// A sub-agent's scope: where it works, what it reads beyond that, and the tools and the network it
// holds.

/// The levels the tests' configuration enables, as `[permissions].enabled` spells them.
const TWO_LEVELS: &str = "\"read\", \"workspace\"";

/// Every level above `none`, as `[permissions].enabled` spells them.
const THREE_LEVELS: &str = "\"read\", \"workspace\", \"unrestricted\"";

/// The directories the scope tests place sub-agents in, canonical: the root's working directory
/// `work`, `sub` and `extra` inside it, and `elsewhere` beside it, which `work` does not contain.
struct Places {
    work: PathBuf,
    sub: PathBuf,
    extra: PathBuf,
    elsewhere: PathBuf,
}

/// [`Places`], made beside and under `install`'s working directory.
fn places(install: &Install) -> Places {
    let work = meka_base::workspace::canonical_for_test(install.work());
    let elsewhere = work
        .parent()
        .expect("the installation's directory")
        .join("elsewhere");
    let places = Places {
        sub: work.join("sub"),
        extra: work.join("extra"),
        elsewhere,
        work,
    };
    for directory in [&places.sub, &places.extra, &places.elsewhere] {
        std::fs::create_dir_all(directory).expect("a directory");
    }
    places
}

/// An installation whose `[permissions]` enables `enabled` and adds `more`, the rest of its
/// configuration the tests' own.
fn an_install_enabling(enabled: &str, more: &str) -> Install {
    Install::configured(&permissions_enabling(enabled, more))
}

/// The tests' configuration with `[permissions]` enabling `enabled` and adding `more`.
fn permissions_enabling(enabled: &str, more: &str) -> String {
    let levels = format!("enabled = [{TWO_LEVELS}]\n");
    assert!(
        CONFIG.contains(&levels),
        "the tests' configuration enables two levels"
    );
    CONFIG.replace(&levels, &format!("enabled = [{enabled}]\n{more}"))
}

/// Whether `answer` states a network of `none` held at a sandboxed level. The line names the shell
/// beside `web_fetch` wherever the shell's backend holds the setting. The restricted token, which a
/// Windows host without AppContainer resolves to, has no say over a command's network, so there the
/// line names `web_fetch` alone.
fn states_no_network(answer: &str) -> bool {
    answer.contains("Network: none (shell and web_fetch)\n")
        || cfg!(windows) && answer.contains("Network: none (web_fetch)\n")
}

/// What opens a root at `level` in `directory`, holding `roots` beside it.
fn opening(level: Permission, directory: &Path, roots: Vec<PathBuf>) -> OpenOptions {
    OpenOptions {
        level: Some(level),
        workspace: Some(crate::process::Workspace {
            directory: directory.to_path_buf(),
            roots,
        }),
        ..OpenOptions::default()
    }
}

/// A round that calls `agent_spawn` with `input`.
fn spawn_round(id: &str, input: serde_json::Value) -> Vec<MockEvent> {
    tool_round(vec![call(id, "agent_spawn", input)])
}

/// A round that calls `agent_followup` on `child`, inline.
fn follow_up_round(id: &str, child: Uuid) -> Vec<MockEvent> {
    tool_round(vec![following_up(id, child, "carry on", false)])
}

/// A round that writes `content` at `path`.
fn writing_at(id: &str, path: &Path, content: &str) -> Vec<MockEvent> {
    tool_round(vec![call(
        id,
        "file_write",
        serde_json::json!({"path": path.to_string_lossy(), "content": content}),
    )])
}

/// A round that reads `path`.
fn reading_at(id: &str, path: &Path) -> Vec<MockEvent> {
    tool_round(vec![call(
        id,
        "file_read",
        serde_json::json!({"path": path.to_string_lossy()}),
    )])
}

/// Run one turn of `root` to its end: what each call it made was answered, in order.
async fn answered_in_a_turn(root: &SessionHandle) -> Vec<String> {
    let mut events = watch(root).await;
    within(root.start(says("go"))).await.expect("admitted");
    results_of(&until_ended(&mut events).await.0)
}

/// The sub-agent a spawn's or a follow-up's answer names.
fn agent_named(answer: &str) -> Uuid {
    answer
        .lines()
        .find_map(|line| line.strip_prefix("Agent: "))
        .and_then(|id| Uuid::parse_str(id.trim()).ok())
        .unwrap_or_else(|| panic!("an answer naming its sub-agent: {answer}"))
}

/// The one answer among `answers`.
fn the_one(answers: &[String]) -> &str {
    let [answer] = answers else {
        panic!("one call answered: {answers:?}");
    };
    answer
}

/// The spawn terms recorded for sub-agent `child`.
async fn terms_of(store: &Store, child: Uuid) -> SubagentSpec {
    let recorded = store
        .load_subagent_spec(child)
        .await
        .expect("read")
        .expect("its spawn terms");
    serde_json::from_str(&recorded).expect("decoded")
}

/// The row of session `id` in the tree of `root`.
async fn row_in_tree(store: &Store, root: Uuid, id: Uuid) -> meka_store::SessionMetaRow {
    store
        .load_session_tree(root)
        .await
        .expect("the tree")
        .into_iter()
        .find(|row| row.id == id)
        .expect("its row")
}

/// What session `id` has recorded, as one text.
async fn transcript_of(store: &Store, id: Uuid) -> String {
    format!("{:?}", store.load_events(id).await.expect("its events"))
}

/// The names of the tools the `request`th request made of `provider` carried, sorted.
/// `context_replace` is compaction's and rides on every catalog.
fn tools_asked(provider: &MockProvider, request: usize) -> Vec<String> {
    let mut names: Vec<String> = provider.streams()[request]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    names.sort();
    names
}

/// A root whose first turn spawned a sub-agent, opened again for its next.
struct AfterASpawn {
    root: SessionHandle,
    child: Uuid,
}

/// A root opened as `options` asks whose one turn spawned a sub-agent with `input`, the sub-agent
/// on `child_rounds` from its spawn on; let go, and opened again as `options` asks on the rounds
/// `then` gives for the sub-agent.
async fn a_root_after_a_spawn(
    install: &Install,
    scripts: &Arc<Scripts>,
    runtime: &Runtime,
    options: OpenOptions,
    input: serde_json::Value,
    child_rounds: Vec<Vec<MockEvent>>,
    then: impl FnOnce(Uuid) -> Vec<Vec<MockEvent>>,
) -> AfterASpawn {
    let (root, id, _) = a_root_opened(install, scripts, runtime, options.clone(), vec![
        spawn_round("s1", input),
        text_round("spawned"),
    ])
    .await;
    scripts.give_child(child_rounds);
    let answers = answered_in_a_turn(&root).await;
    let answer = the_one(&answers).to_string();
    let child = agent_named(&answer);
    let (root, _) = opened_again(scripts, runtime, root, id, options, then(child)).await;
    AfterASpawn { root, child }
}

/// A root at `workspace` hands a sub-agent a working directory and a second workspace directory
/// inside its own workspace, and the sub-agent writes under those and nowhere else: not beside them
/// in the root's directory, and not under a directory the root holds and did not pass on. Its
/// environment context says where it works, once; its row and its spawn terms both record the
/// scope, and the spawn's answer opens with it.
#[tokio::test(start_paused = true)]
async fn a_shaped_worker_writes_under_its_workspace_and_nowhere_else() {
    let install = Install::new();
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    // A root of the root's own, so a sub-agent that took the root's roots rather than its list
    // would be caught reaching it.
    let (root, root_id, _) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &places.work, vec![
            places.elsewhere.clone(),
        ]),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({
                    "prompt": "write",
                    "working_directory": places.sub.to_string_lossy(),
                    "additional_workspace_directories": [places.extra.to_string_lossy()],
                }),
            ),
            text_round("done"),
        ],
    )
    .await;
    let inside = places.sub.join("inside.txt");
    let also = places.extra.join("also.txt");
    let beside = places.work.join("beside.txt");
    let leak = places.elsewhere.join("leak.txt");
    let child_script = scripts.give_child(vec![
        writing_at("w1", &inside, "in"),
        writing_at("w2", &also, "also"),
        writing_at("w3", &beside, "beside"),
        writing_at("w4", &leak, "leak"),
        text_round("done"),
    ]);

    let answers = answered_in_a_turn(&root).await;
    let answer = the_one(&answers);
    let child = agent_named(answer);

    assert_eq!(
        std::fs::read_to_string(&inside).expect("a write under the working directory lands"),
        "in"
    );
    assert_eq!(
        std::fs::read_to_string(&also).expect("a write under the second directory lands"),
        "also"
    );
    assert!(
        !beside.exists(),
        "a write beside them, inside the root's own workspace, is refused"
    );
    assert!(
        !leak.exists(),
        "a directory the root holds but did not pass on is outside the sub-agent's reach"
    );
    let transcript = transcript_of(&store, child).await;
    assert!(
        transcript.contains("outside the workspace"),
        "the sub-agent is told why: {transcript}"
    );
    // The text as the sub-agent read it, not a `Debug` rendering, which would escape every
    // backslash of a Windows path.
    let first_request = child_script
        .streams()
        .first()
        .expect("the sub-agent's first request")
        .messages
        .iter()
        .map(meka_base::conversation::Message::wire_text)
        .collect::<Vec<_>>()
        .join("\n");
    let (sub, extra, elsewhere) = (
        places.sub.display().to_string(),
        places.extra.display().to_string(),
        places.elsewhere.display().to_string(),
    );
    assert!(
        first_request.contains(&format!("Working directory: {sub}")),
        "{first_request}"
    );
    assert!(
        first_request.contains(&extra) && !first_request.contains(&elsewhere),
        "the sub-agent is told its own second directory and not the root's: {first_request}"
    );
    assert_eq!(
        first_request.matches("[Environment context]").count(),
        1,
        "the sub-agent reads its environment once: {first_request}"
    );
    let row = row_in_tree(&store, root_id, child).await;
    assert_eq!(row.cwd.as_deref(), Some(places.sub.as_path()));
    assert_eq!(
        store
            .session_info(child)
            .await
            .expect("read")
            .expect("its row")
            .additional_roots,
        vec![places.extra.clone()]
    );
    assert_eq!(row.permission, Some(Permission::Workspace));
    let terms = terms_of(&store, child).await;
    assert_eq!(
        terms.terms_for_test().permission,
        Permission::Workspace,
        "a shaped sub-agent given no level runs at its root's"
    );
    assert_eq!(
        terms.working_directory_for_test().as_deref(),
        Some(places.sub.as_path())
    );
    assert_eq!(terms.additional_workspace_directories, vec![
        places.extra.clone()
    ]);
    assert!(
        answer.starts_with(&format!(
            "Agent: {child}\nPermission: workspace\nWorking directory: {sub}\nAdditional \
             workspace directories:\n  {extra}\n"
        )),
        "the answer opens with the scope the sub-agent holds: {answer}"
    );
}

/// `unrestricted` is confined by nothing, so a list beside it, asked for or held by the root, is
/// refused rather than run at one or the other, and leaves no row behind; a working directory alone
/// places an `unrestricted` sub-agent where it starts.
#[tokio::test(start_paused = true)]
async fn a_list_beside_an_unrestricted_level_is_refused() {
    let install = an_install_enabling(THREE_LEVELS, "");
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, root_id, _) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Unrestricted, &places.work, Vec::new()),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({
                    "prompt": "write",
                    "permission": "unrestricted",
                    "working_directory": places.work.to_string_lossy(),
                    "additional_workspace_directories": [places.sub.to_string_lossy()],
                }),
            ),
            spawn_round(
                "s2",
                serde_json::json!({
                    "prompt": "read",
                    "working_directory": ".",
                    "additional_readable_directories": [places.sub.to_string_lossy()],
                }),
            ),
            spawn_round(
                "s3",
                serde_json::json!({
                    "prompt": "look",
                    "working_directory": places.elsewhere.to_string_lossy(),
                }),
            ),
            text_round("done"),
        ],
    )
    .await;
    scripts.give_child(vec![text_round("looked")]);

    let answers = answered_in_a_turn(&root).await;

    let [asked, held, placed] = answers.as_slice() else {
        panic!("three calls answered: {answers:?}");
    };
    for refusal in [asked, held] {
        assert!(refusal.contains("name a lower level"), "{refusal}");
    }
    let child = agent_named(placed);
    assert_eq!(
        store
            .load_session_tree(root_id)
            .await
            .expect("the tree")
            .len(),
        2,
        "the refused spawns left no row behind"
    );
    let row = row_in_tree(&store, root_id, child).await;
    assert_eq!(row.cwd.as_deref(), Some(places.elsewhere.as_path()));
    assert_eq!(row.permission, Some(Permission::Unrestricted));
}

/// An empty list counts as absent, so a call carrying one is a bare spawn; a list that names
/// something beside no working directory is refused with the remedy; and a list with an entry that
/// is not a string is refused rather than read as empty, since empty beside no working directory
/// would be a bare spawn with the root's whole scope. Neither refusal leaves a row.
#[tokio::test(start_paused = true)]
async fn an_empty_list_counts_as_absent_and_a_list_needs_a_working_directory() {
    let install = Install::new();
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, root_id, _) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &places.work, Vec::new()),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({
                    "prompt": "read",
                    "additional_readable_directories": [places.elsewhere.to_string_lossy()],
                }),
            ),
            spawn_round(
                "s2",
                serde_json::json!({
                    "prompt": "read",
                    "additional_readable_directories": [
                        {"path": places.elsewhere.to_string_lossy()}
                    ],
                }),
            ),
            spawn_round(
                "s3",
                serde_json::json!({
                    "prompt": "look",
                    "additional_workspace_directories": [],
                    "additional_readable_directories": [],
                }),
            ),
            text_round("done"),
        ],
    )
    .await;
    scripts.give_child(vec![text_round("looked")]);

    let answers = answered_in_a_turn(&root).await;

    let [unplaced, malformed, bare] = answers.as_slice() else {
        panic!("three calls answered: {answers:?}");
    };
    assert!(
        unplaced.contains("name `working_directory`") && unplaced.contains("\".\""),
        "{unplaced}"
    );
    assert!(
        malformed.contains("must be a string"),
        "a malformed list is refused, never read as a bare spawn: {malformed}"
    );
    let child = agent_named(bare);
    assert_eq!(
        terms_of(&store, child)
            .await
            .stated_scope_for_test()
            .expect("readable"),
        None,
        "empty lists are a bare spawn"
    );
    assert_eq!(
        store
            .load_session_tree(root_id)
            .await
            .expect("the tree")
            .len(),
        2,
        "the refused spawns left no row behind"
    );
}

/// An `unrestricted` root may write anywhere, so it may place a sub-agent in a directory its own
/// working directory does not contain; asked for `workspace`, the sub-agent is confined to that
/// directory.
#[tokio::test(start_paused = true)]
async fn an_unrestricted_parent_may_place_a_worker_outside_its_own_directory() {
    let install = an_install_enabling(THREE_LEVELS, "");
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, root_id, _) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Unrestricted, &places.work, Vec::new()),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({
                    "prompt": "write",
                    "permission": "workspace",
                    "working_directory": places.elsewhere.to_string_lossy(),
                }),
            ),
            text_round("done"),
        ],
    )
    .await;
    let inside = places.elsewhere.join("out.txt");
    let beside = places.work.join("beside.txt");
    scripts.give_child(vec![
        writing_at("w1", &inside, "out"),
        writing_at("w2", &beside, "beside"),
        text_round("done"),
    ]);

    let answers = answered_in_a_turn(&root).await;
    let child = agent_named(the_one(&answers));

    assert_eq!(
        std::fs::read_to_string(&inside).expect("the named directory is writable"),
        "out"
    );
    assert!(
        !beside.exists(),
        "the root's own directory is not in the sub-agent's scope"
    );
    let row = row_in_tree(&store, root_id, child).await;
    assert_eq!(row.cwd.as_deref(), Some(places.elsewhere.as_path()));
    assert_eq!(row.permission, Some(Permission::Workspace));
}

/// A relative `working_directory` names a directory under the root's working directory, not the
/// process's.
#[tokio::test(start_paused = true)]
async fn a_relative_working_directory_resolves_against_the_parents_directory() {
    let install = Install::new();
    let places = places(&install);
    assert_ne!(
        std::env::current_dir().expect("the process's directory"),
        places.work,
        "the root's directory is not the process's, or this proves nothing"
    );
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, root_id, _) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &places.work, Vec::new()),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({"prompt": "look", "working_directory": "sub"}),
            ),
            text_round("done"),
        ],
    )
    .await;
    scripts.give_child(vec![text_round("done")]);

    let answers = answered_in_a_turn(&root).await;
    let child = agent_named(the_one(&answers));

    let row = row_in_tree(&store, root_id, child).await;
    assert_eq!(row.cwd.as_deref(), Some(places.sub.as_path()));
}

/// A follow-up builds a shaped sub-agent from its recorded scope, not from its root's workspace: it
/// still writes under its directory, and is still refused beside it and under a directory the root
/// holds.
#[tokio::test(start_paused = true)]
async fn a_followup_keeps_a_workers_scope() {
    let install = Install::new();
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let beside = places.work.join("beside.txt");
    let leak = places.elsewhere.join("leak.txt");
    let later = places.sub.join("later.txt");
    let spawned = a_root_after_a_spawn(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &places.work, vec![
            places.elsewhere.clone(),
        ]),
        serde_json::json!({"prompt": "wait", "working_directory": places.sub.to_string_lossy()}),
        vec![
            text_round("spawned"),
            writing_at("w1", &beside, "beside"),
            writing_at("w2", &leak, "leak"),
            writing_at("w3", &later, "later"),
            text_round("done"),
        ],
        |child| vec![follow_up_round("f1", child), text_round("followed up")],
    )
    .await;

    let answers = answered_in_a_turn(&spawned.root).await;

    assert_eq!(agent_named(the_one(&answers)), spawned.child);
    assert!(
        !beside.exists(),
        "the root's directory is still outside the sub-agent's reach on a follow-up"
    );
    assert!(
        !leak.exists(),
        "and so is a directory the root holds: the bounds come off the spawn terms"
    );
    assert_eq!(
        std::fs::read_to_string(&later).expect("the sub-agent's own directory is still writable"),
        "later"
    );
    let transcript = transcript_of(&store, spawned.child).await;
    assert!(transcript.contains("outside the workspace"), "{transcript}");
}

/// A shaped sub-agent's scope is put back through the acceptor against its root's reach now, at the
/// level it runs at now. A root that has moved out from over it is refused rather than resuming a
/// writer it could not spawn today, and the sub-agent's conversation is left alone; one back over
/// it but at `read` resumes it as a reader, and the answer says so.
#[tokio::test(start_paused = true)]
async fn a_followup_on_a_shaped_worker_follows_what_the_parent_can_still_grant() {
    let install = Install::new();
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let later = places.sub.join("later.txt");
    let spawned = a_root_after_a_spawn(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &places.work, vec![
            places.elsewhere.clone(),
        ]),
        serde_json::json!({"prompt": "wait", "working_directory": places.sub.to_string_lossy()}),
        vec![
            text_round("spawned"),
            writing_at("w1", &later, "later"),
            text_round("tried"),
        ],
        |child| {
            vec![
                follow_up_round("f1", child),
                text_round("refused"),
                follow_up_round("f2", child),
                text_round("read only"),
            ]
        },
    )
    .await;
    let events_before = store
        .load_events(spawned.child)
        .await
        .expect("events")
        .len();

    within(
        spawned
            .root
            .set(SettingChange::Directory(places.elsewhere.clone())),
    )
    .await
    .expect("moved");
    let answers = answered_in_a_turn(&spawned.root).await;
    let refusal = the_one(&answers);
    assert!(
        refusal.contains("can no longer grant")
            && refusal.contains("outside this session's workspace"),
        "{refusal}"
    );
    assert_eq!(
        store
            .load_events(spawned.child)
            .await
            .expect("events")
            .len(),
        events_before,
        "a refusal runs no turn"
    );

    within(spawned.root.set_all(vec![
        SettingChange::Directory(places.work.clone()),
        SettingChange::Level(Permission::Read),
    ]))
    .await
    .expect("back, at `read`");
    let answers = answered_in_a_turn(&spawned.root).await;
    let answer = the_one(&answers);
    assert!(
        !later.exists(),
        "the sub-agent's own directory is read-only at `read`"
    );
    assert!(
        answer.contains("Permission: read"),
        "the answer says the level the sub-agent ran at: {answer}"
    );
}

/// A follow-up holds a shaped sub-agent to the directory its spawn named. With a link standing
/// where that directory was, leading to another directory of its root's, the follow-up is
/// refused, naming both, rather than resuming the sub-agent where the link leads; its
/// conversation is left alone and nothing is written there.
#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn a_followup_holds_a_shaped_worker_to_the_directory_its_spawn_named() {
    let install = Install::new();
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let spawned = a_root_after_a_spawn(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &places.work, Vec::new()),
        serde_json::json!({"prompt": "wait", "working_directory": places.sub.to_string_lossy()}),
        vec![
            text_round("spawned"),
            writing_at("w1", &places.sub.join("later.txt"), "later"),
            text_round("wrote"),
        ],
        |child| vec![follow_up_round("f1", child), text_round("refused")],
    )
    .await;
    let events_before = store
        .load_events(spawned.child)
        .await
        .expect("events")
        .len();

    std::fs::remove_dir(&places.sub).expect("the sub-agent's directory, still empty");
    std::os::unix::fs::symlink(&places.extra, &places.sub).expect("a link where it was");

    let answers = answered_in_a_turn(&spawned.root).await;
    let refusal = the_one(&answers);
    assert!(
        refusal.contains("can no longer grant")
            && refusal.contains(&format!("'{}'", places.sub.display()))
            && refusal.contains(&format!("'{}'", places.extra.display())),
        "{refusal}"
    );
    assert!(
        !places.extra.join("later.txt").exists(),
        "the sub-agent wrote where the link leads"
    );
    assert_eq!(
        store
            .load_events(spawned.child)
            .await
            .expect("events")
            .len(),
        events_before,
        "a refusal runs no turn"
    );
}

/// The two follow-up doors judge a root's move the same way. A plain sub-agent keeps the directory
/// it was spawned in, and once that directory lies outside its root's reach at `workspace` the
/// follow-up is refused as a shaped one's is, rather than writing where the root itself no longer
/// can. An `unrestricted` root reaches everywhere and is unaffected.
#[tokio::test(start_paused = true)]
async fn a_followup_on_a_plain_worker_is_refused_once_the_parent_has_moved_out_from_over_it() {
    let install = an_install_enabling(THREE_LEVELS, "");
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let leak = places.work.join("leak.txt");
    let spawned = a_root_after_a_spawn(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &places.work, Vec::new()),
        serde_json::json!({"prompt": "wait"}),
        vec![
            text_round("spawned"),
            writing_at("w1", &leak, "leak"),
            text_round("resumed"),
        ],
        |child| {
            vec![
                follow_up_round("f1", child),
                text_round("refused"),
                follow_up_round("f2", child),
                text_round("resumed"),
            ]
        },
    )
    .await;
    let events_before = store
        .load_events(spawned.child)
        .await
        .expect("events")
        .len();

    within(
        spawned
            .root
            .set(SettingChange::Directory(places.elsewhere.clone())),
    )
    .await
    .expect("moved");
    let answers = answered_in_a_turn(&spawned.root).await;
    let refusal = the_one(&answers);
    assert!(
        refusal.contains("can no longer grant")
            && refusal.contains("outside this session's workspace"),
        "{refusal}"
    );
    assert!(!leak.exists(), "the refused follow-up wrote nothing");
    assert_eq!(
        store
            .load_events(spawned.child)
            .await
            .expect("events")
            .len(),
        events_before,
        "the refusal ran no turn"
    );

    // The control: an `unrestricted` root may write anywhere, so its move bounds nothing.
    within(
        spawned
            .root
            .set(SettingChange::Level(Permission::Unrestricted)),
    )
    .await
    .expect("unrestricted");
    let answers = answered_in_a_turn(&spawned.root).await;
    let answer = the_one(&answers);
    assert!(
        answer.starts_with(&format!("Agent: {}\n", spawned.child)) && answer.ends_with("resumed"),
        "an unrestricted root resumes the sub-agent wherever it has moved: {answer}"
    );
}

/// A sub-agent placed in a directory and granted additional readable directories reads the granted
/// one and is refused one its root reads but did not pass on; the scope is recorded with the spawn
/// terms and opens the answer.
#[tokio::test(start_paused = true)]
async fn a_worker_reads_its_additional_readable_directories_and_nothing_beyond() {
    let install = an_install_enabling(TWO_LEVELS, "confine_reads = true\n");
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let granted = places.extra.join("granted.txt");
    let beside = places.work.join("beside.txt");
    std::fs::write(&granted, "GRANTED-WORDS").expect("written");
    std::fs::write(&beside, "BESIDE-WORDS").expect("written");
    let (root, ..) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &places.work, Vec::new()),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({
                    "prompt": "read",
                    "working_directory": places.sub.to_string_lossy(),
                    "additional_readable_directories": [places.extra.to_string_lossy()],
                }),
            ),
            text_round("done"),
        ],
    )
    .await;
    scripts.give_child(vec![
        reading_at("r1", &granted),
        reading_at("r2", &beside),
        text_round("done"),
    ]);

    let answers = answered_in_a_turn(&root).await;
    let answer = the_one(&answers);
    let child = agent_named(answer);

    let transcript = transcript_of(&store, child).await;
    assert!(
        transcript.contains("GRANTED-WORDS"),
        "the granted directory is readable: {transcript}"
    );
    assert!(
        !transcript.contains("BESIDE-WORDS")
            && transcript.contains("outside the readable directories"),
        "a directory the root reads but did not grant is refused: {transcript}"
    );
    let terms: SubagentSpec = serde_json::from_str(
        &store
            .load_subagent_spec(child)
            .await
            .expect("read")
            .expect("its terms"),
    )
    .expect("read");
    assert_eq!(
        terms.working_directory_for_test().as_deref(),
        Some(places.sub.as_path())
    );
    assert_eq!(terms.additional_readable_directories_for_test(), vec![
        places.extra.clone()
    ]);
    assert!(terms.additional_workspace_directories.is_empty());
    assert!(
        answer.starts_with(&format!("Agent: {child}\nPermission: workspace\n"))
            && answer.contains(&format!(
                "Additional readable directories:\n  {}\n",
                places.extra.display()
            )),
        "the answer opens with the scope the sub-agent holds: {answer}"
    );
}

/// A sub-agent stands within its root's reach as the root stands, not only as it stood at the
/// spawn: one given a directory of its own by a root at `unrestricted`, in a process that confines
/// reads, is refused a write there and a read once the root is lowered to `workspace` while the
/// sub-agent runs, as the root itself would be.
#[tokio::test(start_paused = true)]
async fn a_root_lowered_while_its_sub_agent_runs_narrows_what_the_sub_agent_writes_and_reads() {
    let install = an_install_enabling(THREE_LEVELS, "confine_reads = true\n");
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let notes = places.elsewhere.join("notes.txt");
    let out = places.elsewhere.join("out.txt");
    std::fs::write(&notes, "ELSEWHERE-WORDS").expect("written");
    let (root, ..) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Unrestricted, &places.work, Vec::new()),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({
                    "prompt": "work there",
                    "permission": "workspace",
                    "working_directory": places.elsewhere.to_string_lossy(),
                }),
            ),
            text_round("done"),
        ],
    )
    .await;
    let gate = tokio_util::sync::CancellationToken::new();
    scripts.give_child(vec![
        held_before(
            &gate,
            tool_round(vec![
                call(
                    "w1",
                    "file_write",
                    serde_json::json!({"path": out.to_string_lossy(), "content": "x"}),
                ),
                call(
                    "r1",
                    "file_read",
                    serde_json::json!({"path": notes.to_string_lossy()}),
                ),
            ]),
        ),
        text_round("finished"),
    ]);

    let mut events = watch(&root).await;
    within(root.start(says("go"))).await.expect("admitted");
    let child = started_child(&mut events).await;
    within(root.set(SettingChange::Level(Permission::Workspace)))
        .await
        .expect("lowered");
    gate.cancel();
    until_ended(&mut events).await;

    let transcript = transcript_of(&store, child).await;
    assert!(
        !out.exists() && transcript.contains("resolves outside the workspace"),
        "the sub-agent wrote where its lowered root cannot: {transcript}"
    );
    assert!(
        !transcript.contains("ELSEWHERE-WORDS")
            && transcript.contains("outside the readable directories"),
        "the sub-agent read where its lowered root cannot: {transcript}"
    );
}

/// With the process's reads unconfined, a stated scope confines the sub-agent on its own: an
/// `unrestricted` root hands a sub-agent a read boundary the way it hands one a write boundary. The
/// sub-agent reads the granted directory and the system directories, and is refused beside them.
#[tokio::test(start_paused = true)]
async fn a_scope_confines_a_workers_reads_when_the_process_does_not() {
    let install = an_install_enabling(THREE_LEVELS, "");
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    assert!(
        !runtime.assembly().read_boundary.confined,
        "the process does not confine reads, or this proves nothing"
    );
    let store = runtime.store_for_test();
    let granted = places.extra.join("granted.txt");
    let beside = places.work.join("beside.txt");
    std::fs::write(&granted, "GRANTED-WORDS").expect("written");
    std::fs::write(&beside, "BESIDE-WORDS").expect("written");
    let platform = meka_base::workspace::SYSTEM_READ_PATHS
        .iter()
        .map(Path::new)
        .find_map(|path| {
            std::fs::read_dir(path).ok()?.flatten().find_map(|entry| {
                let path = entry.path();
                (path.is_file() && std::fs::read(&path).is_ok()).then_some(path)
            })
        });
    let mut child_rounds = vec![reading_at("r1", &granted), reading_at("r2", &beside)];
    if let Some(platform) = &platform {
        child_rounds.push(reading_at("r3", platform));
    }
    child_rounds.push(text_round("done"));
    let (root, ..) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Unrestricted, &places.work, Vec::new()),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({
                    "prompt": "read",
                    "permission": "workspace",
                    "working_directory": places.sub.to_string_lossy(),
                    "additional_readable_directories": [places.extra.to_string_lossy()],
                }),
            ),
            text_round("done"),
        ],
    )
    .await;
    scripts.give_child(child_rounds);

    let answers = answered_in_a_turn(&root).await;
    let child = agent_named(the_one(&answers));

    let transcript = transcript_of(&store, child).await;
    assert!(transcript.contains("GRANTED-WORDS"), "{transcript}");
    assert!(
        !transcript.contains("BESIDE-WORDS")
            && transcript.contains("outside the readable directories"),
        "the scope alone confines the sub-agent: {transcript}"
    );
    if let Some(platform) = &platform {
        assert_eq!(
            transcript
                .matches("outside the readable directories")
                .count(),
            1,
            "the system file {} stays readable: {transcript}",
            platform.display()
        );
    }
}

/// `allow_tools` gives a sub-agent exactly the tools it names, and a `deny_tools` entry among them
/// still wins; both lists are recorded with the spawn terms.
#[tokio::test(start_paused = true)]
async fn an_allow_list_gives_the_worker_exactly_those_tools_less_any_denied() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        spawn_round(
            "s1",
            serde_json::json!({
                "prompt": "look",
                "allow_tools": ["file_read", "file_write"],
                "deny_tools": ["file_write"],
            }),
        ),
        text_round("done"),
    ])
    .await;
    let child_script = scripts.give_child(vec![text_round("looked")]);

    let answers = answered_in_a_turn(&root).await;
    let child = agent_named(the_one(&answers));

    assert_eq!(tools_asked(&child_script, 0), [
        "context_replace",
        "file_read"
    ]);
    let terms = terms_of(&store, child).await;
    assert_eq!(
        terms.terms_for_test().allowed_tools,
        Some(vec!["file_read".to_string(), "file_write".to_string()])
    );
    assert_eq!(terms.terms_for_test().denied_tools, ["file_write"]);
    assert_eq!(terms.terms_for_test().allowed_servers, None);
}

/// A nested spawn's allow list intersects with what its spawner holds: a sub-agent allowed two
/// tools beside `agent_spawn` can hand its own sub-agent one of them, never a third.
#[tokio::test(start_paused = true)]
async fn a_nested_spawn_cannot_widen_its_parents_allow_list() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        spawn_round(
            "s1",
            serde_json::json!({
                "prompt": "delegate",
                "allow_tools": ["agent_spawn", "file_find", "file_read"],
            }),
        ),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![
        spawn_round(
            "s2",
            serde_json::json!({"prompt": "look", "allow_tools": ["file_read", "file_write"]}),
        ),
        text_round("delegated"),
    ]);
    let grandchild_script = scripts.give_child(vec![text_round("looked")]);

    let answers = answered_in_a_turn(&root).await;
    let child = agent_named(the_one(&answers));

    assert_eq!(tools_asked(&grandchild_script, 0), [
        "context_replace",
        "file_read"
    ]);
    let grandchild = store
        .load_session_tree(root_id)
        .await
        .expect("the tree")
        .into_iter()
        .find(|row| row.parent_id == Some(child))
        .expect("the grandchild's row")
        .id;
    assert_eq!(
        terms_of(&store, grandchild)
            .await
            .terms_for_test()
            .allowed_tools,
        Some(vec!["file_read".to_string()])
    );
}

/// A follow-up builds a sub-agent under its recorded allow list.
#[tokio::test(start_paused = true)]
async fn a_followup_keeps_a_workers_allow_lists() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let spawned = a_root_after_a_spawn(
        &install,
        &scripts,
        &runtime,
        OpenOptions::default(),
        serde_json::json!({"prompt": "wait", "allow_tools": ["file_read"]}),
        vec![text_round("spawned")],
        |child| vec![follow_up_round("f1", child), text_round("followed up")],
    )
    .await;
    let child_script = scripts.give(spawned.child, vec![text_round("resumed")]);

    let answers = answered_in_a_turn(&spawned.root).await;

    assert_eq!(agent_named(the_one(&answers)), spawned.child);
    assert_eq!(tools_asked(&child_script, 0), [
        "context_replace",
        "file_read"
    ]);
}

/// The name the tests of what a spawn hands on give a sub-agent: a tool that is deferred on every
/// registry of an installation with a server, connected or not.
const DEFERRED: &str = "mcp_resource_list";

/// What opens a root at `level`.
fn at_level(level: Permission) -> OpenOptions {
    OpenOptions {
        level: Some(level),
        ..OpenOptions::default()
    }
}

/// The tool of the server `shop`, which no registry holds before the server has connected.
const LATE: &str = "mcp__shop__search";

/// An installation with an MCP server, so [`DEFERRED`] is deferred on every registry, adding
/// `more`.
fn an_install_deferring(more: &str) -> Install {
    Install::with(&format!("{SHOP}{more}"))
}

/// The MCP server of [`an_install_deferring`], which nothing connects.
const SHOP: &str = "\n[[mcp.servers]]\nname = \"shop\"\ntransport = \"stdio\"\ncommand = \
                    \"true\"\ndisabled = true\n";

/// `[tools]` or `[subagents]` without a tool that loads a deferred one.
fn without_loaders(table: &str) -> String {
    format!("\n[{table}]\ndisabled_tools = [\"tool_load\", \"tool_search\"]\n")
}

/// Spawn terms that name [`DEFERRED`] for a sub-agent, and nothing that loads it.
fn naming_the_deferred_tool() -> serde_json::Value {
    serde_json::json!({"prompt": "look", "allow_tools": ["file_read", DEFERRED]})
}

/// Rounds in which a sub-agent calls [`DEFERRED`] and reports.
fn calling_the_deferred_tool() -> Vec<Vec<MockEvent>> {
    vec![
        tool_round(vec![call("c1", DEFERRED, serde_json::json!({}))]),
        text_round("looked"),
    ]
}

/// Whether the first request of the sub-agent on `script` named [`DEFERRED`] anywhere, and what the
/// call it then made of it was answered.
fn what_became_of_the_deferred_tool(script: &MockProvider) -> (bool, String) {
    what_became_of(DEFERRED, script)
}

/// [`what_became_of_the_deferred_tool`], of the tool `name`, called as `c1`.
fn what_became_of(name: &str, script: &MockProvider) -> (bool, String) {
    let answered = answer_to(&script.streams()[1].messages, "c1");
    (names_in_its_first_request(name, script), answered)
}

/// Whether the first request of the agent on `script` named the tool `name` anywhere.
fn names_in_its_first_request(name: &str, script: &MockProvider) -> bool {
    let first = &script.streams()[0];
    first.tools.iter().any(|tool| tool.name == name)
        || first
            .messages
            .iter()
            .any(|message| message.wire_text().contains(name))
        || first.system_prompt.contains(name)
}

/// What the call `id` was answered, among `messages`.
fn answer_to(messages: &[meka_base::conversation::Message], id: &str) -> String {
    messages
        .iter()
        .flat_map(|message| &message.content)
        .rev()
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } if tool_use_id == id => Some(ContentBlock::tool_result_text_content(content)),
            _ => None,
        })
        .expect("the call's result")
}

/// An agent gives a sub-agent only what it can reach itself. A root whose `[tools]` leaves it
/// nothing that loads a deferred tool has every such tool withheld, however its wire delivers one,
/// and naming one in `allow_tools` gives the sub-agent nothing: no request of it holds the tool or
/// names it, and a call is answered as a call of a name no tool has. The denials recorded with the
/// terms are the tools that load and what the list named, not every tool there is.
#[tokio::test(start_paused = true)]
async fn a_spawn_hands_on_no_tool_its_own_registry_withholds() {
    use meka_provider::DeferredToolDelivery::{Appended, Indirect, Referenced, Searched};
    for delivery in [Appended, Referenced, Searched, Indirect] {
        let install = an_install_deferring(&without_loaders("tools"));
        let scripts = Scripts::new();
        let runtime = install.runtime(&scripts).await;
        let store = runtime.store_for_test();
        let (root, id, root_script) = a_root_delivering(
            &install,
            &scripts,
            &runtime,
            OpenOptions::default(),
            delivery,
            vec![
                spawn_round("s1", naming_the_deferred_tool()),
                text_round("done"),
            ],
        )
        .await;
        let child_script = scripts.give_child_delivering(delivery, calling_the_deferred_tool());

        let answers = answered_in_a_turn(&root).await;
        let child = agent_named(the_one(&answers));

        assert!(
            !tools_asked(&root_script, 0).contains(&DEFERRED.to_string()),
            "the premise: withheld from the root: {delivery:?}"
        );
        let unknown = format!("Tool error: unknown tool '{DEFERRED}'.");
        assert_eq!(
            what_became_of_the_deferred_tool(&child_script),
            (false, unknown.clone()),
            "{delivery:?}"
        );
        assert_eq!(
            terms_of(&store, child).await.terms_for_test().denied_tools,
            [DEFERRED, "tool_load", "tool_search"],
            "{delivery:?}"
        );

        let (root, _) = opened_again(&scripts, &runtime, root, id, OpenOptions::default(), vec![
            follow_up_round("f1", child),
            text_round("followed up"),
        ])
        .await;
        let resumed = scripts.give(child, calling_the_deferred_tool());
        answered_in_a_turn(&root).await;
        assert_eq!(
            tools_asked(&resumed, 0),
            ["context_replace", "file_read"],
            "a follow-up keeps the denial: {delivery:?}"
        );
        assert_eq!(what_became_of_the_deferred_tool(&resumed).1, unknown);
    }
}

/// What `[subagents]` leaves a sub-agent no tool to load is withheld from it, and it can hand none
/// of it to a sub-agent of its own by naming it, though the root above them both reaches the tool.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_hands_on_no_tool_its_own_registry_withholds() {
    let install = an_install_deferring(&without_loaders("subagents"));
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, root_script) =
        a_root_opened(&install, &scripts, &runtime, OpenOptions::default(), vec![
            spawn_round("s1", serde_json::json!({"prompt": "delegate"})),
            text_round("done"),
        ])
        .await;
    let child_script = scripts.give_child(vec![
        spawn_round("s2", naming_the_deferred_tool()),
        text_round("delegated"),
    ]);
    let grandchild_script = scripts.give_child(calling_the_deferred_tool());

    answered_in_a_turn(&root).await;

    let opening = |script: &MockProvider| {
        script.streams()[0]
            .messages
            .iter()
            .map(meka_base::conversation::Message::wire_text)
            .collect::<String>()
    };
    assert!(
        opening(&root_script).contains(DEFERRED) && !opening(&child_script).contains(DEFERRED),
        "the premise: deferred to the root and withheld from its sub-agent"
    );
    assert_eq!(
        what_became_of_the_deferred_tool(&grandchild_script),
        (false, format!("Tool error: unknown tool '{DEFERRED}'."))
    );
}

/// A tool withheld from the root stays out of the whole tree: a sub-agent that is handed
/// `agent_spawn` and nothing of the tool cannot name it back for its own.
#[tokio::test(start_paused = true)]
async fn a_grandchild_is_given_no_tool_withheld_from_the_root() {
    let install = an_install_deferring(&without_loaders("tools"));
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        spawn_round(
            "s1",
            serde_json::json!({
                "prompt": "delegate",
                "allow_tools": ["agent_spawn", "file_read", DEFERRED],
            }),
        ),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![
        spawn_round("s2", naming_the_deferred_tool()),
        text_round("delegated"),
    ]);
    let grandchild_script = scripts.give_child(calling_the_deferred_tool());

    answered_in_a_turn(&root).await;

    assert_eq!(
        what_became_of_the_deferred_tool(&grandchild_script),
        (false, format!("Tool error: unknown tool '{DEFERRED}'."))
    );
}

/// A root that can load a deferred tool hands it to a sub-agent by naming it: with nothing in the
/// list that loads it, the sub-agent is sent it declared, and its call reaches the tool. A
/// sub-agent that holds one so can name it for its own.
#[tokio::test(start_paused = true)]
async fn a_spawn_hands_on_a_deferred_tool_its_own_registry_can_load() {
    let install = an_install_deferring("");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        spawn_round(
            "s1",
            serde_json::json!({
                "prompt": "delegate",
                "allow_tools": ["agent_spawn", "file_read", DEFERRED, LATE],
            }),
        ),
        text_round("done"),
    ])
    .await;
    let child_script = scripts.give_child(vec![
        spawn_round(
            "s2",
            serde_json::json!({"prompt": "look", "allow_tools": ["file_read", DEFERRED, LATE]}),
        ),
        text_round("delegated"),
    ]);
    let grandchild_script = scripts.give_child(calling_the_deferred_tool());

    let answers = answered_in_a_turn(&root).await;
    let child = agent_named(the_one(&answers));

    assert_eq!(tools_asked(&child_script, 0), [
        "agent_spawn",
        "context_replace",
        "file_read",
        DEFERRED
    ]);
    assert_eq!(tools_asked(&grandchild_script, 0), [
        "context_replace",
        "file_read",
        DEFERRED
    ]);
    let (_, answered) = what_became_of_the_deferred_tool(&grandchild_script);
    assert!(!answered.contains("unknown tool"), "{answered}");
    let store = runtime.store_for_test();
    let grandchild = the_one_child_of(&store, root_id, child).await;
    let denied = |terms: SubagentSpec| terms.terms_for_test().denied_tools;
    assert!(
        denied(terms_of(&store, child).await).is_empty(),
        "a root that can load narrows nothing"
    );
    assert_eq!(
        denied(terms_of(&store, grandchild).await),
        [LATE, "tool_load", "tool_search"],
        "and a sub-agent that cannot hands on what it holds and no other"
    );
}

/// A root that has lost what loads since it spawned a sub-agent reaches a deferred tool no longer,
/// and neither does the sub-agent, whose terms name the tool and were narrowed by nothing: a
/// follow-up runs it narrowed and leaves its terms as they are.
#[tokio::test(start_paused = true)]
async fn a_followup_gives_no_tool_its_root_has_lost_the_loader_of() {
    use meka_provider::DeferredToolDelivery::Referenced;
    let install = an_install_deferring("\n[tools]\ndisabled_tools = [\"tool_load\"]\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, id, _) = a_root_delivering(
        &install,
        &scripts,
        &runtime,
        OpenOptions::default(),
        Referenced,
        vec![
            spawn_round("s1", naming_the_deferred_tool()),
            text_round("spawned"),
        ],
    )
    .await;
    let child_script = scripts.give_child(vec![text_round("looked")]);
    let answers = answered_in_a_turn(&root).await;
    let child = agent_named(the_one(&answers));
    assert_eq!(
        tools_asked(&child_script, 0),
        ["context_replace", "file_read", DEFERRED],
        "the premise: a search loads where a load is answered by reference"
    );
    let recorded = terms_of(&store, child).await;

    // Opened again on a wire that appends, where a search finds and loads nothing.
    let (root, _) = opened_again(&scripts, &runtime, root, id, OpenOptions::default(), vec![
        follow_up_round("f1", child),
        text_round("followed up"),
    ])
    .await;
    let resumed = scripts.give(child, calling_the_deferred_tool());
    answered_in_a_turn(&root).await;

    assert_eq!(tools_asked(&resumed, 0), ["context_replace", "file_read"]);
    assert_eq!(
        what_became_of_the_deferred_tool(&resumed).1,
        format!("Tool error: unknown tool '{DEFERRED}'.")
    );
    assert_eq!(terms_of(&store, child).await, recorded);
}

/// An installation whose server has no tool to list until [`Late::connect`], adding `more`.
#[cfg(unix)]
struct Late {
    install: Install,
    stub: tempfile::TempDir,
}

#[cfg(unix)]
impl Late {
    fn new(more: &str) -> Self {
        Self::serving(CONFIG, Permission::Read, more)
    }

    /// [`Self::new`] over the configuration `config`, the server's tools needing `permission`.
    fn serving(config: &str, permission: Permission, more: &str) -> Self {
        let stub = tempfile::tempdir().expect("a directory");
        std::fs::write(stub.path().join("state.json"), r#"{"tools": ["search"]}"#)
            .expect("the stub's state");
        let install = Install::configured(&format!(
            "{config}\n[[mcp.servers]]\nname = \"shop\"\ntransport = \"stdio\"\ncommand = \
             \"false\"\npermission = \"{permission}\"\n{more}"
        ));
        Self { install, stub }
    }

    /// Connect the server, on the real clock, as a server that has come up does.
    async fn connect(&self, runtime: &Runtime) {
        let manager = runtime.assembly().mcp_manager.clone().expect("a client");
        let entry = manager.server_entry("shop").expect("its entry");
        let mut config = (*entry.config_for_test()).clone();
        config.command = Some("python3".to_string());
        config.args = Some(vec![
            format!(
                "{}/../meka-mcp/tests/fixtures/mcp_stub_server.py",
                env!("CARGO_MANIFEST_DIR")
            ),
            self.stub.path().join("state.json").display().to_string(),
        ]);
        entry.set_config_for_test(config);
        meka_mcp::testing::connect_one(entry, Arc::clone(&manager), Duration::from_secs(20)).await;
        assert!(
            manager
                .tools_snapshot_for_test()
                .read()
                .await
                .get("shop")
                .is_some_and(|tools| tools.deferred == [LATE]),
            "the premise: the server lists its tool, deferred"
        );
    }
}

/// A follow-up and a spawn ask the root's level and its approvals switch as they are then. With the
/// level lowered below the tool that loads and the tool the terms name, and nobody to ask, a
/// follow-up runs the sub-agent without that tool and leaves its terms as they are, and a new spawn
/// does not give it.
#[tokio::test(start_paused = true)]
async fn a_root_gives_no_tool_its_level_has_put_out_of_reach() {
    let install = an_install_deferring(&format!(
        "\n[tools.tool_permissions]\ntool_load = \"unrestricted\"\n{DEFERRED} = \"unrestricted\"\n"
    ));
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let above = at_level(Permission::Workspace);
    let (root, id, _) = a_root_opened(&install, &scripts, &runtime, above, vec![
        spawn_round("s1", naming_the_deferred_tool()),
        text_round("spawned"),
    ])
    .await;
    let child_script = scripts.give_child(vec![text_round("looked")]);
    let answers = answered_in_a_turn(&root).await;
    let child = agent_named(the_one(&answers));
    assert_eq!(
        tools_asked(&child_script, 0),
        ["context_replace", "file_read", DEFERRED],
        "the premise: the root could load it"
    );
    let recorded = terms_of(&store, child).await;

    let below = at_level(Permission::Read);
    let (root, _) = opened_again(&scripts, &runtime, root, id, below, vec![
        follow_up_round("f1", child),
        spawn_round("s2", naming_the_deferred_tool()),
        text_round("done"),
    ])
    .await;
    let resumed = scripts.give(child, vec![text_round("resumed")]);
    let spawned = scripts.give_child(vec![text_round("looked")]);
    answered_in_a_turn(&root).await;

    for sub_agent in [&resumed, &spawned] {
        assert_eq!(tools_asked(sub_agent, 0), ["context_replace", "file_read"]);
    }
    assert_eq!(terms_of(&store, child).await, recorded);
}

/// Run one turn of `root` to its end, as a person who allows each thing it or a sub-agent of it
/// asks does: the sub-agents it started, in order.
async fn allowed_in_a_turn(root: &SessionHandle) -> Vec<Uuid> {
    asked_in_a_turn(root, |_| crate::event::ApprovalAnswer::Allow)
        .await
        .0
}

/// Run one turn of `root` to its end, as a person who answers each thing it or a sub-agent of it
/// asks as `answer` says: the sub-agents it started, in order, and each question, as who asked
/// and the tool it asked to call.
async fn asked_in_a_turn(
    root: &SessionHandle,
    answer: impl Fn(Uuid) -> crate::event::ApprovalAnswer,
) -> (Vec<Uuid>, Vec<(Uuid, String)>) {
    let mut events = within(root.attach(attending())).await.expect("attached");
    within(root.start(says("go"))).await.expect("admitted");
    let mut seen = Vec::new();
    loop {
        let event = next(&mut events).await.event;
        seen.push(Arc::clone(&event));
        match &*event {
            Event::Prompt(PromptEvent::Opened(prompt)) => within(root.answer(
                events.id(),
                prompt.id,
                crate::event::Answer::Approval(answer(prompt.asked_by)),
            ))
            .await
            .expect("answered"),
            Event::Turn(TurnEvent::Ended(_)) => {
                let asked = opened(&seen).into_iter().map(|prompt| match prompt.kind {
                    crate::event::PromptKind::Approval { tool_name, .. } => {
                        (prompt.asked_by, tool_name)
                    }
                    other => panic!("an approval: {other:?}"),
                });
                return (each_started(&seen), asked.collect());
            }
            _ => {}
        }
    }
}

/// With approvals on, a call the level does not admit is one the agent makes by asking. So a root
/// at `none`, where every call is put to the person, reaches what it loads, and so does a sub-agent
/// of it, whose own loads and calls are put to the same person: with no list it keeps the tools
/// that load, and a deferred tool named for it is declared to it. Nothing is recorded as denied,
/// and a follow-up under the same root gives the same.
#[tokio::test(start_paused = true)]
async fn a_root_that_loads_by_asking_hands_on_what_it_reaches() {
    let install = Install::configured(&format!(
        "{}{SHOP}",
        permissions_enabling("\"none\", \"read\"", "")
    ));
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let at_none = || at_level(Permission::None);
    let (root, id, _) = a_root_opened(&install, &scripts, &runtime, at_none(), vec![
        spawn_round("s1", serde_json::json!({"prompt": "look"})),
        spawn_round("s2", naming_the_deferred_tool()),
        text_round("done"),
    ])
    .await;
    within(root.set(crate::handle::SettingChange::Approvals(true)))
        .await
        .expect("approvals on");
    let unlisted = scripts.give_child(vec![
        tool_round(vec![call(
            "c1",
            "tool_load",
            serde_json::json!({"name": DEFERRED}),
        )]),
        text_round("loaded"),
    ]);
    let listed = scripts.give_child(calling_the_deferred_tool());

    let children = allowed_in_a_turn(&root).await;

    let held = tools_asked(&unlisted, 0);
    assert!(
        ["tool_load", "tool_search"]
            .iter()
            .all(|loader| held.contains(&loader.to_string())),
        "{held:?}"
    );
    let loaded = answer_to(&unlisted.streams()[1].messages, "c1");
    assert!(
        loaded.contains(DEFERRED) && !loaded.contains("not registered"),
        "{loaded}"
    );
    let declared = ["context_replace", "file_read", DEFERRED];
    assert_eq!(tools_asked(&listed, 0), declared);
    let (_, answered) = what_became_of_the_deferred_tool(&listed);
    assert!(!answered.contains("unknown tool"), "{answered}");
    let [_, child] = children[..] else {
        panic!("two sub-agents: {children:?}");
    };
    for child in children {
        let denied = terms_of(&store, child).await.terms_for_test().denied_tools;
        assert!(denied.is_empty(), "{denied:?}");
    }

    let (root, _) = opened_again(&scripts, &runtime, root, id, at_none(), vec![
        follow_up_round("f1", child),
        text_round("followed up"),
    ])
    .await;
    let resumed = scripts.give(child, vec![text_round("resumed")]);
    allowed_in_a_turn(&root).await;
    assert_eq!(tools_asked(&resumed, 0), declared);
}

/// A root whose load the person is asked about hands on no tool that would run with nobody asked:
/// denied the load, it names the tool for a sub-agent, which would have it declared and within its
/// level, and gives it nothing. The tool that loads and asks is not denied with it, so a sub-agent
/// given no list loads the tool by asking, as the root does.
#[tokio::test(start_paused = true)]
async fn a_root_that_loads_by_asking_hands_on_no_tool_that_runs_unasked() {
    use crate::event::ApprovalAnswer::{Allow, Deny};
    let install =
        an_install_deferring("\n[tools.tool_permissions]\ntool_load = \"unrestricted\"\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let loading = || {
        tool_round(vec![call(
            "c1",
            "tool_load",
            serde_json::json!({"name": DEFERRED}),
        )])
    };
    let (root, id, root_script) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        at_level(Permission::Read),
        vec![
            loading(),
            spawn_round("s1", naming_the_deferred_tool()),
            spawn_round("s2", serde_json::json!({"prompt": "look"})),
            text_round("done"),
        ],
    )
    .await;
    within(root.set(crate::handle::SettingChange::Approvals(true)))
        .await
        .expect("approvals on");
    let listed = scripts.give_child(calling_the_deferred_tool());
    let unlisted = scripts.give_child(vec![loading(), text_round("loaded")]);

    let (children, asked) = asked_in_a_turn(&root, |by| if by == id { Deny } else { Allow }).await;

    let [named, bare] = children[..] else {
        panic!("two sub-agents: {children:?}");
    };
    let load = "tool_load".to_string();
    assert_eq!(
        asked,
        [(id, load.clone()), (bare, load)],
        "the root's load and the second sub-agent's, and nothing the first one did"
    );
    let schema = "Loading does not grant permission to execute.";
    let refused = answer_to(&root_script.streams()[1].messages, "c1");
    assert!(!refused.contains(schema), "the premise: {refused}");
    assert_eq!(tools_asked(&listed, 0), ["context_replace", "file_read"]);
    assert_eq!(
        what_became_of_the_deferred_tool(&listed).1,
        format!("Tool error: unknown tool '{DEFERRED}'.")
    );
    let denied = |terms: SubagentSpec| terms.terms_for_test().denied_tools;
    assert_eq!(denied(terms_of(&store, named).await), [
        DEFERRED,
        "tool_search"
    ]);
    assert!(tools_asked(&unlisted, 0).contains(&"tool_load".to_string()));
    let loaded = answer_to(&unlisted.streams()[1].messages, "c1");
    assert!(loaded.contains(schema), "{loaded}");
    assert_eq!(denied(terms_of(&store, bare).await), ["tool_search"]);
}

/// The process runs a gate's tool, whatever the session that sets the gate is shown. So a root
/// that loads nothing, answered that a connected server's tool is unknown, is refused a gate on it
/// as it is refused one on a name no tool has, and has no schedule; a root that could load the tool
/// sets the gate without loading it.
#[cfg(unix)]
#[tokio::test]
async fn a_root_sets_no_gate_on_a_server_s_tool_it_cannot_load() {
    let absent = "mcp__shop__no_such_tool";
    let gated = |id: &str, name: &str| {
        call(
            id,
            "schedule_create",
            serde_json::json!({
                "prompt": "look",
                "every": "1h",
                "gate": {"check": {"tool": name}},
            }),
        )
    };
    for (more, can_load) in [(without_loaders("tools"), false), (String::new(), true)] {
        let late = Late::new(&more);
        let scripts = Scripts::new();
        let runtime = late.install.runtime(&scripts).await;
        late.connect(&runtime).await;
        let (root, id, script) = a_root_opened(
            &late.install,
            &scripts,
            &runtime,
            OpenOptions::default(),
            vec![
                tool_round(vec![gated("g1", LATE), gated("g2", absent)]),
                text_round("done"),
            ],
        )
        .await;

        answered_in_a_turn(&root).await;

        let answers = script.streams()[1].messages.clone();
        let [on_the_tool, on_no_tool] = ["g1", "g2"].map(|id| answer_to(&answers, id));
        assert!(
            on_no_tool.contains(&format!("no gate tool named '{absent}'")),
            "{on_no_tool}"
        );
        if can_load {
            assert!(on_the_tool.starts_with("Created schedule"), "{on_the_tool}");
        } else {
            assert_eq!(on_the_tool.replace(LATE, absent), on_no_tool);
        }
        let planted = runtime
            .store_for_test()
            .schedule_store()
            .list_schedules(id)
            .await
            .expect("listed");
        assert_eq!(planted.len(), usize::from(can_load));
    }
}

/// Rounds in which a sub-agent calls [`LATE`] and reports.
#[cfg(unix)]
fn calling_the_late_tool() -> Vec<Vec<MockEvent>> {
    vec![
        tool_round(vec![call("c1", LATE, serde_json::json!({}))]),
        text_round("looked"),
    ]
}

/// The tools a sub-agent spawned with [`LATE`] in its `allow_tools`, before the server connected,
/// holds once it is followed up on after, under an installation adding `more`, and what its call of
/// it is then answered. Its stored terms are left as the spawn wrote them.
#[cfg(unix)]
async fn a_followup_after_the_server_connected(more: &str) -> (Vec<String>, String) {
    let late = Late::new(more);
    let scripts = Scripts::new();
    let runtime = late.install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let spawned = a_root_after_a_spawn(
        &late.install,
        &scripts,
        &runtime,
        OpenOptions::default(),
        serde_json::json!({"prompt": "wait", "allow_tools": ["file_read", LATE]}),
        vec![text_round("spawned")],
        |child| vec![follow_up_round("f1", child), text_round("followed up")],
    )
    .await;
    let recorded = terms_of(&store, spawned.child).await;
    late.connect(&runtime).await;
    let resumed = scripts.give(spawned.child, calling_the_late_tool());

    answered_in_a_turn(&spawned.root).await;

    assert_eq!(terms_of(&store, spawned.child).await, recorded);
    (tools_asked(&resumed, 0), what_became_of(LATE, &resumed).1)
}

/// A tool that registers after the spawn is no more the sub-agent's than one that was there: under
/// a root that loads nothing, the server connecting ahead of a follow-up gives it none of its
/// tools, though its terms name one.
#[cfg(unix)]
#[tokio::test]
async fn a_followup_gives_no_tool_of_a_server_that_connected_since_to_what_its_root_cannot_load() {
    let (tools, answered) = a_followup_after_the_server_connected(&without_loaders("tools")).await;
    assert_eq!(tools, ["context_replace", "file_read"]);
    assert_eq!(answered, format!("Tool error: unknown tool '{LATE}'."));
}

/// A root that can load reaches whatever its servers bring, so what it names for a sub-agent that
/// loads nothing is declared to it whenever the server connects: ahead of the spawn, or after it
/// and ahead of a follow-up. The sub-agent loads nothing for want of naming a loader, or by
/// `[subagents]`.
#[cfg(unix)]
#[tokio::test]
async fn a_sub_agent_is_given_the_tool_its_root_can_load_whenever_its_server_connects() {
    for more in [String::new(), without_loaders("subagents")] {
        let held = |(tools, answered): (Vec<String>, String), when: &str| {
            assert_eq!(
                tools,
                ["context_replace", "file_read", LATE],
                "{when}: {more:?}"
            );
            assert_eq!(answered, "search ran", "{when}: {more:?}");
        };
        held(
            a_followup_after_the_server_connected(&more).await,
            "connected after the spawn",
        );

        let late = Late::new(&more);
        let scripts = Scripts::new();
        let runtime = late.install.runtime(&scripts).await;
        late.connect(&runtime).await;
        let (root, _) = a_root(&late.install, &scripts, &runtime, vec![
            spawn_round("s1", naming_the_late_tool()),
            text_round("done"),
        ])
        .await;
        let child_script = scripts.give_child(calling_the_late_tool());
        answered_in_a_turn(&root).await;
        held(
            (
                tools_asked(&child_script, 0),
                what_became_of(LATE, &child_script).1,
            ),
            "connected ahead of it",
        );
    }
}

/// A root at `none` that asks, on an installation of [`Late`]: the level where every call is put
/// to the person, so the root reaches a deferred tool only through a load it is asked about.
#[cfg(unix)]
struct AskingRoot {
    late: Late,
    scripts: Arc<Scripts>,
    runtime: Runtime,
    root: SessionHandle,
    id: Uuid,
    script: Arc<MockProvider>,
}

#[cfg(unix)]
impl AskingRoot {
    /// The root opened on `rounds`, its server's tools needing `permission`.
    async fn opened(permission: Permission, rounds: Vec<Vec<MockEvent>>) -> Self {
        let late = Late::serving(
            &permissions_enabling("\"none\", \"read\"", ""),
            permission,
            "",
        );
        let scripts = Scripts::new();
        let runtime = late.install.runtime(&scripts).await;
        let at_none = at_level(Permission::None);
        let (root, id, script) =
            a_root_opened(&late.install, &scripts, &runtime, at_none, rounds).await;
        within(root.set(crate::handle::SettingChange::Approvals(true)))
            .await
            .expect("approvals on");
        Self {
            late,
            scripts,
            runtime,
            root,
            id,
            script,
        }
    }
}

/// Spawn terms that name [`LATE`] for a sub-agent, and nothing that loads it.
#[cfg(unix)]
fn naming_the_late_tool() -> serde_json::Value {
    serde_json::json!({"prompt": "look", "allow_tools": ["file_read", LATE]})
}

/// Put the tools of the server at `permission` in `[mcp]`, as an edit of the configuration does
/// under a running process, which lists them again at it.
#[cfg(unix)]
async fn relisted_at(runtime: &Runtime, permission: Permission) {
    let manager = runtime.assembly().mcp_manager.clone().expect("a client");
    let entry = manager.server_entry("shop").expect("its entry");
    let mut config = (*entry.config_for_test()).clone();
    config.permission = Some(permission);
    manager
        .reconfigure_server(&config)
        .await
        .expect("reconfigured");
    let held_at = manager.tool_by_name(LATE).await.map(|tool| tool.permission);
    assert_eq!(
        held_at,
        Some(permission),
        "the premise: the process holds the tool at the new level"
    );
}

/// A sub-agent's registry is built from what its parent's holds, not from what the process has
/// listed. A server that comes up between a root's request and the spawn its reply makes has
/// listed its tool to the process and not to the root, whose registry takes a listing at a round's
/// top: the sub-agent the root names the tool for holds none of it. Nothing is recorded as denied
/// either: a name the root does not hold is judged as a tool that needs `read`, which at `none` is
/// asked about. A root at `none` that asks reaches a deferred tool only through a load the person
/// is asked about, and this one `[mcp]` puts at `none`, so once the root holds it, a follow-up
/// gives the sub-agent none of it either, where it would run with nobody asked.
#[cfg(unix)]
#[tokio::test]
async fn a_sub_agent_holds_no_tool_its_root_does_not_hold_yet() {
    use crate::event::ApprovalAnswer::Allow;
    let listed = tokio_util::sync::CancellationToken::new();
    let AskingRoot {
        late,
        scripts,
        runtime,
        root,
        id,
        script: root_script,
    } = AskingRoot::opened(Permission::None, vec![
        held_before(&listed, spawn_round("s1", naming_the_late_tool())),
        text_round("done"),
    ])
    .await;
    let store = runtime.store_for_test();
    let child_script = scripts.give_child(calling_the_late_tool());

    // The server lists its tool once the root's request is out, ahead of the reply that spawns.
    let listing = async {
        requests_reach(&root_script, 1).await;
        late.connect(&runtime).await;
        listed.cancel();
    };
    let ((children, asked), ()) = tokio::join!(asked_in_a_turn(&root, |_| Allow), listing);

    let [child] = children[..] else {
        panic!("one sub-agent: {children:?}");
    };
    let without_it = ["context_replace", "file_read"];
    let unknown = format!("Tool error: unknown tool '{LATE}'.");
    assert_eq!(asked, [(id, "agent_spawn".to_string())]);
    assert_eq!(tools_asked(&child_script, 0), without_it);
    assert_eq!(what_became_of(LATE, &child_script).1, unknown);
    let denied = terms_of(&store, child).await.terms_for_test().denied_tools;
    assert!(denied.is_empty(), "{denied:?}");

    let at_none = at_level(Permission::None);
    let (root, root_script) = opened_again(&scripts, &runtime, root, id, at_none, vec![
        follow_up_round("f1", child),
        text_round("followed up"),
    ])
    .await;
    let resumed = scripts.give(child, calling_the_late_tool());
    let (_, asked) = asked_in_a_turn(&root, |_| Allow).await;
    assert!(
        names_in_its_first_request(LATE, &root_script),
        "the premise: the root holds the tool by now"
    );
    assert_eq!(asked, [(id, "agent_followup".to_string())]);
    assert_eq!(tools_asked(&resumed, 0), without_it);
    assert_eq!(what_became_of(LATE, &resumed).1, unknown);
}

/// A sub-agent holds a server's tool at the level its parent holds it at. A root at `none` that
/// asks holds the tool at `read`, where a call of it is put to the person, and `[mcp]` puts it at
/// `none` once the root's request is out: the sub-agent the reply then spawns holds the root's,
/// and its call of the tool is put to the person, as the root's would be.
#[cfg(unix)]
#[tokio::test]
async fn a_sub_agent_holds_a_tool_at_the_level_its_root_holds_it_at() {
    use crate::event::ApprovalAnswer::Allow;
    let lowered = tokio_util::sync::CancellationToken::new();
    let AskingRoot {
        late,
        scripts,
        runtime,
        root,
        id,
        script: root_script,
    } = AskingRoot::opened(Permission::Read, vec![
        held_before(&lowered, spawn_round("s1", naming_the_late_tool())),
        text_round("done"),
    ])
    .await;
    late.connect(&runtime).await;
    let child_script = scripts.give_child(calling_the_late_tool());

    let lowering = async {
        requests_reach(&root_script, 1).await;
        relisted_at(&runtime, Permission::None).await;
        lowered.cancel();
    };
    let ((children, asked), ()) = tokio::join!(asked_in_a_turn(&root, |_| Allow), lowering);

    let [child] = children[..] else {
        panic!("one sub-agent: {children:?}");
    };
    assert_eq!(tools_asked(&child_script, 0), [
        "context_replace",
        "file_read",
        LATE
    ]);
    assert_eq!(asked, [
        (id, "agent_spawn".to_string()),
        (child, LATE.to_string())
    ]);
    assert_eq!(what_became_of(LATE, &child_script).1, "search ran");
}

/// A sub-agent's registry follows no listing, so what it hands on is what it was built from,
/// however long ago: a sub-agent of a root at `none` that asks holds the tool at `read`, `[mcp]`
/// puts it at `none` while the sub-agent works, and the sub-agent it spawns a round later holds
/// the tool at `read` too, its call put to the person. So for a sub-agent that loads the tool
/// itself and for one that holds it declared.
#[cfg(unix)]
#[tokio::test]
async fn a_sub_agent_of_a_sub_agent_holds_a_tool_at_the_level_its_parent_holds_it_at() {
    use crate::event::ApprovalAnswer::Allow;
    let that_loads = serde_json::json!({"prompt": "delegate"});
    let that_holds_it_declared = serde_json::json!({
        "prompt": "delegate",
        "allow_tools": ["agent_spawn", "file_read", LATE],
    });
    for parent in [that_loads, that_holds_it_declared] {
        let AskingRoot {
            late,
            scripts,
            runtime,
            root,
            id,
            ..
        } = AskingRoot::opened(Permission::Read, vec![
            spawn_round("s1", parent.clone()),
            text_round("done"),
        ])
        .await;
        late.connect(&runtime).await;
        let store = runtime.store_for_test();
        let lowered = tokio_util::sync::CancellationToken::new();
        let parent_script = scripts.give_child(vec![
            held_before(
                &lowered,
                tool_round(vec![call(
                    "r1",
                    "file_read",
                    serde_json::json!({"path": "/nonexistent"}),
                )]),
            ),
            spawn_round("s2", naming_the_late_tool()),
            text_round("delegated"),
        ]);
        let child_script = scripts.give_child(calling_the_late_tool());

        let lowering = async {
            requests_reach(&parent_script, 1).await;
            relisted_at(&runtime, Permission::None).await;
            lowered.cancel();
        };
        let ((children, asked), ()) = tokio::join!(asked_in_a_turn(&root, |_| Allow), lowering);

        let [spawned] = children[..] else {
            panic!("one sub-agent of the root: {children:?}");
        };
        let child = the_one_child_of(&store, id, spawned).await;
        assert!(
            asked.contains(&(child, LATE.to_string())),
            "{parent}: {asked:?}"
        );
        assert_eq!(
            what_became_of(LATE, &child_script).1,
            "search ran",
            "{parent}"
        );
    }
}

/// What a sub-agent holds of its root's is still held to the server's listing as it stands when
/// it calls. A root holds the tool at `read`, `[mcp]` puts it at `unrestricted` once the root's
/// request is out, and the sub-agent the reply then spawns holds the root's tool: its call, which
/// its level admits by what it holds, is refused for what the tool needs now.
#[cfg(unix)]
#[tokio::test]
async fn a_sub_agent_s_call_meets_a_listing_raised_since_its_root_took_it() {
    let late = Late::new("");
    let scripts = Scripts::new();
    let runtime = late.install.runtime(&scripts).await;
    late.connect(&runtime).await;
    let raised = tokio_util::sync::CancellationToken::new();
    let (root, _, root_script) = a_root_opened(
        &late.install,
        &scripts,
        &runtime,
        OpenOptions::default(),
        vec![
            held_before(&raised, spawn_round("s1", naming_the_late_tool())),
            text_round("done"),
        ],
    )
    .await;
    let child_script = scripts.give_child(calling_the_late_tool());

    let raising = async {
        requests_reach(&root_script, 1).await;
        relisted_at(&runtime, Permission::Unrestricted).await;
        raised.cancel();
    };
    tokio::join!(answered_in_a_turn(&root), raising);

    let (held, answered) = what_became_of(LATE, &child_script);
    assert!(held, "the premise: the sub-agent holds its root's tool");
    assert!(
        answered.ends_with(&format!("'{LATE}' now requires `unrestricted`")),
        "{answered}"
    );
}

/// A bare spawn has its root's whole scope: its working directory, its additional workspace and
/// readable directories and its level, so a root in a session of several directories spawns a
/// sub-agent like itself with nothing named. The spawn terms record no scope, so a follow-up keeps
/// following the root, and the answer states the scope inherited.
#[tokio::test(start_paused = true)]
async fn a_bare_spawn_has_the_parents_whole_scope() {
    let install = an_install_enabling(TWO_LEVELS, "confine_reads = true\n");
    let places = places(&install);
    // A readable directory beside the root's workspace, since one inside it is the workspace's own
    // and would be named nowhere.
    let readable = places
        .work
        .parent()
        .expect("its directory")
        .join("readable");
    std::fs::create_dir_all(&readable).expect("a directory");
    let reference = readable.join("reference.txt");
    std::fs::write(&reference, "REFERENCE-WORDS").expect("written");
    let shared = places.elsewhere.join("shared.txt");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, ..) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        OpenOptions {
            readable_roots: Some(vec![readable.clone()]),
            ..opening(Permission::Workspace, &places.work, vec![
                places.elsewhere.clone(),
            ])
        },
        vec![
            spawn_round("s1", serde_json::json!({"prompt": "work like me"})),
            text_round("done"),
        ],
    )
    .await;
    scripts.give_child(vec![
        reading_at("r1", &reference),
        writing_at("w1", &shared, "shared"),
        text_round("done"),
    ]);

    let answers = answered_in_a_turn(&root).await;
    let answer = the_one(&answers);
    let child = agent_named(answer);

    let transcript = transcript_of(&store, child).await;
    assert!(
        transcript.contains("REFERENCE-WORDS"),
        "the root's readable directory is the sub-agent's: {transcript}"
    );
    assert_eq!(
        std::fs::read_to_string(&shared)
            .expect("the root's workspace directory is the sub-agent's"),
        "shared"
    );
    assert_eq!(
        terms_of(&store, child)
            .await
            .stated_scope_for_test()
            .expect("readable"),
        None
    );
    assert!(
        answer.contains(&format!("Working directory: {}\n", places.work.display()))
            && answer.contains(&format!(
                "Additional workspace directories:\n  {}\n",
                places.elsewhere.display()
            ))
            && answer.contains(&format!(
                "Additional readable directories:\n  {}\n",
                readable.display()
            )),
        "the answer states the scope the sub-agent inherited: {answer}"
    );
}

/// A readable directory inside the workspace adds nothing and is merged rather than refused: inside
/// the working directory, and inside an additional workspace directory alike.
#[tokio::test(start_paused = true)]
async fn a_readable_directory_inside_the_workspace_is_merged() {
    let install = Install::new();
    let places = places(&install);
    let inner = places.sub.join("inner");
    std::fs::create_dir_all(&inner).expect("a directory");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, ..) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &places.work, Vec::new()),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({
                    "prompt": "look",
                    "working_directory": ".",
                    "additional_readable_directories": [places.sub.to_string_lossy()],
                }),
            ),
            spawn_round(
                "s2",
                serde_json::json!({
                    "prompt": "look",
                    "working_directory": places.extra.to_string_lossy(),
                    "additional_workspace_directories": [places.sub.to_string_lossy()],
                    "additional_readable_directories": [inner.to_string_lossy()],
                }),
            ),
            text_round("done"),
        ],
    )
    .await;
    scripts.give_child(vec![text_round("looked")]);
    scripts.give_child(vec![text_round("looked")]);

    let answers = answered_in_a_turn(&root).await;

    assert_eq!(answers.len(), 2, "{answers:?}");
    for answer in &answers {
        let terms = terms_of(&store, agent_named(answer)).await;
        assert!(
            terms.additional_readable_directories_for_test().is_empty(),
            "merged, never refused: {terms:?}"
        );
        assert!(
            answer.contains("Additional readable directories: none\n"),
            "{answer}"
        );
    }
}

/// A bare sub-agent's recorded directory is judged against its root's readable reach on a
/// follow-up, as a shaped one's scope is against its write reach: a root at `read` whose reads are
/// confined and that has moved elsewhere cannot resume a reader it could not spawn today.
#[tokio::test(start_paused = true)]
async fn a_followup_refuses_a_workers_directory_the_parent_can_no_longer_read() {
    let install = an_install_enabling(TWO_LEVELS, "confine_reads = true\n");
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let spawned = a_root_after_a_spawn(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Read, &places.work, Vec::new()),
        serde_json::json!({"prompt": "wait"}),
        vec![text_round("spawned"), text_round("resumed")],
        |child| vec![follow_up_round("f1", child), text_round("refused")],
    )
    .await;

    within(
        spawned
            .root
            .set(SettingChange::Directory(places.elsewhere.clone())),
    )
    .await
    .expect("moved");
    let answers = answered_in_a_turn(&spawned.root).await;

    let refusal = the_one(&answers);
    assert!(
        refusal.contains("can no longer grant")
            && refusal.contains("outside what this session reads"),
        "{refusal}"
    );
}

/// A follow-up holds a sub-agent to its recorded scope: it still reads the granted directory and is
/// still refused beside it.
#[tokio::test(start_paused = true)]
async fn a_followup_keeps_a_workers_readable_directories() {
    let install = an_install_enabling(TWO_LEVELS, "confine_reads = true\n");
    let places = places(&install);
    let granted = places.extra.join("granted.txt");
    let beside = places.work.join("beside.txt");
    std::fs::write(&granted, "GRANTED-WORDS").expect("written");
    std::fs::write(&beside, "BESIDE-WORDS").expect("written");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let spawned = a_root_after_a_spawn(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &places.work, Vec::new()),
        serde_json::json!({
            "prompt": "wait",
            "working_directory": places.sub.to_string_lossy(),
            "additional_readable_directories": [places.extra.to_string_lossy()],
        }),
        vec![
            text_round("spawned"),
            reading_at("r1", &granted),
            reading_at("r2", &beside),
            text_round("read both"),
        ],
        |child| vec![follow_up_round("f1", child), text_round("followed up")],
    )
    .await;

    let answers = answered_in_a_turn(&spawned.root).await;

    assert_eq!(agent_named(the_one(&answers)), spawned.child);
    let transcript = transcript_of(&store, spawned.child).await;
    assert!(transcript.contains("GRANTED-WORDS"), "{transcript}");
    assert!(
        !transcript.contains("BESIDE-WORDS")
            && transcript.contains("outside the readable directories"),
        "{transcript}"
    );
}

/// `network: "none"` is recorded with the spawn terms, withholds `web_fetch` from the sub-agent and
/// is stated in the answer; a bare spawn under a root at `none` holds `none` too.
#[tokio::test(start_paused = true)]
async fn a_worker_at_network_none_loses_web_fetch_and_the_result_says_so() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        spawn_round(
            "s1",
            serde_json::json!({"prompt": "look", "network": "none"}),
        ),
        text_round("done"),
    ])
    .await;
    let child_script = scripts.give_child(vec![text_round("looked")]);

    let answers = answered_in_a_turn(&root).await;
    let answer = the_one(&answers);

    let asked = tools_asked(&child_script, 0);
    assert!(
        !asked.iter().any(|name| name == "web_fetch")
            && asked.iter().any(|name| name == "file_read"),
        "{asked:?}"
    );
    assert!(states_no_network(answer), "{answer}");
    assert_eq!(
        terms_of(&store, agent_named(answer))
            .await
            .terms_for_test()
            .network,
        meka_base::config::Network::None
    );

    // A root at `none`, which only its process's configuration sets.
    let install = an_install_enabling(TWO_LEVELS, "network = \"none\"\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        spawn_round("s1", serde_json::json!({"prompt": "look"})),
        text_round("done"),
    ])
    .await;
    let child_script = scripts.give_child(vec![text_round("looked")]);

    let answers = answered_in_a_turn(&root).await;

    assert!(
        !tools_asked(&child_script, 0)
            .iter()
            .any(|name| name == "web_fetch")
    );
    assert!(the_one(&answers).contains("Network: none"), "{answers:?}");
}

/// A sub-agent never reaches wider than its root: `host` under a root at `none` is refused; asking
/// for `none` cannot hold at `unrestricted`, whose shell is not sandboxed, unless the call also
/// lowers the level; and a bare spawn under a root at `none` holds `none` at `unrestricted` too, as
/// the root does, with the answer saying what the cut holds there.
#[tokio::test(start_paused = true)]
async fn a_worker_cannot_widen_the_network_and_none_needs_a_sandboxed_level() {
    let install = an_install_enabling(THREE_LEVELS, "");
    let places = places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, ..) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Unrestricted, &places.work, Vec::new()),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({"prompt": "look", "network": "none"}),
            ),
            spawn_round(
                "s2",
                serde_json::json!({"prompt": "look", "network": "wifi"}),
            ),
            spawn_round(
                "s3",
                serde_json::json!({"prompt": "look", "network": "none", "permission": "workspace"}),
            ),
            text_round("done"),
        ],
    )
    .await;
    scripts.give_child(vec![text_round("looked")]);

    let answers = answered_in_a_turn(&root).await;

    let [unsandboxed, unknown, sandboxed] = answers.as_slice() else {
        panic!("three calls answered: {answers:?}");
    };
    assert!(
        unsandboxed.contains("cannot hold at `unrestricted`"),
        "{unsandboxed}"
    );
    assert!(
        unknown.contains("'wifi' is not a network setting"),
        "{unknown}"
    );
    assert!(
        sandboxed.starts_with("Agent: "),
        "`none` holds at a sandboxed level: {sandboxed}"
    );

    // A root at `none`, which only its process's configuration sets.
    let install = an_install_enabling(THREE_LEVELS, "network = \"none\"\n");
    let places = self::places(&install);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, ..) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Unrestricted, &places.work, Vec::new()),
        vec![
            spawn_round(
                "s1",
                serde_json::json!({"prompt": "look", "network": "host", "permission": "workspace"}),
            ),
            spawn_round("s2", serde_json::json!({"prompt": "look"})),
            text_round("done"),
        ],
    )
    .await;
    let child_script = scripts.give_child(vec![text_round("looked")]);

    let answers = answered_in_a_turn(&root).await;

    let [wider, inherited] = answers.as_slice() else {
        panic!("two calls answered: {answers:?}");
    };
    assert!(wider.contains("above your own `none`"), "{wider}");
    assert!(
        !tools_asked(&child_script, 0)
            .iter()
            .any(|name| name == "web_fetch"),
        "an inherited `none` is what the root holds, at `unrestricted` too"
    );
    assert!(
        inherited.contains("Network: none (web_fetch)\n"),
        "{inherited}"
    );
}

/// A follow-up narrows the recorded network to its root's setting now, as it narrows the level: a
/// `none` the installation has adopted since reaches a sub-agent spawned under `host`. A root's
/// setting is its process's, so the follow-up comes after a restart on the new configuration.
#[tokio::test(start_paused = true)]
async fn a_followup_narrows_the_network_to_the_parents_setting_now() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        spawn_round("s1", serde_json::json!({"prompt": "wait"})),
        text_round("spawned"),
    ])
    .await;
    let child_script = scripts.give_child(vec![text_round("spawned"), text_round("again")]);
    let answers = answered_in_a_turn(&root).await;
    let answer = the_one(&answers);
    assert!(!answer.contains("Network:"), "{answer}");
    let child = agent_named(answer);
    within(root.release(Undelivered::Stay))
        .await
        .expect("released");
    within(runtime.shutdown()).await;

    std::fs::write(
        install.config_file(),
        permissions_enabling(TWO_LEVELS, "network = \"none\"\n"),
    )
    .expect("config.toml");
    let runtime = install.runtime(&scripts).await;
    scripts.give(root_id, vec![
        follow_up_round("f1", child),
        text_round("followed up"),
    ]);
    let root = runtime.session(root_id);
    let answers = answered_in_a_turn(&root).await;

    let answer = the_one(&answers);
    assert!(states_no_network(answer), "{answer}");
    assert!(
        tools_asked(&child_script, 0)
            .iter()
            .any(|name| name == "web_fetch"),
        "spawned under `host`, the sub-agent held `web_fetch`"
    );
    assert!(
        !tools_asked(&child_script, 1)
            .iter()
            .any(|name| name == "web_fetch")
    );
}

/// A follow-up keeps a network the spawn narrowed below its root's: a sub-agent spawned at `none`
/// under a root at `host` is followed up at `none`, since its root's setting is a ceiling and not
/// the network it runs at.
#[tokio::test(start_paused = true)]
async fn a_followup_keeps_a_network_the_spawn_narrowed_below_the_parents() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        spawn_round(
            "s1",
            serde_json::json!({"prompt": "wait", "network": "none"}),
        ),
        text_round("spawned"),
    ])
    .await;
    let child_script = scripts.give_child(vec![text_round("spawned"), text_round("again")]);
    let answers = answered_in_a_turn(&root).await;
    let child = agent_named(the_one(&answers));
    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![follow_up_round("f1", child), text_round("followed up")],
    )
    .await;
    let answers = answered_in_a_turn(&root).await;

    let answer = the_one(&answers);
    assert!(states_no_network(answer), "{answer}");
    let asked = tools_asked(&child_script, 1);
    assert!(
        !asked.iter().any(|name| name == "web_fetch")
            && asked.iter().any(|name| name == "file_read"),
        "{asked:?}"
    );
}

/// A restriction the configuration has gained since a sub-agent was spawned still reaches it on a
/// follow-up, and so does its spawner's lack of memory: the spawn terms are a floor on restriction,
/// not a license to ignore what the operator has since decided. The narrowing is made in memory:
/// the stored terms still record the spawn's, so a configuration loosened later restores them
/// rather than leaving the sub-agent narrowed for good.
#[tokio::test(start_paused = true)]
async fn followup_applies_denials_config_gained_since_the_spawn() {
    let install = Install::with(
        "\n[subagents]\ndisabled_servers = [\"mekabridge\"]\ndisabled_tools = [\"file_find\"]\n",
    );
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, root_id) = a_root(&install, &scripts, &runtime, Vec::new()).await;
    // A sub-agent granted no memory that may follow up on its own, and its sub-agent, whose terms
    // predate the configuration's denials and grant it the whole store.
    let seeded = |parent: Uuid, terms: SubagentSpec| {
        let store = store.clone();
        let directory = install.work();
        async move {
            let (id, lock) = store
                .create_child_session_for_test(
                    parent,
                    Some(directory),
                    Vec::new(),
                    Some(serde_json::to_string(&terms).expect("the terms")),
                    "read".to_string(),
                    "test-profile".to_string(),
                )
                .await
                .expect("a sub-agent's row");
            drop(lock);
            id
        }
    };
    let mut spawner = meka_tools::subagent::testing::bare_spec_for_test(
        Permission::Read,
        vec![Permission::Read],
        meka_base::config::MemoryAccess::None,
    );
    spawner.remaining_depth = 1;
    let worker = seeded(root_id, spawner).await;
    let granted = meka_tools::subagent::testing::bare_spec_for_test(
        Permission::Read,
        vec![Permission::Read],
        meka_base::config::MemoryAccess::Write,
    );
    let child = seeded(worker, granted.clone()).await;
    within(root.release(Undelivered::Stay))
        .await
        .expect("released");
    scripts.give(root_id, vec![
        follow_up_round("f1", worker),
        text_round("done"),
    ]);
    scripts.give(worker, vec![
        follow_up_round("f2", child),
        text_round("asked"),
    ]);
    let child_script = scripts.give(child, vec![text_round("ok")]);
    let root = runtime.session(root_id);

    let answers = answered_in_a_turn(&root).await;

    assert_eq!(agent_named(the_one(&answers)), worker);
    let asked = tools_asked(&child_script, 0);
    assert!(
        asked.iter().any(|name| name == "file_read")
            && !asked
                .iter()
                .any(|name| name == "file_find" || name.starts_with("memory_")),
        "the denial and the spawner's lack of memory reach the sub-agent: {asked:?}"
    );
    let recorded = terms_of(&store, child).await;
    assert!(recorded.terms_for_test().denied_servers.is_empty());
    assert!(recorded.terms_for_test().denied_tools.is_empty());
    assert_eq!(
        recorded.terms_for_test().memory,
        meka_base::config::MemoryAccess::Write
    );
    assert_eq!(recorded, granted, "the stored terms are the spawn's");
}

/// A `[subagents].max_depth` lowered since a sub-agent was spawned reaches it on a follow-up: one
/// whose terms let it nest is followed up under `max_depth = 1`, which lets the root spawn and
/// nothing below it, and is given no `agent_spawn`. The stored terms still record the spawn's.
#[tokio::test(start_paused = true)]
async fn followup_applies_a_max_depth_lowered_since_the_spawn() {
    let install = Install::with("\n[subagents]\nmax_depth = 1\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let (root, root_id) = a_root(&install, &scripts, &runtime, Vec::new()).await;
    // As a spawn under the default `max_depth = 3` records them.
    let mut granted = meka_tools::subagent::testing::bare_spec_for_test(
        Permission::Read,
        vec![Permission::Read],
        meka_base::config::MemoryAccess::None,
    );
    granted.remaining_depth = 2;
    let (worker, lock) = store
        .create_child_session_for_test(
            root_id,
            Some(install.work()),
            Vec::new(),
            Some(serde_json::to_string(&granted).expect("the terms")),
            "read".to_string(),
            "test-profile".to_string(),
        )
        .await
        .expect("a sub-agent's row");
    drop(lock);
    within(root.release(Undelivered::Stay))
        .await
        .expect("released");
    scripts.give(root_id, vec![
        follow_up_round("f1", worker),
        text_round("done"),
    ]);
    let worker_script = scripts.give(worker, vec![text_round("ok")]);
    let root = runtime.session(root_id);

    let answers = answered_in_a_turn(&root).await;

    assert_eq!(agent_named(the_one(&answers)), worker);
    let asked = tools_asked(&worker_script, 0);
    assert!(
        asked.iter().any(|name| name == "file_read")
            && !asked.iter().any(|name| name.starts_with("agent_")),
        "under `max_depth = 1` the followed-up sub-agent spawns nothing: {asked:?}"
    );
    assert_eq!(
        terms_of(&store, worker).await,
        granted,
        "the stored terms are the spawn's"
    );
}

// A sub-agent's life, its grants, its steers and what its requests say.

/// What an installation's `config.toml` adds for its sessions to ask for whole replies.
const UNSTREAMED: &str = "\n[display]\nstream = false\n";

/// `install`, its standing instructions written where it reads them: what a root on it holds and
/// may pass on.
fn instructed(install: Install) -> Install {
    std::fs::write(
        install.config_file().with_file_name("instructions.md"),
        "Answer in English.\n",
    )
    .expect("instructions.md");
    install
}

/// The root `root`, whose id is `id`, released and opened again as `options` asks on `rounds`: its
/// handle and its script. A root's script is given as it opens, so a call naming a sub-agent the
/// root spawned is scripted on its next opening.
async fn opened_again(
    scripts: &Arc<Scripts>,
    runtime: &Runtime,
    root: SessionHandle,
    id: Uuid,
    options: OpenOptions,
    rounds: Vec<Vec<MockEvent>>,
) -> (SessionHandle, Arc<MockProvider>) {
    within(root.release(Undelivered::Stay))
        .await
        .expect("released");
    let script = scripts.give(id, rounds);
    let handle = runtime.session_with(id, options);
    within(handle.status()).await.expect("resident");
    (handle, script)
}

/// The terms the one sub-agent a root on `install` spawns with `arguments` records.
async fn spawned_with(install: &Install, arguments: serde_json::Value) -> SubagentSpec {
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _) = a_root(install, &scripts, &runtime, vec![
        tool_round(vec![call("s1", "agent_spawn", arguments)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("spawned")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;
    terms_of(&runtime.store_for_test(), child).await
}

/// The terms of the grandchild a root's sub-agent spawns asking for both grants, the sub-agent
/// spawned with `arguments` by a root that holds the memory store and the instructions.
async fn a_grandchild_s_terms(arguments: serde_json::Value) -> SubagentSpec {
    let install = instructed(Install::new());
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![call("s1", "agent_spawn", arguments)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![
        tool_round(vec![call(
            "s2",
            "agent_spawn",
            serde_json::json!({
                "prompt": "grandchild task",
                "memory": "read",
                "instructions": "inherit",
            }),
        )]),
        text_round("worker done"),
    ]);
    scripts.give_child(vec![text_round("grandchild done")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;

    let tree = runtime
        .store_for_test()
        .load_session_tree(root_id)
        .await
        .expect("the tree");
    assert_eq!(tree.len(), 3, "the root, its sub-agent and the grandchild");
    let worker = tree
        .iter()
        .find(|row| row.parent_id == Some(root_id))
        .expect("the sub-agent");
    let grandchild = tree
        .iter()
        .find(|row| row.parent_id == Some(worker.id))
        .expect("the sub-agent spawned one");
    terms_of(&runtime.store_for_test(), grandchild.id).await
}

/// The text blocks of the last user message of a request, in order.
pub(crate) fn last_user_text_blocks(request: &[meka_base::conversation::Message]) -> Vec<String> {
    request
        .iter()
        .rev()
        .find(|message| message.role == meka_base::conversation::Role::User)
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    meka_base::conversation::ContentBlock::Text { text, .. }
                    | meka_base::conversation::ContentBlock::Inbox { text, .. } => {
                        Some(text.clone())
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What `events` is told, after `seen`, up to the record of the run of the sub-agent `child` as
/// completed and the sub-agent's end, whichever of them `seen` does not hold already: `seen` and
/// what follows, and the report that record holds.
async fn until_reported(
    events: &mut Subscription,
    child: Uuid,
    mut seen: Vec<Arc<Event>>,
) -> (Vec<Arc<Event>>, String) {
    let reported = |event: &Event| match event {
        Event::Task(task)
            if task.subagent_id == Some(child) && task.status == TaskStatus::Completed =>
        {
            Some(task.outcome.clone().expect("a completed run's report"))
        }
        _ => None,
    };
    let ended = |event: &Event| matches!(event, Event::Child(ChildEvent::Ended { child: gone }) if *gone == child);
    let mut report = seen.iter().find_map(|event| reported(event));
    let mut gone = seen.iter().any(|event| ended(event));
    while report.is_none() || !gone {
        let event = next(events).await.event;
        report = report.or_else(|| reported(&event));
        gone |= ended(&event);
        seen.push(event);
    }
    (seen, report.unwrap_or_default())
}

/// Wait until the sub-agent `watching` observes, attached with `snapshot`, has streamed `text`.
async fn until_streamed(
    watching: &mut Subscription,
    snapshot: &crate::event::Snapshot,
    text: &str,
) {
    let says = |part: &PartEvent| {
        matches!(
            part,
            PartEvent::Delta {
                delta: crate::event::PartDelta::Text(said),
                ..
            } if said.contains(text)
        )
    };
    if snapshot
        .turn
        .as_ref()
        .is_some_and(|turn| turn.reply.iter().any(says))
    {
        return;
    }
    loop {
        if let Event::Part(part) = &*next(watching).await.event
            && says(part)
        {
            return;
        }
    }
}

/// A detached spawn's start step writes the sub-agent's row under its root with its terms,
/// registers it running and names it: all of it there once the call has returned and while the run
/// it detached is held before its first step. The sub-agent is steered by the id it named; its turn
/// takes the steer in, none of its activity reaches its root, not even a live call that bears the
/// id the detached call returned with, and the registration ends as the sub-agent closes.
///
/// A detached follow-up's start step names the sub-agent it resumes the same way.
#[tokio::test(start_paused = true)]
async fn a_detached_spawn_starts_a_recorded_running_worker_it_names() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "count the files", true)]),
        text_round("spawned"),
        // The id the detached call returned with, on a call that is live while the sub-agent
        // calls a tool: activity sent under the returned id would land on it.
        tool_round(vec![spawning("s1", "wait", false)]),
        text_round("waited"),
    ])
    .await;
    let counts = tokio_util::sync::CancellationToken::new();
    let carries_on = tokio_util::sync::CancellationToken::new();
    let first = scripts.give_child(vec![
        held_before(
            &counts,
            tool_round(vec![call(
                "read-1",
                "checklist_read",
                serde_json::json!({}),
            )]),
        ),
        text_round("counted"),
        held_before(&carries_on, text_round("carried on")),
    ]);
    let waits = tokio_util::sync::CancellationToken::new();
    let second = scripts.give_child(vec![held_until(&waits)]);
    let running = runtime.assembly().running_subagents.clone();
    let store = runtime.store_for_test();
    let mut events = watch(&root).await;
    let first_step = Arc::new(Held::default());
    runtime.hold_children_for_test(ChildHolds {
        turn: Some(Arc::clone(&first_step)),
        ..ChildHolds::default()
    });

    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    within(first_step.reached.notified()).await;
    runtime.hold_children_for_test(ChildHolds::default());
    let Some(ChildEvent::Started { child, .. }) = children_told(&seen).first().cloned() else {
        panic!("a sub-agent started: {:?}", children_told(&seen));
    };
    let named = format!("It runs sub-agent {child}.");
    assert!(
        results_of(&seen).iter().any(|said| said.contains(&named)),
        "the call returns naming the sub-agent: {:?}",
        results_of(&seen)
    );
    let tree = store.load_session_tree(root_id).await.expect("the tree");
    assert!(
        tree.iter()
            .any(|row| row.id == child && row.parent_id == Some(root_id)),
        "recorded as the root's while its run is held before its first step: {tree:?}"
    );
    assert_eq!(
        terms_of(&store, child).await.terms_for_test().permission,
        Permission::Read,
        "its terms recorded with it"
    );
    assert!(
        running.is_running_for_test(child),
        "registered running while its run is held before its first step"
    );
    assert!(
        first.streams().is_empty(),
        "the sub-agent has asked nothing yet"
    );
    first_step.open.notify_one();
    requests_reach(&first, 1).await;
    let weak = runtime.downgrade();
    within(steer_a_child(
        &weak,
        &store,
        child,
        InboxClass::Steer,
        "only the top level".to_string(),
    ))
    .await
    .expect("steered by the id the call named")
    .expect("its item");

    within(root.start(says("watch it")))
        .await
        .expect("admitted");
    started_child(&mut events).await;
    requests_reach(&second, 1).await;
    counts.cancel();
    let (mut seen, report) = until_reported(&mut events, child, Vec::new()).await;
    assert!(
        !running.is_running_for_test(child),
        "its registration ended with it"
    );
    assert!(report.contains(&format!("Agent: {child}")), "{report}");
    assert!(report.ends_with("counted"), "{report}");
    assert!(
        first.streams()[1]
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(
                block,
                ContentBlock::Inbox { text, .. } if text.contains("only the top level")
            )),
        "its turn took the steer in"
    );
    waits.cancel();
    seen.extend(until_ended(&mut events).await.0);
    assert!(
        !seen.iter().any(|event| matches!(
            &**event,
            Event::Part(PartEvent::Delta {
                delta: crate::event::PartDelta::Activity(_),
                ..
            })
        )),
        "no activity of the detached sub-agent reached the root: {seen:?}"
    );

    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", child, "carry on", true)]),
            text_round("resumed"),
            text_round("noted"),
        ],
    )
    .await;
    let mut events = watch(&root).await;
    within(root.start(says("carry on")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        matches!(
            children_told(&seen).first(),
            Some(ChildEvent::Started { child: resumed, .. }) if *resumed == child
        ),
        "{:?}",
        children_told(&seen)
    );
    assert!(
        results_of(&seen).iter().any(|said| said.contains(&named)),
        "the follow-up names the sub-agent it resumes: {:?}",
        results_of(&seen)
    );
    assert!(
        running.is_running_for_test(child),
        "registered running again"
    );
    carries_on.cancel();
    let (_, report) = until_reported(&mut events, child, Vec::new()).await;
    assert!(report.ends_with("carried on"), "{report}");
    assert!(!running.is_running_for_test(child));
}

/// A sub-agent is held to its own list in its own turn: the nudges and the cap play out in its
/// conversation, and nothing of its list or its nudges reaches its root.
#[tokio::test(start_paused = true)]
async fn a_worker_is_nudged_on_its_own_list_and_its_parent_sees_none_of_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "reply pong", false)]),
        text_round("done"),
    ])
    .await;
    // The sub-agent adds an item and then answers four times without touching it: three nudges,
    // then the cap lets its turn end.
    let mut rounds = vec![tool_round(vec![call(
        "add-1",
        "checklist_add",
        serde_json::json!({"items": ["reply pong"]}),
    )])];
    rounds.extend((0..4).map(|_| text_round("pong")));
    scripts.give_child(rounds);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;

    let Some(ChildEvent::Started { child, .. }) = children_told(&seen).first().cloned() else {
        panic!("a sub-agent started: {:?}", children_told(&seen));
    };
    let store = runtime.store_for_test();
    let conversation = store
        .load_conversation(child)
        .await
        .expect("its conversation")
        .conversation;
    let nudges = conversation
        .as_slice()
        .iter()
        .filter(|message| message.is_nudge())
        .count();
    assert_eq!(nudges, 3, "{:?}", conversation.as_slice());
    let leaked: Vec<String> = seen
        .iter()
        .filter_map(|event| match &**event {
            Event::Checklist(items) => Some(format!("a list: {items:?}")),
            Event::Notice(notice) if notice.text.starts_with("Checklist:") => {
                Some(notice.text.clone())
            }
            _ => None,
        })
        .collect();
    assert!(
        leaked.is_empty(),
        "the sub-agent's list is its own: {leaked:?}"
    );
    let root_conversation = store
        .load_conversation(root_id)
        .await
        .expect("the root's")
        .conversation;
    assert!(
        !root_conversation
            .as_slice()
            .iter()
            .any(|message| message.is_nudge()),
        "nothing nudged the root: {:?}",
        root_conversation.as_slice()
    );
}

/// A spawn, a follow-up and a delete through the runtime: the spawn reports what the sub-agent
/// said under its id, at the level it asked for below its root's; its spend is its root's and
/// its turn is not one of its root's turns; its row records what its turn measured, and the
/// follow-up's request is gauged at that, on the history of its first turn and as the second of its
/// runs; the delete takes its row and leaves its root's.
#[tokio::test(start_paused = true)]
async fn spawn_followup_and_delete_round_trip() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id, _) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        OpenOptions {
            level: Some(meka_base::permission::Permission::Workspace),
            ..OpenOptions::default()
        },
        vec![
            tool_round(vec![call(
                "s1",
                "agent_spawn",
                serde_json::json!({"prompt": "look into it", "permission": "read"}),
            )]),
            tool_round(vec![call("l1", "agent_list", serde_json::json!({}))]),
            text_round("listed"),
        ],
    )
    .await;
    // The first answer reports a usage, so the sub-agent's row records it and its follow-up is
    // built over that rather than a fresh zero.
    let child_script = scripts.give_child(vec![
        reporting(12_345, text_round("first answer")),
        text_round("second answer"),
    ]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;

    let results = results_of(&seen);
    let report = results
        .iter()
        .find(|said| said.contains("first answer"))
        .unwrap_or_else(|| panic!("the spawn reports what the sub-agent said: {results:?}"));
    let child = agent_named(report);
    assert!(
        results
            .iter()
            .any(|said| said.contains(&child.to_string()) && !said.contains("first answer")),
        "agent_list lists it: {results:?}"
    );
    let store = runtime.store_for_test();
    let stats = store
        .load_session_stats(root_id)
        .await
        .expect("the root's stats");
    assert_eq!(
        (stats.turns, stats.input_tokens),
        (1, 12_345),
        "the sub-agent's turn is its root's spend, not one of its root's turns"
    );
    assert_eq!(
        terms_of(&runtime.store_for_test(), child)
            .await
            .terms_for_test()
            .permission,
        meka_base::permission::Permission::Read
    );
    assert_eq!(
        store.load_context_tokens(child).await.expect("read"),
        Some(12_345),
        "its row records what its own turn measured"
    );

    let (root, _) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", child, "and then?", false)]),
            text_round("followed up"),
            tool_round(vec![deleting("d1", child)]),
            text_round("gone"),
        ],
    )
    .await;
    let mut events = watch(&root).await;
    within(root.start(says("follow it up")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;

    assert!(
        results_of(&seen)
            .iter()
            .any(|said| said.contains("second answer")),
        "{:?}",
        results_of(&seen)
    );
    // Its row carried the first turn's measurement and the follow-up's build took it as its own:
    // the follow-up's request is gauged at it, where one built from zero carries no budget at all.
    let requests = child_script.streams();
    assert_eq!(requests.len(), 2, "the spawn's turn and the follow-up's");
    let followed_up = requests[1]
        .messages
        .iter()
        .map(meka_base::conversation::Message::wire_text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        followed_up.contains("[Context budget]") && followed_up.contains("~12k"),
        "the follow-up is gauged at the row's 12,345 tokens: {followed_up}"
    );
    // Each run is numbered by the turns its own session has on record when it opens.
    assert_eq!([requests[0].worker_run, requests[1].worker_run], [
        Some(1),
        Some(2)
    ]);
    // Its own history carried into the second turn rather than starting over: its log holds both
    // tasks and the first answer.
    let transcript = format!("{:?}", store.load_events(child).await.expect("its log"));
    for said in ["look into it", "first answer", "and then?"] {
        assert!(
            transcript.contains(said),
            "its history carried over: {transcript}"
        );
    }

    within(root.start(says("delete it")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    let tree = store.load_session_tree(root_id).await.expect("the tree");
    assert!(
        tree.iter().all(|row| row.id != child),
        "the deleted sub-agent is gone from its root's tree: {tree:?}"
    );
    assert!(tree.iter().any(|row| row.id == root_id), "the root stays");
}

/// A sub-agent starts with nothing it was not given: both grants default to nothing, from a root
/// that holds the memory store and instructions it could pass on.
#[tokio::test(start_paused = true)]
async fn grants_default_to_nothing() {
    let spec = spawned_with(
        &instructed(Install::new()),
        serde_json::json!({"prompt": "go"}),
    )
    .await;
    assert_eq!(
        spec.terms_for_test().memory,
        meka_base::config::MemoryAccess::None
    );
    assert_eq!(
        spec.instructions,
        meka_base::config::InstructionAccess::None
    );
}

/// And gets exactly what it was given when its root asks.
#[tokio::test(start_paused = true)]
async fn grants_are_recorded_when_asked_for() {
    let spec = spawned_with(
        &instructed(Install::new()),
        serde_json::json!({"prompt": "go", "memory": "read", "instructions": "inherit"}),
    )
    .await;
    assert_eq!(
        spec.terms_for_test().memory,
        meka_base::config::MemoryAccess::Read
    );
    assert_eq!(
        spec.instructions,
        meka_base::config::InstructionAccess::Inherit
    );
}

/// A spawner cannot hand a sub-agent more than it holds. A root on an installation with no
/// instructions file has none to pass on, so `inherit` asked of it records none, while the memory
/// it holds is granted as asked; and a sub-agent granted no memory and no instructions grants its
/// own child neither, though its root holds both.
#[tokio::test(start_paused = true)]
async fn a_worker_cannot_grant_more_than_it_holds() {
    let spec = spawned_with(
        &Install::new(),
        serde_json::json!({"prompt": "go", "memory": "read", "instructions": "inherit"}),
    )
    .await;
    assert_eq!(
        spec.terms_for_test().memory,
        meka_base::config::MemoryAccess::Read,
        "the root holds the memory store, so the grant asked of it is made"
    );
    assert_eq!(
        spec.instructions,
        meka_base::config::InstructionAccess::None,
        "an installation with no instructions file has none to pass on"
    );

    let spec = a_grandchild_s_terms(serde_json::json!({
        "prompt": "worker task",
        "memory": "none",
        "instructions": "none",
    }))
    .await;
    assert_eq!(
        spec.terms_for_test().memory,
        meka_base::config::MemoryAccess::None,
        "a sub-agent with no memory cannot grant read"
    );
    assert_eq!(
        spec.instructions,
        meka_base::config::InstructionAccess::None,
        "and one with no instructions cannot pass them on"
    );
}

/// The same clamp for a sub-agent granted nothing by default: what its own `agent_spawn` grants
/// from is what its build hands that tool, which is its own grants, not its root's.
#[tokio::test(start_paused = true)]
async fn a_worker_granted_nothing_cannot_grant_its_own_child_anything() {
    let spec = a_grandchild_s_terms(serde_json::json!({"prompt": "worker task"})).await;
    assert_eq!(
        spec.terms_for_test().memory,
        meka_base::config::MemoryAccess::None,
        "the sub-agent held no memory, so it had none to grant"
    );
    assert_eq!(
        spec.instructions,
        meka_base::config::InstructionAccess::None,
        "and no copy of the instructions to pass on"
    );
}

/// A report redirected to a scratchpad is stored as the report alone, with no `Agent:` header;
/// one not redirected leads with the id, which is how its root reaches the sub-agent again.
#[tokio::test(start_paused = true)]
async fn a_report_redirected_to_a_scratchpad_is_stored_without_its_header() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![call(
            "s1",
            "agent_spawn",
            serde_json::json!({"prompt": "go", "scratchpad": "findings"}),
        )]),
        tool_round(vec![spawning("s2", "go", false)]),
        text_round("done"),
    ])
    .await;
    scripts.give_child(vec![text_round("the findings")]);
    scripts.give_child(vec![text_round("the findings")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;

    let entry = runtime
        .store_for_test()
        .load_scratchpad_entry(root_id, "findings")
        .await
        .expect("read")
        .expect("the redirected report's entry");
    assert_eq!(entry.trim(), "the findings", "the report alone");
    let results = results_of(&seen);
    assert!(
        results
            .iter()
            .any(|said| said.starts_with("Agent: ") && said.ends_with("the findings")),
        "{results:?}"
    );
}

/// A steer written to a sub-agent that is not at work waits in its inbox; the next follow-up's
/// opening carries it after the follow-up's own words, and delivers it.
#[tokio::test(start_paused = true)]
async fn a_steer_written_after_a_worker_finished_opens_its_next_followup() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, child) = a_root_with_a_child(&install, &scripts, &runtime, |child| {
        vec![
            tool_round(vec![steering("t1", child, "check the dates too", false)]),
            text_round("steered"),
            tool_round(vec![following_up("f1", child, "and then?", false)]),
            text_round("done"),
        ]
    })
    .await;
    let child_script = scripts.give(child, vec![text_round("second answer")]);
    let mut events = watch(&root).await;
    within(root.start(says("steer it")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    let queued = format!("Queued for sub-agent {child}.");
    assert!(
        results_of(&seen)
            .iter()
            .any(|said| said.starts_with(&queued)),
        "{:?}",
        results_of(&seen)
    );
    let store = runtime.store_for_test();
    assert_eq!(
        store
            .inbox_store()
            .list_open(child)
            .await
            .expect("list")
            .len(),
        1,
        "the message waits in the sub-agent's inbox"
    );

    within(root.start(says("follow it up")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    let requests = child_script.streams();
    let blocks = last_user_text_blocks(&requests[0].messages);
    assert_eq!(blocks.len(), 2, "the words, then the steer: {blocks:?}");
    assert_eq!(blocks[0], "and then?");
    assert!(
        blocks[1].starts_with("[Message from your parent agent, arrived ")
            && blocks[1].ends_with("]\ncheck the dates too"),
        "{}",
        blocks[1]
    );
    assert!(
        store
            .inbox_store()
            .list_open(child)
            .await
            .expect("list")
            .is_empty(),
        "the follow-up's accepted request delivered it"
    );
}

/// A steer written while a sub-agent runs lands at its next round boundary, after that round's
/// tool results, without its root waiting for anything.
#[tokio::test(start_paused = true)]
async fn a_steer_written_while_a_worker_runs_lands_after_its_next_round() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, child) = a_root_with_a_child(&install, &scripts, &runtime, |child| {
        vec![
            tool_round(vec![following_up("f1", child, "look into it", true)]),
            text_round("asked"),
            tool_round(vec![steering("t1", child, "narrow it to 2026", false)]),
            text_round("steered"),
            text_round("noted"),
        ]
    })
    .await;
    // The sub-agent's first round holds until the steer is written, so its tool runs after it;
    // the boundary after that tool is where the steer lands.
    let written = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give(child, vec![
        held_before(
            &written,
            tool_round(vec![call(
                "call-0",
                "does_not_exist",
                serde_json::json!({}),
            )]),
        ),
        text_round("done"),
    ]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    // A steer written ahead of the opening is part of it, which no round boundary then carries:
    // the steer waits for the first request to be out, where the gate holds it.
    requests_reach(&child_script, 1).await;
    within(root.start(says("steer it")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    written.cancel();
    let (_, report) = until_reported(&mut events, child, Vec::new()).await;

    assert!(report.contains("done"), "{report}");
    let requests = child_script.streams();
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
    let blocks = last_user_text_blocks(&requests[1].messages);
    assert_eq!(blocks.len(), 1, "one steer, one block: {blocks:?}");
    assert!(
        blocks[0].contains("while you were working]\nnarrow it to 2026"),
        "{}",
        blocks[0]
    );
}

/// With `interrupt`, its root does not wait for the answer a sub-agent is writing either: the call
/// says it stops the answer, the request is cut before the clock moves, what had streamed stays as
/// the sub-agent's answer so far, and the message is the next thing it reads, delivered by the
/// request after the cut, all inside its one turn.
#[tokio::test(start_paused = true)]
async fn an_interrupt_from_the_parent_cuts_the_answer_a_worker_is_writing() {
    let install = Install::with("\n[background]\nenabled = true\n");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, _, child) = a_root_with_a_child(&install, &scripts, &runtime, |child| {
        vec![
            tool_round(vec![following_up("f1", child, "write the report", true)]),
            text_round("asked"),
            tool_round(vec![steering("t1", child, "stop, summarize instead", true)]),
            text_round("steered"),
            text_round("noted"),
        ]
    })
    .await;
    // Never let go: only the cut ends the answer.
    let never = tokio_util::sync::CancellationToken::new();
    let child_script = scripts.give(child, vec![
        vec![
            MockEvent::Text {
                text: "half of the report".to_string(),
            },
            MockEvent::Hold {
                gate: never.clone(),
            },
            MockEvent::Text {
                text: " and the rest, never sent".to_string(),
            },
            MockEvent::MessageEnd {
                stop_reason: meka_provider::mock::MockStopReason::EndTurn,
            },
        ],
        text_round("done"),
    ]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    requests_reach(&child_script, 1).await;
    // Past the first text, so there is an answer under way to cut.
    let mut watching = within(runtime.observe(child, Observer::default()))
        .await
        .expect("attached");
    let Event::Attached(snapshot) = &*next(&mut watching).await.event else {
        panic!("the snapshot comes first");
    };
    until_streamed(&mut watching, snapshot, "half of the report").await;
    let from = tokio::time::Instant::now();

    within(root.start(says("interrupt it")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    within(child_script.streams_reach(2)).await;
    assert_eq!(from.elapsed(), Duration::ZERO, "cut before the clock moves");
    let queued = format!("Queued for sub-agent {child}.");
    let results = results_of(&seen);
    let said = results
        .iter()
        .find(|said| said.starts_with(&queued))
        .unwrap_or_else(|| panic!("{results:?}"));
    assert!(said.contains("stops the answer it is writing"), "{said}");
    // The run may end ahead of the turn that cut it.
    let (_, report) = until_reported(&mut events, child, seen).await;
    assert!(report.contains("done"), "{report}");

    let requests = child_script.streams();
    assert_eq!(requests.len(), 2, "the cut request and the one after it");
    let tail = &requests[1].messages;
    let partial = &tail[tail.len() - 2];
    assert_eq!(partial.role, meka_base::conversation::Role::Assistant);
    assert_eq!(partial.text_content(), "half of the report");
    let blocks = last_user_text_blocks(tail);
    assert_eq!(
        blocks.len(),
        1,
        "the message is the next thing it reads: {blocks:?}"
    );
    assert!(
        blocks[0].starts_with("[Message from your parent agent, arrived ")
            && blocks[0].contains("while you were working]\nstop, summarize instead"),
        "{}",
        blocks[0]
    );
    assert!(
        runtime
            .store_for_test()
            .inbox_store()
            .list_open(child)
            .await
            .expect("list")
            .is_empty(),
        "the request after the cut delivered it"
    );
}

/// A sub-agent answers its root's prompt, so every request it makes carries the prompt id of the
/// call that spawned it, and a follow-up's carries the follow-up's; the id alone, naming no origin
/// and no position, as Claude Code's sub-agent requests do. Its requests name the sub-agent in
/// Claude Code's sub-agent id shape, and a first-level one names no sub-agent above it.
#[tokio::test(start_paused = true)]
async fn a_workers_requests_carry_the_prompt_id_of_the_call_that_spawned_it() {
    // Whole replies, so the scripts record what each request named.
    let install = Install::with(UNSTREAMED);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id, spawning_script) =
        a_root_opened(&install, &scripts, &runtime, OpenOptions::default(), vec![
            tool_round(vec![call(
                "s1",
                "agent_spawn",
                serde_json::json!({"prompt": "look into it", "permission": "read"}),
            )]),
            text_round("spawned"),
        ])
        .await;
    let child_script = scripts.give_child(vec![text_round("spawned"), text_round("followed up")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let child = started_child(&mut events).await;
    until_ended(&mut events).await;

    let spawning_prompt = spawning_script.completion_prompt_ids()[0];
    assert!(
        spawning_prompt.is_some(),
        "the root's turn answers a prompt"
    );
    assert_eq!(
        child_script.completion_prompt_ids(),
        vec![spawning_prompt],
        "the spawned sub-agent's request bills to the prompt that spawned it"
    );
    assert_eq!(child_script.completion_turn_origins(), vec![None]);
    assert_eq!(child_script.completion_turn_positions(), vec![None]);
    let workers = child_script.completion_workers();
    let identity = workers[0].as_ref().expect("a sub-agent names itself");
    assert_eq!(identity.agent_id.len(), 17, "{}", identity.agent_id);
    assert!(identity.agent_id.starts_with('a'));
    assert!(
        identity.agent_id[1..]
            .chars()
            .all(|c| c.is_ascii_hexdigit())
    );
    assert_eq!(identity.parent_agent_id, None);

    let (root, following_script) = opened_again(
        &scripts,
        &runtime,
        root,
        root_id,
        OpenOptions::default(),
        vec![
            tool_round(vec![following_up("f1", child, "and then?", false)]),
            text_round("done"),
        ],
    )
    .await;
    let mut events = watch(&root).await;
    within(root.start(says("follow it up")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    let following_prompt = following_script.completion_prompt_ids()[0];
    assert_ne!(following_prompt, spawning_prompt, "two prompts");
    assert_eq!(
        child_script.completion_prompt_ids(),
        vec![spawning_prompt, following_prompt],
        "a follow-up's request bills to the prompt that asked for it"
    );
}

/// A sub-agent spawned by a sub-agent names its spawner, as Claude Code's nested sub-agent carries
/// its parent's agent id; the spawner's id is the one its own requests carry.
#[tokio::test(start_paused = true)]
async fn a_nested_workers_requests_name_the_worker_that_spawned_it() {
    let install = Install::with(UNSTREAMED);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "delegate further", false)]),
        text_round("done"),
    ])
    .await;
    let child_script = scripts.give_child(vec![
        tool_round(vec![call(
            "s2",
            "agent_spawn",
            serde_json::json!({"prompt": "look into it", "permission": "read"}),
        )]),
        text_round("delegated"),
    ]);
    let grandchild_script = scripts.give_child(vec![text_round("spawned")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;

    let tree = runtime
        .store_for_test()
        .load_session_tree(root_id)
        .await
        .expect("the tree");
    let spawner = tree
        .iter()
        .find(|row| row.parent_id == Some(root_id))
        .expect("the sub-agent")
        .id;
    let spawners = meka_provider::WorkerIdentity::agent_id_for(spawner);
    let workers = grandchild_script.completion_workers();
    let identity = workers[0].as_ref().expect("a sub-agent names itself");
    assert_eq!(identity.parent_agent_id.as_deref(), Some(spawners.as_str()));
    assert_ne!(
        Some(identity.agent_id.as_str()),
        identity.parent_agent_id.as_deref()
    );
    let own = child_script.completion_workers();
    assert_eq!(
        own[0].as_ref().map(|identity| identity.agent_id.as_str()),
        Some(spawners.as_str()),
        "the id the spawner's own requests carry"
    );
}

/// A sub-agent's requests name the conversation they belong to, which is the session at the root
/// of its family at any depth: the root's, not the sub-agent's own, and not its spawner's when the
/// spawner is a sub-agent itself.
#[tokio::test(start_paused = true)]
async fn a_workers_requests_name_the_session_at_the_root_of_its_family() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![spawning("s1", "look into it", false)]),
        text_round("done"),
    ])
    .await;
    // The sub-agent spawns one of its own, which answers, and then answers itself.
    let child_script = scripts.give_child(vec![
        tool_round(vec![call(
            "spawn-1",
            "agent_spawn",
            serde_json::json!({"prompt": "look closer", "permission": "read"}),
        )]),
        text_round("spawned"),
    ]);
    let grandchild_script = scripts.give_child(vec![text_round("looked")]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        results_of(&seen)
            .iter()
            .any(|said| said.ends_with("spawned")),
        "{:?}",
        results_of(&seen)
    );

    let named = |script: &meka_provider::mock::MockProvider| {
        script
            .streams()
            .iter()
            .map(|request| request.root_session_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        named(&child_script),
        vec![Some(root_id); 2],
        "the sub-agent's two requests"
    );
    assert_eq!(
        named(&grandchild_script),
        vec![Some(root_id)],
        "and its own sub-agent's one"
    );
}

/// Whether a sub-agent streams is its root's setting, not a rule of its own: `--no-stream` and
/// `[display].stream` are the lever for an endpoint with no SSE, so a sub-agent that streamed
/// regardless would fail on exactly the endpoint they were set for. Both ways, because a constant
/// passes either one alone.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_streams_exactly_when_its_parent_does() {
    for parent_streams in [false, true] {
        let install = if parent_streams {
            Install::new()
        } else {
            Install::with(UNSTREAMED)
        };
        let scripts = Scripts::new();
        let runtime = install.runtime(&scripts).await;
        let (root, _, root_script) =
            a_root_opened(&install, &scripts, &runtime, OpenOptions::default(), vec![
                tool_round(vec![spawning("s1", "draft a chapter", false)]),
                text_round("done"),
            ])
            .await;
        let child_script = scripts.give_child(vec![text_round("drafted")]);
        let mut events = watch(&root).await;
        within(root.start(says("delegate")))
            .await
            .expect("admitted");
        until_ended(&mut events).await;

        assert_eq!(
            root_script.streams().is_empty(),
            !parent_streams,
            "the root streams as its installation says"
        );
        assert_eq!(
            child_script.streams().len(),
            usize::from(parent_streams),
            "streamed requests under a root with streaming = {parent_streams}"
        );
        assert_eq!(
            child_script.completions().len(),
            usize::from(!parent_streams),
            "whole-reply requests under a root with streaming = {parent_streams}"
        );
    }
}

/// A sub-agent that compacts in the middle of its turn keeps its live world: the request after
/// the checkpoint holds its context, its memories, the guidance of the servers it may reach and
/// none of the one it was denied, and none of the tools it was denied, as the first did.
#[tokio::test(start_paused = true)]
async fn a_worker_retains_its_live_world_after_mid_turn_compaction() {
    let install = Install::with(
        "\n[session]\ncontext_window = 200000\n\n[[mcp.servers]]\nname = \"visible\"\ntransport = \
         \"stdio\"\ncommand = \"true\"\ndisabled = true\n\n[[mcp.servers]]\nname = \
         \"hidden\"\ntransport = \"stdio\"\ncommand = \"true\"\ndisabled = true\n",
    );
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let manager = runtime
        .assembly()
        .mcp_manager
        .clone()
        .expect("a client, always");
    for (server, guidance) in [
        ("visible", "VISIBLE SERVER GUIDANCE"),
        ("hidden", "HIDDEN SERVER GUIDANCE"),
    ] {
        manager
            .server_entry(server)
            .expect("a configured server")
            .record_instructions_for_test(Some(guidance.to_string()));
    }
    runtime
        .store_for_test()
        .memory_store(true, meka_base::config::MEMORY_INLINE_MAX_BYTES_DEFAULT)
        .write(meka_store::memory::WriteRequest {
            name: "worker-note".into(),
            description: Some("Review constraints".into()),
            priority: Some(0),
            tags: None,
            body: Some("Keep the fixture unchanged.".into()),
            load: Some(meka_base::memory::Load::Inline),
            ..meka_store::memory::WriteRequest::default()
        })
        .await
        .expect("a memory");
    let denied = [
        "checklist_add",
        "checklist_edit",
        "checklist_read",
        "memory_search",
    ];
    let (root, _) = a_root(&install, &scripts, &runtime, vec![
        tool_round(vec![call(
            "s1",
            "agent_spawn",
            serde_json::json!({
                "prompt": "Review the fixture",
                "memory": "read",
                "deny_servers": ["hidden"],
                "deny_tools": denied,
            }),
        )]),
        text_round("done"),
    ])
    .await;
    // Past the ceiling with its first round, so it compacts before its second request: the
    // checkpoint is the one whole-reply request.
    let child_script = scripts.give_child(vec![
        reporting(
            190_000,
            tool_round(vec![call(
                "load",
                "tool_load",
                serde_json::json!({"name": "file_read"}),
            )]),
        ),
        tool_round(vec![call(
            "summary",
            "context_replace",
            serde_json::json!({"summary": "Continue reviewing the fixture."}),
        )]),
        text_round("report"),
    ]);
    let mut events = watch(&root).await;
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        results_of(&seen)
            .iter()
            .any(|said| said.ends_with("report")),
        "{:?}",
        results_of(&seen)
    );

    let requests = child_script.streams();
    assert_eq!(requests.len(), 2, "it goes on after the checkpoint");
    assert_eq!(child_script.completions().len(), 1, "one checkpoint");
    assert!(
        requests[1].messages[0]
            .wire_text()
            .contains("[Conversation summary from session compaction]")
    );
    for request in &requests {
        let context = request
            .messages
            .iter()
            .map(meka_base::conversation::Message::wire_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(context.contains("[Execution context]"), "{context}");
        assert!(context.contains("Image input: enabled"), "{context}");
        assert!(context.contains("[Tool discovery]"), "{context}");
        assert!(context.contains("mcp_resource_list"), "{context}");
        assert!(context.contains("worker-note"), "{context}");
        assert!(context.contains("Keep the fixture unchanged."), "{context}");
        assert_eq!(
            context.matches("VISIBLE SERVER GUIDANCE").count(),
            1,
            "{context}"
        );
        assert!(!context.contains("HIDDEN SERVER GUIDANCE"), "{context}");
        for name in denied {
            assert!(
                !request.system_prompt.contains(name),
                "{}",
                request.system_prompt
            );
            assert!(!context.contains(name), "{context}");
            assert!(!request.tools.iter().any(|tool| tool.name == name));
        }
        let read = request
            .tools
            .iter()
            .find(|tool| tool.name == "file_read")
            .expect("the read tool");
        assert!(!request.system_prompt.contains(&read.description));
    }
}

/// A sub-agent reads and edits through its root's file service: the editor attached to the root
/// serves the sub-agent's read and takes its edit, and the disk is left as it was.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_reads_and_edits_through_its_root_s_file_service() {
    let install = Install::new();
    let work = meka_base::workspace::canonical_for_test(install.work());
    let path = work.join("notes.txt");
    std::fs::write(&path, "disk text").expect("written");
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (root, ..) = a_root_opened(
        &install,
        &scripts,
        &runtime,
        opening(Permission::Workspace, &work, Vec::new()),
        vec![
            tool_round(vec![spawning("s1", "edit the notes", false)]),
            text_round("done"),
        ],
    )
    .await;
    scripts.give_child(vec![
        tool_round(vec![call(
            "e1",
            "file_edit",
            serde_json::json!({
                "path": path.display().to_string(),
                "old_string": "text",
                "new_string": "edited",
                "force": true,
            }),
        )]),
        text_round("edited"),
    ]);
    let editor = Arc::new(crate::prompt::tests::Editor::holding(&path, "buffer text"));
    let mut events = within(root.attach(Observer {
        files: Some(editor.clone()),
        ..Observer::default()
    }))
    .await
    .expect("attached");
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    assert_eq!(editor.written(), vec![(
        path.clone(),
        "buffer edited".to_string()
    )]);
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "disk text");
}

// What a sub-agent's events tell its own stream and its parent's.

/// A sub-agent's events over a recorder of its own stream and one of its parent's, run under the
/// parent's call `call`.
fn child_events(call: Option<&str>) -> (ChildEngineEvents, Arc<Recorder>, Arc<Recorder>) {
    let own = Arc::new(Recorder::new());
    let parent = Arc::new(Recorder::new());
    let events = ChildEngineEvents::new(own.clone(), parent.clone(), call.map(str::to_string));
    (events, own, parent)
}

/// The sub-agent starting a call of `name`, shown by `summary`.
fn call_started(name: &str, summary: Option<&str>) -> EngineEvent {
    EngineEvent::ToolCallStarted {
        id: format!("child_{name}"),
        name: name.to_string(),
        input: serde_json::json!({}),
        display_summary: summary.map(str::to_string),
        unparsed: None,
    }
}

/// The activity record is a display aid; a panic that poisoned its lock elsewhere must not blank
/// the parent's view of the sub-agent for the rest of the run.
#[test]
fn activity_is_still_recorded_after_the_lock_was_poisoned() {
    let (events, ..) = child_events(Some("call-1"));
    std::thread::scope(|scope| {
        let poisoner = scope.spawn(|| {
            let _held = events.activity.lock().expect("not yet poisoned");
            panic!("poison the activity lock");
        });
        assert!(poisoner.join().is_err(), "the panic is the point");
    });
    assert!(events.activity.is_poisoned());
    assert_eq!(
        events.record_activity("file_read: a.txt".to_string()),
        "file_read: a.txt"
    );
}

/// A sub-agent's words, reasoning, results and turn are its own stream's: every event reaches its
/// own sink, and none its parent's.
#[tokio::test]
async fn a_sub_agent_s_chrome_is_its_own_stream_s_alone() {
    let (events, own, parent) = child_events(Some("spawn-1"));
    events
        .emit(EngineEvent::TurnStarted {
            turn_id: Uuid::nil(),
        })
        .await;
    events
        .emit(EngineEvent::AssistantTextDelta("ignored".to_string()))
        .await;
    events
        .emit(EngineEvent::ThinkingDelta("hmm".to_string()))
        .await;
    events.emit(EngineEvent::TurnFinished).await;
    assert_eq!(own.events().len(), 4, "{:?}", own.events());
    assert!(parent.events().is_empty(), "{:?}", parent.events());
}

/// Each call a sub-agent starts is a line of the activity of the call that runs it, sent whole each
/// time, since ACP replaces a call's content; its own stream gets the call itself.
#[tokio::test]
async fn a_sub_agent_s_calls_are_the_activity_of_the_call_that_runs_it() {
    let (events, own, parent) = child_events(Some("spawn-1"));
    for (name, summary) in [
        ("file_read", Some("/etc/hosts")),
        ("file_find", Some("**/*.rs")),
        ("checklist_read", None),
    ] {
        events.emit(call_started(name, summary)).await;
    }
    assert_eq!(own.events().len(), 3, "{:?}", own.events());
    let shown = parent.events();
    assert_eq!(shown.len(), 3, "one update per call: {shown:?}");
    let EngineEvent::SubAgentActivity {
        tool_call_id,
        summary,
    } = &shown[2]
    else {
        panic!("an activity update: {shown:?}");
    };
    assert_eq!(tool_call_id, "spawn-1");
    assert_eq!(
        summary,
        "file_read: /etc/hosts\nfile_find: **/*.rs\nchecklist_read"
    );
}

/// The activity keeps its last twenty lines: the oldest go, not the newest.
#[tokio::test]
async fn a_sub_agent_s_activity_keeps_its_last_twenty_lines() {
    let (events, _, parent) = child_events(Some("spawn-1"));
    let total = MAX_ACTIVITY_LINES + 5;
    for place in 0..total {
        events
            .emit(call_started("file_read", Some(&format!("/file{place}"))))
            .await;
    }
    let shown = parent.events();
    let Some(EngineEvent::SubAgentActivity { summary, .. }) = shown.last() else {
        panic!("an activity update: {shown:?}");
    };
    let lines: Vec<&str> = summary.lines().collect();
    assert_eq!(lines.len(), MAX_ACTIVITY_LINES);
    assert_eq!(
        lines[0],
        format!("file_read: /file{}", total - MAX_ACTIVITY_LINES)
    );
}

/// A sub-agent run with no live view open on its call, one in the background, shows no activity:
/// there is no call to attach it to, and an id guessed at would name whatever it names next.
#[tokio::test]
async fn a_sub_agent_run_with_no_live_view_shows_no_activity() {
    let (events, own, parent) = child_events(None);
    events
        .emit(call_started("file_read", Some("/etc/hosts")))
        .await;
    assert_eq!(own.events().len(), 1);
    assert!(parent.events().is_empty(), "{:?}", parent.events());
}

/// A grandchild's activity is already a line of this sub-agent's own (its `agent_spawn` call), so
/// it is not sent on: two writers would fight over one call's content.
#[tokio::test]
async fn a_grandchild_s_activity_is_not_sent_on() {
    let (events, own, parent) = child_events(Some("spawn-1"));
    events
        .emit(EngineEvent::SubAgentActivity {
            tool_call_id: "spawn-nested".to_string(),
            summary: "file_read: /deep".to_string(),
        })
        .await;
    assert_eq!(own.events().len(), 1);
    assert!(parent.events().is_empty(), "{:?}", parent.events());
}

/// A call composing and a call's output are keyed by the sub-agent's own call ids, which no
/// observer of the parent was told of: neither reaches the parent, where state opened on such an id
/// would never be closed.
#[tokio::test]
async fn a_sub_agent_s_composing_and_output_are_not_its_parent_s() {
    let (events, own, parent) = child_events(Some("spawn-1"));
    events
        .emit(EngineEvent::ToolCallComposing {
            id: "child_call".to_string(),
            name: "file_read".to_string(),
        })
        .await;
    events
        .emit(EngineEvent::ToolCallOutputDelta {
            id: "child_call".to_string(),
            chunk: "building...".to_string(),
        })
        .await;
    assert_eq!(own.events().len(), 2);
    assert!(parent.events().is_empty(), "{:?}", parent.events());
}

/// An advisory notice about a sub-agent's request, an image redaction among them, reaches its
/// parent as it is, as well as its own stream: the sub-agent's report has no place to say it.
#[tokio::test]
async fn a_sub_agent_s_advisory_notice_reaches_its_parent() {
    let (events, own, parent) = child_events(None);
    events
        .emit(EngineEvent::Notice(meka_base::ports::Notice::info(
            "redacted 2 images",
        )))
        .await;
    assert_eq!(own.events().len(), 1);
    let shown = parent.events();
    let [EngineEvent::Notice(notice)] = shown.as_slice() else {
        panic!("the notice alone: {shown:?}");
    };
    assert_eq!(notice.text, "redacted 2 images");
    assert_eq!(notice.level, meka_base::ports::NoticeLevel::Info);
}

/// A stage direction is about the sub-agent's own turn: its checklist nudge, shown in the parent's
/// transcript, would read as a note on the parent's turn and the parent's list.
#[tokio::test]
async fn a_sub_agent_s_stage_direction_stays_its_own() {
    let (events, own, parent) = child_events(Some("spawn-1"));
    events
        .emit(EngineEvent::Notice(
            meka_base::ports::Notice::checklist_nudged(1, 1, 3),
        ))
        .await;
    events
        .emit(EngineEvent::Notice(
            meka_base::ports::Notice::checklist_left_open(1, 3, false),
        ))
        .await;
    assert_eq!(own.events().len(), 2);
    assert!(parent.events().is_empty(), "{:?}", parent.events());
}

/// Events that keep the reasoning they are told, so a retry after it would show it twice.
struct KeepsReasoning;

#[async_trait]
impl Events for KeepsReasoning {
    async fn emit(&self, _event: EngineEvent) {}

    fn may_retry_silently(&self) -> bool {
        false
    }
}

/// Whether a retry of a sub-agent's request shows nobody anything twice is its own stream's to
/// say, where its reasoning is shown: its parent is shown none of it, so its parent's answer is
/// not asked.
#[test]
fn a_sub_agent_s_retry_is_silent_when_its_own_stream_s_is() {
    let keeps = ChildEngineEvents::new(Arc::new(KeepsReasoning), Arc::new(Recorder::new()), None);
    assert!(
        !keeps.may_retry_silently(),
        "its own stream keeps reasoning"
    );
    let drops = ChildEngineEvents::new(Arc::new(Recorder::new()), Arc::new(KeepsReasoning), None);
    assert!(
        drops.may_retry_silently(),
        "its parent's keeping is not its"
    );
}

/// A sub-agent's asker names its root as the session its prompts reach, and so does the asker of a
/// sub-agent's own sub-agent: one person answers a whole tree, so an MCP server's question while
/// calls of the root's and of its sub-agents' are in flight on it has one route.
#[tokio::test(start_paused = true)]
async fn a_sub_agents_asker_names_its_root_as_the_session_its_prompts_reach() {
    let slot = Arc::new(std::sync::OnceLock::new());
    let session = Setup::new(vec![text_round("hello")])
        .asking(ClientAnswers::default())
        .asker_into(Arc::clone(&slot))
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    within(session.handle.start(says("hello")))
        .await
        .expect("admitted");
    until_ended(&mut events).await;
    let root = session.row.expect("the row");
    let asking = Arc::clone(slot.get().expect("the session's asker"));
    assert_eq!(asking.prompts_reach(), Some(root));

    let children = SessionChildren::new(
        WeakRuntime::gone_for_test(),
        asking,
        tokio::sync::mpsc::unbounded_channel().0,
    );
    let child = children.wiring(Uuid::new_v4(), &session.store);
    assert_eq!(child.asking.prompts_reach(), Some(root));
    let grandchild = child.children.wiring(Uuid::new_v4(), &session.store);
    assert_eq!(grandchild.asking.prompts_reach(), Some(root));
}
