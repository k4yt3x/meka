//! Background runs as their session's, and the `Tasks` door: on the real engine, a script per
//! session, paused time.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use async_trait::async_trait;
use meka_agent::testing::{call, tool_round};
use meka_base::{
    conversation::{ContentBlock, Conversation, PromptRetention},
    frontend::{PermissionOutcome, PermissionRequest},
    turn::{CancelReason, TurnSource, TurnStatus},
};
use meka_provider::mock::{MockEvent, text_round};
use tokio::sync::Notify;

use super::*;
use crate::runtime::{
    event::{Event, PartEvent, PromptEvent, PromptOutcome, SessionState, TurnEvent},
    handle::{NewTurn, TurnInput, TurnOrigin, Undelivered},
    observer::{Observer, Subscription},
    process::{
        Serves,
        tests::{Install, Scripts, run_a_turn, settings, stored},
    },
    prompt::ClientAnswers,
    session::tests::{
        Act, Echo, Gate, Opened, RUN_GRACE, Setup, Spot, Trap, echo, holding, next, requests_reach,
        until_ended, waiting, watch, within,
    },
    sink::Sink,
};

// Fixtures.

/// A tool whose call goes to the background, and whose run says it was reached and runs until it
/// is let go. One that `obeys` its stop ends there too, and says so; one that does not runs on.
struct Build {
    reached: Arc<Notify>,
    open: Arc<Notify>,
    stopped: Arc<Notify>,
    obeys: bool,
}

impl Build {
    fn new(obeys: bool) -> Arc<Self> {
        Arc::new(Self {
            reached: Arc::new(Notify::new()),
            open: Arc::new(Notify::new()),
            stopped: Arc::new(Notify::new()),
            obeys,
        })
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
    SessionRuns::new(session.reports.clone(), session.store.clone())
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

    let stopped = within(session.handle.stop_runs()).await.expect("stopped");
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
    let runs = SessionRuns::new(sender, store.clone());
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
    let agent = agent.with_runs(Arc::new(SessionRuns::new(sender, store.clone())));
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
