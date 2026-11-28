//! Background runs as their session's, and the `Tasks` door: on the real engine, a script per
//! session, paused time.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use async_trait::async_trait;
use futures::FutureExt;
use meka_agent::testing::{call, tool_round};
use meka_base::{
    conversation::{ContentBlock, Conversation, PromptRetention},
    frontend::{PermissionOutcome, PermissionRequest},
    inbox::InboxState,
    turn::{CancelReason, TurnSource, TurnStatus},
};
use meka_provider::mock::{MockEvent, text_round};
use tokio::sync::Notify;

use super::*;
use crate::runtime::{
    event::{
        ChildEvent, Event, PartEvent, PromptEvent, PromptOutcome, ReadFrom, SessionState, TurnEvent,
    },
    handle::{NewTurn, SessionHandle, TurnInput, TurnOrigin, Undelivered},
    observer::{Observer, Subscription},
    process::{
        RuntimeSettings, Serves, WeakRuntime,
        tests::{Install, Scripts, lock_is_free, run_a_turn, settings, stored},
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
            .frontend
            .request_permission(PermissionRequest {
                tool_name: "deploy".to_string(),
                primary_param: None,
                input: serde_json::json!({}),
                cancellation: context.cancellation.clone(),
                tool_call: None,
                subagent_id: None,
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
        meka_tools::start_and_run(self, input, context).await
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
        Ok(meka_tools::Started::running(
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
        let closed = matches!(&*event, Event::Closed(_));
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
    result.starts_with("Error: 1 background tasks are already running, which is the limit.")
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
async fn closing_on(gate: &Arc<Gate>) -> (Opened, Pending<crate::runtime::handle::Released>) {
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
    within(session.handle.stop(None, CancelReason::Client))
        .await
        .expect("stopped");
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
        if matches!(&*next(&mut events).await.event, Event::Closed(_)) {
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

// A run's outcome claimed or put back around its end.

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

/// A run whose outcome a round's boundary claims before its session has heard the run end is told
/// once as ended: the claim is told as the run's record, and its end, which reads the same, tells
/// nothing more.
#[tokio::test(start_paused = true)]
async fn a_run_claimed_before_its_end_is_heard_is_told_once() {
    let run = Build::new(true);
    let (gate, rounds) = builds_then_gated("done");
    let session = with_runs(
        &run,
        rounds,
        vec![Arc::clone(&gate) as Arc<dyn meka_tools::Tool>],
        |setup| setup.serving_nothing().arriving_through_the_session(),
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
    // The run's row has ended and its session has not heard: the boundary claims the outcome.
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
        "told once as ended, as claimed: {ended:?}"
    );
}

/// A put-back made after the session heard the run end is told last: the run's record ends on its
/// outcome waiting again, not on the claim that was put back.
#[tokio::test(start_paused = true)]
async fn a_put_back_after_the_run_end_was_heard_is_told_last() {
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
        |setup| {
            setup
                .serving_nothing()
                .arriving_through_the_session()
                .trapped(Arc::clone(&saves))
        },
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
    // The round that carries the claimed outcome is held in its save while the run's end is heard.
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
        "the last record says it waits again: {told:?}"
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
        !told
            .iter()
            .any(|event| matches!(&**event, Event::Closed(_))),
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
/// its row says canceled, and it is told once, as canceled, never as running.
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
    let registry = meka_tools::ToolRegistry::new();
    registry.register(run.detachable()).expect("registers");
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
    let agent = agent.with_runs(Arc::new(Kept(kept)));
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
    let registry = meka_tools::ToolRegistry::new();
    registry.register(run.detachable()).expect("registers");
    let provider = Arc::new(meka_provider::mock::MockProvider::from_rounds(vec![
        sent_away("c1", "build"),
        text_round("started"),
    ]));
    let mut agent = meka_agent::testing::build_test_agent(provider, registry, &store);
    agent.enable_background_for_test(2);
    agent.cells().session_id.set(id);
    let (sender, mut receiver) = Sink::channel();
    let agent = agent.with_runs(Arc::new(SessionRuns::new(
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
) -> (crate::runtime::handle::SessionHandle, Uuid, String) {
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
    let shown = within(tasks.resolve(id, &task[..8])).await.expect("found");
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

    let error = within(tasks.resolve(session, ""))
        .await
        .expect_err("an empty prefix names no task");
    assert!(
        error.to_string().contains("no background task"),
        "it must read as a miss, not as an ambiguity: {error}"
    );
    assert!(within(tasks.resolve(session, "deadbeef")).await.is_err());
    assert_eq!(
        row(&store, &task.id).await.status,
        TaskStatus::Running,
        "and the task must still be running"
    );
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
pub(in crate::runtime) fn spawning(id: &str, prompt: &str, background: bool) -> Vec<MockEvent> {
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
pub(in crate::runtime) async fn a_root(
    install: &Install,
    scripts: &Arc<Scripts>,
    runtime: &Runtime,
    rounds: Vec<Vec<MockEvent>>,
) -> (SessionHandle, Uuid) {
    let id = stored(install, runtime).await;
    scripts.give(id, rounds);
    let handle = runtime.session(id);
    within(handle.status()).await.expect("resident");
    (handle, id)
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

/// A reply that streams its start and holds the rest until `gate`, ending at once on a stop.
pub(in crate::runtime) fn held_until(gate: &tokio_util::sync::CancellationToken) -> Vec<MockEvent> {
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
pub(in crate::runtime) async fn started_child(events: &mut Subscription) -> Uuid {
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
            elicits: Some(crate::runtime::observer::ElicitationKinds::BOTH),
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
    assert_eq!(
        turn.opening.opened_on,
        crate::runtime::event::OpenedOn::Parent {
            parent: root_id,
            call: Some("s1".to_string()),
        }
    );
    gate.cancel();
    let seen = until_closed(&mut watching).await;
    assert!(seen.iter().any(|event| is_turn_end(event)), "{seen:?}");
    assert!(matches!(
        seen.last().map(|event| &**event),
        Some(Event::Closed(
            crate::runtime::event::ClosedBecause::Released
        ))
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
        crate::runtime::event::OpenedOn::Parent {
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
    assert_eq!(
        child_turn.opened_on,
        crate::runtime::event::OpenedOn::Parent {
            parent: root_id,
            call: Some("s1".to_string()),
        }
    );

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
        crate::runtime::event::OpenedOn::Parent {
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
            .any(|event| matches!(&**event, Event::Closed(_))),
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

    within(root.stop(None, CancelReason::Client))
        .await
        .expect("stopped");
    let (_, closing) = until_ended(&mut events).await;
    assert_eq!(closing.ending.status, TurnStatus::Canceled);
    let turn = last_turn_of(&runtime, child).await;
    assert_eq!(turn.status, Some(TurnStatus::Canceled));
    assert_eq!(turn.reason, Some(CancelReason::Parent));
}

/// Stopping every turn asks the roots alone: a sub-agent's turn in flight under a root's is not
/// counted, and is stopped by its parent's stop.
#[tokio::test(start_paused = true)]
async fn stopping_every_turn_asks_the_roots_alone_and_a_sub_agent_stops_with_its_parent() {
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

    let asked = within(runtime.stop_every_turn(CancelReason::ServerShutdown))
        .await
        .expect("asked");
    assert_eq!(asked, 1, "the root's turn alone");
    let (_, closing) = until_ended(&mut events).await;
    assert_eq!(closing.ending.reason, Some(CancelReason::ServerShutdown));
    let turn = last_turn_of(&runtime, child).await;
    assert_eq!(turn.reason, Some(CancelReason::Parent));
}

/// A sub-agent whose call's future is dropped, as the turn running it is aborted, has its turn
/// stopped as its parent's, recorded, and closes.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_whose_parent_turn_is_aborted_is_stopped_and_closed() {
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

    root.abort_turn_for_test();
    until_child_ended(&mut events, child).await;
    let turn = last_turn_of(&runtime, child).await;
    assert_eq!(turn.status, Some(TurnStatus::Canceled));
    assert_eq!(turn.reason, Some(CancelReason::Parent));
    assert!(lock_is_free(&runtime.store_for_test(), child).await);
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

    let released = root.release_for(
        crate::runtime::handle::Leave::shutdown(Duration::from_secs(5)),
        Undelivered::Stay,
    );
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
        crate::runtime::children::still_running(child).to_string()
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
    let Ok(crate::runtime::process::Route::Claimed(mut claim)) =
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
fn opened(seen: &[Arc<Event>]) -> Vec<crate::runtime::event::Prompt> {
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
    within(root.set(crate::runtime::handle::SettingChange::Approvals(true)))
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
        crate::runtime::event::Answer::Approval(crate::runtime::event::ApprovalAnswer::Deny),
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
        crate::runtime::event::Answer::Approval(crate::runtime::event::ApprovalAnswer::Deny),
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
    within(root.set(crate::runtime::handle::SettingChange::Approvals(true)))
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
        crate::runtime::event::Answer::Approval(crate::runtime::event::ApprovalAnswer::Deny),
    ))
    .await
    .expect("answered while no turn runs");
    until_child_ended(&mut events, child).await;
}

/// A grandchild's activity shows on its parent's call, in the sub-agent's stream, and not on its
/// root's: the root is shown its own sub-agent's activity alone, as today.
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
                delta: crate::runtime::event::PartDelta::Activity(line),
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
    within(root.set(crate::runtime::handle::SettingChange::Level(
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

    within(root.set(crate::runtime::handle::SettingChange::Level(
        meka_base::permission::Permission::Read,
    )))
    .await
    .expect("at the read level");
    within(root.set(crate::runtime::handle::SettingChange::Approvals(true)))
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
        crate::runtime::event::Answer::Approval(crate::runtime::event::ApprovalAnswer::Deny),
    ))
    .await
    .expect("answered");
    until_ended(&mut events).await;
}

/// A shutdown leaves a sub-agent to its parent, whose release stops it as its parent's: the
/// shutdown releases the root alone, and the sub-agent's turn is recorded stopped by its parent.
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
    let released: Vec<_> = report.released.iter().map(|session| session.id).collect();
    assert_eq!(released, vec![Some(root_id)]);
    let store = install.store_again().await;
    let (turns, _) = store
        .turn_store()
        .list_turns(child, 10, None)
        .await
        .expect("its turns");
    assert_eq!(turns[0].reason, Some(CancelReason::Parent));
}

/// An edit sent to a sub-agent that waits for its turn is not served until the turn is in, and
/// is then refused as a turn in flight: a sub-agent takes no command before its one turn.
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
        matches!(refused, Err(MekaError::TurnInFlight { .. })),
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

    within(root.stop(None, CancelReason::Client))
        .await
        .expect("stopped");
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
    let (root, root_id) = a_root(&install, &scripts, &runtime, vec![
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
        .map(|session| (session.id, session.abandoned))
        .collect();
    assert_eq!(released, vec![(Some(root_id), true)]);
    let seen = until_closed(&mut events).await;
    assert!(
        children_told(&seen).contains(&ChildEvent::Ended { child }),
        "{seen:?}"
    );
}

/// On the process stream, a sub-agent spawned reads as created, resident, its turn, and let go;
/// one followed up the same but for its creation; neither shares a prompt, its questions being its
/// root's; and each is told in its place among its root's own events.
#[tokio::test(start_paused = true)]
async fn the_process_stream_tells_a_sub_agent_s_life_in_order_and_none_of_its_prompts() {
    use crate::runtime::stream::ProcessEvent;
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
    within(root.set(crate::runtime::handle::SettingChange::Approvals(true)))
        .await
        .expect("approvals on");
    scripts.give_child(vec![tool_round(vec![writing("w1")]), text_round("denied")]);
    let mut stream = runtime.subscribe(ReadFrom::Now);
    let mut events = within(root.attach(attending())).await.expect("attached");
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    let seen = until_opened(&mut events).await;
    let spawned = started_of(&seen);
    let prompt = opened(&seen).pop().expect("a prompt");
    within(root.answer(
        events.id(),
        prompt.id,
        crate::runtime::event::Answer::Approval(crate::runtime::event::ApprovalAnswer::Deny),
    ))
    .await
    .expect("answered");
    until_ended(&mut events).await;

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
    let resident = |id: Uuid| move |event: &ProcessEvent| matches!(event, ProcessEvent::Resident { id: resident } if *resident == id);
    let released = |id: Uuid| move |event: &ProcessEvent| matches!(event, ProcessEvent::Released { id: released } if *released == id);
    let child_event = |started: bool, id: Uuid| {
        move |event: &ProcessEvent| match event {
            ProcessEvent::Child { session, event } if *session == root_id => match event {
                ChildEvent::Started { child, .. } => started && *child == id,
                ChildEvent::Ended { child } => !started && *child == id,
            },
            _ => false,
        }
    };
    assert!(at(&turn_of(root_id, false)) < created);
    assert!(created < at(&resident(spawned)));
    assert!(at(&resident(spawned)) < at(&child_event(true, spawned)));
    assert!(at(&resident(spawned)) < at(&turn_of(spawned, false)));
    assert!(at(&turn_of(spawned, false)) < at(&turn_of(spawned, true)));
    assert!(at(&turn_of(spawned, true)) < at(&released(spawned)));
    assert!(at(&released(spawned)) < at(&child_event(false, spawned)));
    assert!(
        !told.iter().any(|event| matches!(&**event, ProcessEvent::SessionCreated(record) if record.id() == Some(followed))),
        "a follow-up is no creation"
    );
    assert!(at(&child_event(false, spawned)) < at(&resident(followed)));
    assert!(at(&resident(followed)) < at(&child_event(true, followed)));
    assert!(at(&child_event(false, spawned)) < at(&child_event(true, followed)));
    assert!(at(&child_event(true, followed)) < at(&child_event(false, followed)));
    assert!(at(&resident(followed)) < at(&turn_of(followed, false)));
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
        Some(Event::Closed(_))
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
        matches!(
            seen.last().map(|event| &**event),
            Some(Event::Closed(
                crate::runtime::event::ClosedBecause::ShutDown
            ))
        ),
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
    let released = root.release_for(
        crate::runtime::handle::Leave::shutdown(Duration::from_secs(5)),
        Undelivered::Stay,
    );
    within(live.wait_for(|live| live.state == SessionState::Closing))
        .await
        .expect("closing");
    drop(heard_at_the_end);
    let seen = until_closed(&mut watching).await;
    within(released).await.expect("released");
    assert!(
        matches!(
            seen.last().map(|event| &**event),
            Some(Event::Closed(
                crate::runtime::event::ClosedBecause::ShutDown
            ))
        ),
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
impl crate::runtime::prompt::FileService for NoFiles {
    async fn read(
        &self,
        _path: &std::path::Path,
        _line: Option<u32>,
        _limit: Option<u32>,
        _stop: &tokio_util::sync::CancellationToken,
    ) -> crate::runtime::prompt::Served<String> {
        crate::runtime::prompt::Served::NotMine
    }

    async fn write(
        &self,
        _path: &std::path::Path,
        _content: &str,
        _stop: &tokio_util::sync::CancellationToken,
    ) -> crate::runtime::prompt::Served<()> {
        crate::runtime::prompt::Served::NotMine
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
/// it closes, and a late observer of the sub-agent is handed it in its snapshot while it is open;
/// the process's stream carries it once, as the root's. A close the sub-agent was not told the
/// opening of is not told, and a root sent a prompt tells nothing of it.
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
    within(root.set(crate::runtime::handle::SettingChange::Approvals(true)))
        .await
        .expect("approvals on");
    scripts.give_child(vec![tool_round(vec![writing("w1")]), text_round("denied")]);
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
    let (handle, _) = runtime.lookup(child).expect("at work here");
    handle.mirror(PromptEvent::Closed {
        id: crate::runtime::event::PromptId(Uuid::new_v4()),
        outcome: PromptOutcome::Canceled,
        asked: crate::runtime::event::Asked::Approval,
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
        crate::runtime::event::Answer::Approval(crate::runtime::event::ApprovalAnswer::Deny),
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
        if let crate::runtime::stream::ProcessEvent::Prompt { session, .. } = &*published.event {
            shared.push(*session);
        }
    }
    assert_eq!(shared, vec![root_id, root_id]);
    until_ended(&mut events).await;
}

/// The subscription `attached` answers and the snapshot it was handed first.
async fn attach_to(
    attached: crate::runtime::handle::Pending<Subscription>,
) -> (Subscription, crate::runtime::event::Snapshot) {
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

    let fork = crate::runtime::edits::Fork::default();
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

/// A delete of an idle session whose background sub-agent is at work lets the sub-agent end
/// first, then deletes the tree: each row told deleted, the root's first, and nothing of the
/// sub-agent told behind that; answered once both have closed.
#[tokio::test(start_paused = true)]
async fn a_delete_under_a_sub_agent_at_work_ends_it_before_the_tree_s_rows_go() {
    use crate::runtime::stream::ProcessEvent;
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
        vec![root_id, child],
        "{told:?}"
    );
    let first = deleted[0].0;
    let of_the_child = |event: &ProcessEvent| match event {
        ProcessEvent::Released { id } | ProcessEvent::Resident { id } => *id == child,
        ProcessEvent::Turn { session, .. } => *session == child,
        ProcessEvent::Session(record) => record.id() == Some(child),
        _ => false,
    };
    assert!(
        told[..first].iter().any(|event| of_the_child(event)),
        "the sub-agent's release comes first: {told:?}"
    );
    assert!(
        !told[first..].iter().any(|event| of_the_child(event)),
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
    within(root.set(crate::runtime::handle::SettingChange::Approvals(true)))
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
    let elicitation = crate::runtime::event::Prompt {
        id: crate::runtime::event::PromptId(Uuid::new_v4()),
        asked_by: child,
        turn_id: None,
        opened_at: chrono::Utc::now(),
        expires_at: None,
        kind: crate::runtime::event::PromptKind::Elicitation {
            server: "bridge".to_string(),
            message: "Sign in".to_string(),
            kind: meka_base::frontend::ElicitationKind::Url {
                url: "https://example.com".to_string(),
            },
        },
    };
    let (handle, _) = runtime.lookup(child).expect("at work here");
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
            Event::Closed(_) => break,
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
    let site = meka_tools::session::ToolSite::for_test();
    site.session_id.set(session.row.expect("its row"));
    meka_tools::task_tools::build(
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
        .hold_at_for_test(crate::runtime::session::HeldAt::CancelTaken);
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
