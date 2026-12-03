//! Prompts on the real engine, a scripted provider behind it, the store's clock following tokio's
//! paused one: each kind and each way a prompt closes. A test paces itself on an event (a prompt
//! opened, a tool reached) and moves the clock only where a limit or a grace is the subject.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use meka_agent::testing::{call, tool_round};
use meka_base::{
    conversation::{ContentBlock, ToolResultContent},
    permission::Permission,
    ports::{
        ElicitationKind, ElicitationPrompt, ElicitationResponse, PermissionRequest, PromptedCall,
    },
    turn::{CancelReason, TurnStatus},
};
use meka_provider::mock::{MockEvent, text_round};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{
    event::{PartEvent, PartKind, ReadFrom, Snapshot, TurnEvent},
    handle::{SettingChange, Undelivered},
    observer::{ElicitationKinds, Subscription},
    session::tests::{
        Act, GRACE, GivenBack, Opened, Setup, Spot, Trap, attach, holding_on, next, says,
        until_ended, watch, within,
    },
};

/// A session whose client shows approvals and elicitations, and does not come back to answer.
const ANSWERS: ClientAnswers = ClientAnswers {
    approvals: true,
    elicitations: true,
    on_return: false,
    shows_reasoning: false,
};

/// A session whose client comes back to answer.
const ON_RETURN: ClientAnswers = ClientAnswers {
    on_return: true,
    ..ANSWERS
};

/// What a call the person allowed, denied, or was not asked about in the end, said back.
const RAN: &str = "ran deploy";
const DENIED: &str = "User denied tool execution.";
const CANCELED: &str = "Approval request was canceled.";

// Tools.

/// A tool a session at `read` puts to a person: it says it ran.
struct Gated(&'static str);

#[async_trait]
impl meka_tools::Tool for Gated {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: self.0.to_string(),
            description: "Deploy.".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Workspace
    }

    async fn execute(
        &self,
        _input: serde_json::Value,
        _context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        Ok(meka_tools::ToolOutput::text(
            format!("ran {}", self.0),
            false,
        ))
    }
}

/// A tool that asks the person what an MCP server would, through its call's asker, as the MCP
/// client asks it: bounded by the asker's own patience, and declined when that runs out.
struct Elicits;

#[async_trait]
impl meka_tools::Tool for Elicits {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "elicit".to_string(),
            description: "Ask.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {"kind": {"type": "string"}}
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
        context: meka_tools::ToolContext,
    ) -> Result<meka_tools::ToolOutput> {
        let kind = match input.get("kind").and_then(serde_json::Value::as_str) {
            Some("url") => ElicitationKind::Url {
                url: "https://example.com/consent".to_string(),
            },
            _ => ElicitationKind::Form {
                schema: serde_json::json!({
                    "type": "object",
                    "properties": {"name": {"type": "string"}}
                }),
            },
        };
        let deadline = Instant::now() + context.asks.elicitation_timeout();
        let prompt = ElicitationPrompt {
            server_name: "bridge".to_string(),
            kind,
            message: "Who is asking?".to_string(),
            deadline,
            subagent_id: None,
        };
        let response = tokio::time::timeout_at(deadline, context.asks.elicit(prompt))
            .await
            .unwrap_or(ElicitationResponse::Decline);
        Ok(meka_tools::ToolOutput::text(
            response.name().to_string(),
            false,
        ))
    }
}

fn elicit(id: &str, kind: &str) -> Vec<MockEvent> {
    call(id, "elicit", serde_json::json!({"kind": kind}))
}

/// Where a test tool says what its asks were answered.
type Said = mpsc::UnboundedSender<String>;

fn approval_request(cancellation: CancellationToken) -> PermissionRequest {
    PermissionRequest {
        tool_name: "deploy".to_string(),
        primary_param: None,
        input: serde_json::json!({}),
        cancellation,
        tool_call: None,
    }
}

/// A tool that asks approval from a task of its own that is neither the turn's nor a detached
/// run's, as an MCP client answers a server on a task of its own: waiting for the answer, or, with
/// `returns`, leaving the question standing as the call returns once that lets it.
struct AsksElsewhere {
    returns: Option<Arc<Notify>>,
    said: Said,
}

#[async_trait]
impl meka_tools::Tool for AsksElsewhere {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "elsewhere".to_string(),
            description: "Ask elsewhere.".to_string(),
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
        let asks = Arc::clone(&context.asks);
        let said = self.said.clone();
        let asked = tokio::spawn(async move {
            let outcome = asks
                .approve(approval_request(CancellationToken::new()))
                .await;
            if said.send(format!("{outcome:?}")).is_err() {
                tracing::debug!("the test stopped listening");
            }
        });
        match &self.returns {
            Some(returns) => returns.notified().await,
            None => asked.await.expect("the ask ends"),
        }
        Ok(meka_tools::ToolOutput::text("asked".to_string(), false))
    }
}

/// A tool that starts a run of its own outside the turn, as a call that detaches does, which asks
/// approval under the run's own stop; the call returns once `open` lets it.
struct Detaches {
    stop: CancellationToken,
    open: Arc<Notify>,
    said: Said,
}

#[async_trait]
impl meka_tools::Tool for Detaches {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "detach".to_string(),
            description: "Detach.".to_string(),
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
        drop(run_detached(
            Arc::clone(&context.asks),
            self.stop.clone(),
            self.said.clone(),
        ));
        self.open.notified().await;
        Ok(meka_tools::ToolOutput::text("detached".to_string(), false))
    }
}

/// Ask approval through `asks` from a run detached under `stop`, saying what it was answered.
fn run_detached(
    asks: Arc<dyn meka_base::ports::Asks>,
    stop: CancellationToken,
    said: Said,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(meka_base::ports::scope_call_cancellation(
        stop.clone(),
        async move {
            let outcome = asks.approve(approval_request(stop)).await;
            if said.send(format!("{outcome:?}")).is_err() {
                tracing::debug!("the test stopped listening");
            }
        },
    ))
}

/// A tool that says how long an elicitation may wait when asked from the turn's task, from a run
/// detached outside it, and from a task that is neither.
struct Patience(Said);

#[async_trait]
impl meka_tools::Tool for Patience {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "patience".to_string(),
            description: "Measure.".to_string(),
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
        let say = |what: &str, patience: Duration| {
            if self
                .0
                .send(format!("{what} {}", patience.as_secs()))
                .is_err()
            {
                tracing::debug!("the test stopped listening");
            }
        };
        say("turn", context.asks.elicitation_timeout());
        let asks = Arc::clone(&context.asks);
        let run = tokio::spawn(meka_base::ports::scope_call_cancellation(
            CancellationToken::new(),
            async move { asks.elicitation_timeout() },
        ));
        say("run", run.await.expect("measured"));
        let asks = Arc::clone(&context.asks);
        let elsewhere = tokio::spawn(async move { asks.elicitation_timeout() });
        say("elsewhere", elsewhere.await.expect("measured"));
        Ok(meka_tools::ToolOutput::text("measured".to_string(), false))
    }
}

/// A tool that asks approval as a sub-agent of the session does, through the session's asker for
/// that sub-agent, of a call of the sub-agent's own.
struct AsksAsChild {
    child: Uuid,
    /// The session's asker, handed over as the session opens.
    asker: Arc<OnceLock<Arc<Asking>>>,
}

#[async_trait]
impl meka_tools::Tool for AsksAsChild {
    fn definition(&self) -> meka_provider::ToolDefinition {
        meka_provider::ToolDefinition {
            name: "spawn_child".to_string(),
            description: "Spawn.".to_string(),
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
        let asker = self
            .asker
            .get()
            .expect("the session's asker")
            .for_child(self.child);
        let mut request = approval_request(context.cancellation.clone());
        request.tool_call = Some(PromptedCall::Announced("child-call".to_string()));
        let outcome = asker.approve(request).await;
        Ok(meka_tools::ToolOutput::text(format!("{outcome:?}"), false))
    }
}

// An editor.

/// An editor's files: what its buffers hold, what it was asked, and how it answers.
#[derive(Default)]
pub(crate) struct Editor {
    buffers: std::sync::Mutex<HashMap<PathBuf, String>>,
    reads: AtomicUsize,
    writes: std::sync::Mutex<Vec<(PathBuf, String)>>,
    fails_writes: bool,
    fails_reads: bool,
    /// Holds each read once it is reached until let go: (reached, let go).
    holds_reads: Option<(Arc<Notify>, Arc<Notify>)>,
    /// Holds each read once it is reached until its stop fires, and says it was stopped.
    stops_reads: Option<Arc<Notify>>,
}

impl Editor {
    pub(crate) fn holding(path: &Path, text: &str) -> Self {
        let editor = Self::default();
        meka_base::sync::lock(&editor.buffers).insert(path.to_path_buf(), text.to_string());
        editor
    }

    pub(crate) fn written(&self) -> Vec<(PathBuf, String)> {
        meka_base::sync::lock(&self.writes).clone()
    }
}

#[async_trait]
impl FileService for Editor {
    async fn read(
        &self,
        path: &Path,
        _line: Option<u32>,
        _limit: Option<u32>,
        stop: &CancellationToken,
    ) -> Served<String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if let Some((reached, open)) = &self.holds_reads {
            reached.notify_one();
            open.notified().await;
        }
        if let Some(reached) = &self.stops_reads {
            reached.notify_one();
            stop.cancelled().await;
            return Served::Stopped;
        }
        if self.fails_reads {
            return Served::Failed {
                message: "the editor failed the read".to_string(),
                transient: true,
            };
        }
        match meka_base::sync::lock(&self.buffers).get(path) {
            Some(text) => Served::Done(text.clone()),
            None => Served::NotMine,
        }
    }

    async fn write(&self, path: &Path, content: &str, _stop: &CancellationToken) -> Served<()> {
        if self.fails_writes {
            return Served::Failed {
                message: "the editor refused the write".to_string(),
                transient: true,
            };
        }
        meka_base::sync::lock(&self.writes).push((path.to_path_buf(), content.to_string()));
        meka_base::sync::lock(&self.buffers).insert(path.to_path_buf(), content.to_string());
        Served::Done(())
    }

    fn writes(&self) -> bool {
        true
    }
}

// Sessions, observers and what they are shown.

fn deploying() -> Vec<Vec<MockEvent>> {
    vec![
        tool_round(vec![call("call-1", "deploy", serde_json::json!({}))]),
        text_round("done"),
    ]
}

/// A session at `read` that asks approval of `deploy`, created with `answers`, running `rounds`.
async fn gated(rounds: Vec<Vec<MockEvent>>, answers: ClientAnswers) -> Opened {
    gated_with(rounds, answers, Vec::new()).await
}

async fn gated_with(
    rounds: Vec<Vec<MockEvent>>,
    answers: ClientAnswers,
    mut tools: Vec<Arc<dyn meka_tools::Tool>>,
) -> Opened {
    tools.push(Arc::new(Gated("deploy")));
    Setup::new(rounds)
        .tools(tools)
        .approving_at(Permission::Read)
        .asking(answers)
        .open()
        .await
}

/// An observer that answers approvals, letting one expire after `limit`.
fn attending(limit: Option<Duration>) -> Observer {
    Observer {
        attends: Some(limit),
        ..Observer::default()
    }
}

/// An observer that shows elicitations of `kinds`.
fn eliciting(kinds: ElicitationKinds) -> Observer {
    Observer {
        elicits: Some(kinds),
        ..Observer::default()
    }
}

/// The next prompt opened.
async fn opened(events: &mut Subscription) -> Prompt {
    loop {
        if let Event::Prompt(PromptEvent::Opened(prompt)) = &*next(events).await.event {
            return prompt.clone();
        }
    }
}

/// How the prompt `id` closed, as the next close of it says.
async fn closed(events: &mut Subscription, id: PromptId) -> PromptOutcome {
    loop {
        if let Event::Prompt(PromptEvent::Closed {
            id: closing,
            outcome,
            ..
        }) = &*next(events).await.event
            && *closing == id
        {
            return outcome.clone();
        }
    }
}

/// What `events` is handed for `span` of the clock, which runs on by itself while nothing else
/// can.
async fn for_a_while(events: &mut Subscription, span: Duration) -> Vec<Arc<Event>> {
    let until = Instant::now() + span;
    let mut seen = Vec::new();
    while let Ok(Some(published)) = tokio::time::timeout_at(until, events.next()).await {
        seen.push(published.event);
    }
    seen
}

fn prompt_events(seen: &[Arc<Event>]) -> Vec<PromptEvent> {
    seen.iter()
        .filter_map(|event| match &**event {
            Event::Prompt(prompt) => Some(prompt.clone()),
            _ => None,
        })
        .collect()
}

fn closes(seen: &[Arc<Event>]) -> usize {
    prompt_events(seen)
        .iter()
        .filter(|event| matches!(event, PromptEvent::Closed { .. }))
        .count()
}

/// The words the result of call `id` carries, among `seen`.
fn result_of(seen: &[Arc<Event>], id: &str) -> Option<String> {
    seen.iter().find_map(|event| match &**event {
        Event::Part(PartEvent::Completed { block, .. }) => match &**block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } if tool_use_id == id => Some(
                content
                    .iter()
                    .filter_map(|part| match part {
                        ToolResultContent::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        },
        _ => None,
    })
}

fn nobody_to_ask(seen: &[Arc<Event>]) -> Option<(Unasked, Unanswerable)> {
    seen.iter().find_map(|event| match &**event {
        Event::Notice(Notice {
            kind: NoticeKind::NobodyToAsk { unasked, because },
            ..
        }) => Some((unasked.clone(), *because)),
        _ => None,
    })
}

fn approve(answer: ApprovalAnswer) -> PromptAnswer {
    PromptAnswer::Approval(answer)
}

async fn answer(
    session: &Opened,
    by: &Subscription,
    prompt: PromptId,
    given: PromptAnswer,
) -> Result<()> {
    within(session.handle.answer(by.id(), prompt, given)).await
}

async fn start(session: &Opened, turn: crate::handle::NewTurn) -> Uuid {
    within(session.handle.start(turn))
        .await
        .expect("admitted")
        .turn_id
}

// Approvals.

/// An approval answered on the session's client's behalf, by no observer, runs the call: what a
/// client that answers by a request of its own, attending nothing, answers through.
#[tokio::test(start_paused = true)]
async fn an_approval_answered_for_the_client_by_no_observer_runs_the_call() {
    let session = gated(deploying(), ON_RETURN).await;
    let (mut events, _) = attach(&session.handle, Observer::default()).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    within(
        session
            .handle
            .answer_for_the_client(prompt.id, approve(ApprovalAnswer::Allow)),
    )
    .await
    .expect("answered");
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some(RAN));
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// An approval answered allow runs the call; the prompt names the call that asked, the session and
/// the turn, and closes as answered.
#[tokio::test(start_paused = true)]
async fn an_approval_answered_allow_runs_the_call() {
    let session = gated(deploying(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    let turn = start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    assert_eq!(prompt.turn_id, Some(turn));
    assert_eq!(prompt.asked_by, session.row.expect("the row"));
    assert!(matches!(
        &prompt.kind,
        PromptKind::Approval { tool_name, call: Some(PromptedCall::Announced(call)), .. }
            if tool_name == "deploy" && call == "call-1"
    ));
    answer(&session, &events, prompt.id, approve(ApprovalAnswer::Allow))
        .await
        .expect("answered");
    let (seen, ended) = until_ended(&mut events).await;
    assert!(matches!(
        prompt_events(&seen).first(),
        Some(PromptEvent::Closed { id, outcome: PromptOutcome::Answered(PromptAnswer::Approval(ApprovalAnswer::Allow)), asked: Asked::Approval })
            if *id == prompt.id
    ));
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some(RAN));
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// An approval answered deny refuses the call.
#[tokio::test(start_paused = true)]
async fn an_approval_answered_deny_refuses_the_call() {
    let session = gated(deploying(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    answer(&session, &events, prompt.id, approve(ApprovalAnswer::Deny))
        .await
        .expect("answered");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some(DENIED));
}

fn deploying_twice() -> Vec<Vec<MockEvent>> {
    vec![
        tool_round(vec![call("call-1", "deploy", serde_json::json!({}))]),
        tool_round(vec![call("call-2", "deploy", serde_json::json!({}))]),
        text_round("done"),
    ]
}

/// An approval allowed for the session answers the tool's next call without a prompt: nothing of
/// a prompt is published for it.
#[tokio::test(start_paused = true)]
async fn an_approval_allowed_for_the_session_runs_the_next_call_of_that_tool_with_no_prompt() {
    let session = gated(deploying_twice(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    answer(
        &session,
        &events,
        prompt.id,
        approve(ApprovalAnswer::AllowForTheSession),
    )
    .await
    .expect("answered");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(
        prompt_events(&seen).len(),
        1,
        "the first prompt's close and nothing else"
    );
    assert_eq!(result_of(&seen, "call-2").as_deref(), Some(RAN));
}

/// An approval allowed for the session answers the tool's next call in a later turn with nobody
/// attending: the call runs, with no prompt and no notice that nobody was asked.
#[tokio::test(start_paused = true)]
async fn an_approval_allowed_for_the_session_runs_the_next_call_of_that_tool_with_nobody_attending()
{
    let session = gated(
        vec![
            tool_round(vec![call("call-1", "deploy", serde_json::json!({}))]),
            text_round("done"),
            tool_round(vec![call("call-2", "deploy", serde_json::json!({}))]),
            text_round("done again"),
        ],
        ANSWERS,
    )
    .await;
    let mut events = watch(&session.handle).await;
    let (answerer, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    answer(
        &session,
        &answerer,
        prompt.id,
        approve(ApprovalAnswer::AllowForTheSession),
    )
    .await
    .expect("answered");
    until_ended(&mut events).await;
    drop(answerer);
    start(&session, says("deploy again")).await;
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        prompt_events(&seen).is_empty(),
        "no prompt for a tool allowed for the session: {:?}",
        prompt_events(&seen)
    );
    assert_eq!(
        nobody_to_ask(&seen),
        None,
        "a tool allowed for the session is not refused for want of anyone to ask"
    );
    assert_eq!(result_of(&seen, "call-2").as_deref(), Some(RAN));
}

/// An approval denied for the session denies the tool's next call without a prompt.
#[tokio::test(start_paused = true)]
async fn an_approval_denied_for_the_session_denies_the_next_call_of_that_tool_with_no_prompt() {
    let session = gated(deploying_twice(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    answer(
        &session,
        &events,
        prompt.id,
        approve(ApprovalAnswer::DenyForTheSession),
    )
    .await
    .expect("answered");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(prompt_events(&seen).len(), 1);
    assert_eq!(result_of(&seen, "call-2").as_deref(), Some(DENIED));
}

/// An approval expires by the shortest limit among the observers attending, and is denied.
#[tokio::test(start_paused = true)]
async fn an_approval_expires_by_the_shortest_limit_among_the_observers_attending() {
    let sooner = Duration::from_secs(10);
    let session = gated(deploying(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(Some(sooner))).await;
    let (_later, _) = attach(&session.handle, attending(Some(sooner * 2))).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    assert_eq!(
        prompt.expires_at,
        Some(prompt.opened_at + chrono::Duration::seconds(10))
    );
    let early = for_a_while(&mut events, sooner - Duration::from_millis(1)).await;
    assert_eq!(closes(&early), 0, "open until its limit");
    assert!(matches!(
        closed(&mut events, prompt.id).await,
        PromptOutcome::Expired
    ));
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some(DENIED));
}

/// An approval never expires when one of the observers attending lets nothing expire.
#[tokio::test(start_paused = true)]
async fn an_approval_never_expires_when_one_observer_attending_lets_nothing_expire() {
    let session = gated(deploying(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(Some(Duration::from_secs(10)))).await;
    let (_screen, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    assert_eq!(prompt.expires_at, None);
    let seen = for_a_while(&mut events, APPROVAL_TIMEOUT * 2).await;
    assert_eq!(closes(&seen), 0, "still open");
    answer(&session, &events, prompt.id, approve(ApprovalAnswer::Allow))
        .await
        .expect("still answerable");
}

/// An approval nobody attached attends is never opened: the call is denied, and a notice says so.
#[tokio::test(start_paused = true)]
async fn an_approval_nobody_attends_is_denied_with_a_notice_and_never_opened() {
    let session = gated(deploying(), ANSWERS).await;
    let mut events = watch(&session.handle).await;
    start(&session, says("deploy")).await;
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        prompt_events(&seen).is_empty(),
        "{:?}",
        prompt_events(&seen)
    );
    assert_eq!(
        nobody_to_ask(&seen),
        Some((
            Unasked::Approval {
                tool: "deploy".to_string()
            },
            Unanswerable::NobodyAttached
        ))
    );
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some(DENIED));
}

/// An approval is canceled once the last observer that could answer it has been gone for the
/// grace, and the turn goes on without the call.
#[tokio::test(start_paused = true)]
async fn an_approval_is_canceled_a_grace_after_the_last_answerer_left() {
    let session = gated(deploying(), ANSWERS).await;
    let mut events = watch(&session.handle).await;
    let (answerer, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    drop(answerer);
    let early = for_a_while(&mut events, GRACE - Duration::from_millis(1)).await;
    assert_eq!(closes(&early), 0, "open through the grace");
    assert!(matches!(
        closed(&mut events, prompt.id).await,
        PromptOutcome::Canceled
    ));
    let (seen, ended) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some(CANCELED));
    assert_eq!(ended.ending.status, TurnStatus::Succeeded);
}

/// An answerer that comes back within the grace keeps the prompt open, and can answer it.
#[tokio::test(start_paused = true)]
async fn an_approval_is_not_canceled_when_an_answerer_returns_within_the_grace() {
    let session = gated(deploying(), ANSWERS).await;
    let mut events = watch(&session.handle).await;
    let (answerer, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    drop(answerer);
    let early = for_a_while(&mut events, GRACE - Duration::from_millis(1)).await;
    assert_eq!(closes(&early), 0);
    let (back, _) = attach(&session.handle, attending(None)).await;
    let later = for_a_while(&mut events, GRACE * 2).await;
    assert_eq!(closes(&later), 0, "the grace ended with its return");
    answer(&session, &back, prompt.id, approve(ApprovalAnswer::Allow))
        .await
        .expect("answered");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some(RAN));
}

/// A prompt asked between turns, as a detached sub-agent's is after its parent's turn ended, has
/// the grace a turn's prompt has: its answerer leaving and coming back within it leaves the prompt
/// open, and the answer reaches the work that asked.
#[tokio::test(start_paused = true)]
async fn a_prompt_asked_between_turns_is_not_canceled_when_an_answerer_returns_within_the_grace() {
    let session = Setup::new(vec![text_round("hello")])
        .asking(ANSWERS)
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    let (answerer, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("hello")).await;
    until_ended(&mut events).await;
    let asks = Arc::clone(&session.agent.cells().asks);
    let asked = tokio::spawn(async move {
        asks.approve(approval_request(CancellationToken::new()))
            .await
    });
    let prompt = opened(&mut events).await;
    assert_eq!(prompt.turn_id, None, "no turn is in flight as it is asked");
    drop(answerer);
    let early = for_a_while(&mut events, GRACE - Duration::from_millis(1)).await;
    assert_eq!(
        closes(&early),
        0,
        "a prompt asked between turns is open through the grace"
    );
    let (back, _) = attach(&session.handle, attending(None)).await;
    let later = for_a_while(&mut events, GRACE * 2).await;
    assert_eq!(closes(&later), 0, "the grace ended with its return");
    answer(&session, &back, prompt.id, approve(ApprovalAnswer::Allow))
        .await
        .expect("answered");
    assert_eq!(
        within(asked).await.expect("asked"),
        PermissionOutcome::Allow
    );
}

/// An approval is canceled when its work is stopped, before the turn's end.
#[tokio::test(start_paused = true)]
async fn an_approval_is_canceled_when_its_turn_is_stopped() {
    let session = gated(deploying(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    within(session.handle.stop(None)).await.expect("stopped");
    let (seen, ended) = until_ended(&mut events).await;
    assert!(matches!(
        prompt_events(&seen).first(),
        Some(PromptEvent::Closed { id, outcome: PromptOutcome::Canceled, asked: Asked::Approval }) if *id == prompt.id
    ));
    assert_eq!(ended.ending.status, TurnStatus::Canceled);
}

/// On a session whose client comes back to answer, an approval in a turn nobody holds is opened
/// with nobody attached who could answer it, outlasts any grace, and waits out an approval's own
/// limit.
#[tokio::test(start_paused = true)]
async fn an_approval_in_a_turn_nobody_holds_waits_out_its_limit_on_a_session_that_answers_on_return()
 {
    let session = gated(deploying(), ON_RETURN).await;
    let mut events = watch(&session.handle).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    let limit = chrono::Duration::from_std(APPROVAL_TIMEOUT).expect("a limit");
    assert_eq!(prompt.expires_at, Some(prompt.opened_at + limit));
    let early = for_a_while(&mut events, APPROVAL_TIMEOUT - Duration::from_millis(1)).await;
    assert_eq!(closes(&early), 0, "no grace cancels it");
    assert!(matches!(
        closed(&mut events, prompt.id).await,
        PromptOutcome::Expired
    ));
}

/// The call that asks is published before its prompt: its result's part has started when the
/// prompt opens, also on an engine that tells of a call only as it runs it.
#[tokio::test(start_paused = true)]
async fn a_prompt_opens_after_the_call_that_asks_has_started() {
    let session = Setup::new(deploying())
        .tools(vec![Arc::new(Gated("deploy"))])
        .approving_at(Permission::Read)
        .asking(ANSWERS)
        .blocking()
        .open()
        .await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let mut seen = Vec::new();
    let prompt = loop {
        let event = next(&mut events).await.event;
        if let Event::Prompt(PromptEvent::Opened(prompt)) = &*event {
            break prompt.clone();
        }
        seen.push(event);
    };
    assert!(
        seen.iter().any(|event| matches!(
            &**event,
            Event::Part(PartEvent::Started { kind: PartKind::ToolResult { call }, .. })
                if call == "call-1"
        )),
        "the call's result had started before its prompt"
    );
    answer(&session, &events, prompt.id, approve(ApprovalAnswer::Allow))
        .await
        .expect("answered");
    until_ended(&mut events).await;
}

/// The two calls of one batch that both ask open a prompt each, each naming the turn.
#[tokio::test(start_paused = true)]
async fn two_calls_of_one_batch_that_ask_open_a_prompt_each_naming_the_turn() {
    let session = gated_with(
        vec![
            tool_round(vec![
                call("call-1", "deploy", serde_json::json!({})),
                call("call-2", "release", serde_json::json!({})),
            ]),
            text_round("done"),
        ],
        ANSWERS,
        vec![Arc::new(Gated("release"))],
    )
    .await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    let turn = start(&session, says("deploy")).await;
    let first = opened(&mut events).await;
    let second = opened(&mut events).await;
    assert_eq!(
        (first.turn_id, second.turn_id),
        (Some(turn), Some(turn)),
        "both are the turn's"
    );
    for prompt in [&first, &second] {
        answer(&session, &events, prompt.id, approve(ApprovalAnswer::Allow))
            .await
            .expect("answered");
    }
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-2").as_deref(), Some("ran release"));
}

/// A detached run's ask is the session's prompt with no turn, though a turn runs as it asks: it
/// outlives the turn, and closes as canceled when the run's own stop fires.
#[tokio::test(start_paused = true)]
async fn a_detached_runs_prompt_names_no_turn_and_closes_when_the_run_is_stopped() {
    let stop = CancellationToken::new();
    let open = Arc::new(Notify::new());
    let (said, mut heard) = mpsc::unbounded_channel();
    let session = gated_with(
        vec![
            tool_round(vec![call("call-1", "detach", serde_json::json!({}))]),
            text_round("done"),
        ],
        ANSWERS,
        vec![Arc::new(Detaches {
            stop: stop.clone(),
            open: Arc::clone(&open),
            said,
        })],
    )
    .await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("detach")).await;
    let prompt = opened(&mut events).await;
    assert_eq!(prompt.turn_id, None, "the run's, not the turn's");
    open.notify_one();
    until_ended(&mut events).await;
    let (_, snapshot) = attach(&session.handle, Observer::default()).await;
    assert_eq!(snapshot.prompts.len(), 1, "it outlived the turn");
    stop.cancel();
    assert!(matches!(
        closed(&mut events, prompt.id).await,
        PromptOutcome::Canceled
    ));
    assert_eq!(
        within(heard.recv()).await.as_deref(),
        Some("Canceled"),
        "the run was told"
    );
}

/// An ask from a task that is neither the turn's nor a detached run's is the turn in flight's:
/// in a held turn it is held, so on a session whose client comes back to answer it is still
/// canceled once nobody who could answer has been attached for the grace.
#[tokio::test(start_paused = true)]
async fn an_ask_from_a_task_that_is_neither_is_the_held_turn_in_flights() {
    let (said, mut heard) = mpsc::unbounded_channel();
    let session = gated_with(
        vec![
            tool_round(vec![call("call-1", "elsewhere", serde_json::json!({}))]),
            text_round("done"),
        ],
        ON_RETURN,
        vec![Arc::new(AsksElsewhere {
            returns: None,
            said,
        })],
    )
    .await;
    let mut events = watch(&session.handle).await;
    let (answerer, _) = attach(&session.handle, attending(None)).await;
    let turn = start(&session, holding_on("ask")).await;
    let prompt = opened(&mut events).await;
    assert_eq!(prompt.turn_id, Some(turn));
    drop(answerer);
    assert!(matches!(
        closed(&mut events, prompt.id).await,
        PromptOutcome::Canceled
    ));
    assert_eq!(within(heard.recv()).await.as_deref(), Some("Canceled"));
}

/// On a session whose client comes back to answer, the approval a held turn asks itself keeps
/// the grace rule: once nobody who could answer it has been attached for the grace it is
/// canceled, and the turn goes on without the call.
#[tokio::test(start_paused = true)]
async fn a_held_turn_s_own_approval_is_canceled_a_grace_after_its_answerer_left_on_a_session_that_answers_on_return()
 {
    let session = gated(deploying(), ON_RETURN).await;
    let mut events = watch(&session.handle).await;
    let (answerer, _) = attach(&session.handle, attending(None)).await;
    let turn = start(&session, holding_on("deploy")).await;
    let prompt = opened(&mut events).await;
    assert_eq!(prompt.turn_id, Some(turn));
    drop(answerer);
    let early = for_a_while(&mut events, GRACE - Duration::from_millis(1)).await;
    assert_eq!(closes(&early), 0, "open through the grace");
    let later = for_a_while(&mut events, GRACE).await;
    let outcomes: Vec<PromptOutcome> = prompt_events(&later)
        .into_iter()
        .filter_map(|event| match event {
            PromptEvent::Closed { id, outcome, .. } if id == prompt.id => Some(outcome),
            _ => None,
        })
        .collect();
    assert!(
        matches!(outcomes.as_slice(), [PromptOutcome::Canceled]),
        "a held turn's own approval is canceled a grace after its answerer left: {outcomes:?}"
    );
    assert_eq!(result_of(&later, "call-1").as_deref(), Some(CANCELED));
}

/// How long an elicitation may wait is told by whose work asks: a held turn's waits a minute, a
/// detached run, held by nobody, waits an approval's half hour on a session whose client comes
/// back, and a task that is neither waits as the held turn in flight does.
#[tokio::test(start_paused = true)]
async fn an_elicitations_patience_follows_whose_work_asks() {
    let (said, mut heard) = mpsc::unbounded_channel();
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "patience", serde_json::json!({}))]),
        text_round("done"),
    ])
    .tools(vec![Arc::new(Patience(said))])
    .asking(ON_RETURN)
    .open()
    .await;
    let mut events = watch(&session.handle).await;
    start(&session, holding_on("measure")).await;
    until_ended(&mut events).await;
    let mut patience = Vec::new();
    while let Ok(said) = heard.try_recv() {
        patience.push(said);
    }
    assert_eq!(patience, vec!["turn 60", "run 1800", "elsewhere 60"]);
}

/// A sub-agent's prompt goes to its root's observers, naming the sub-agent, under its root's turn.
#[tokio::test(start_paused = true)]
async fn a_sub_agents_prompt_is_asked_of_the_roots_observers_naming_the_sub_agent() {
    let child = Uuid::new_v4();
    let asker = Arc::new(OnceLock::new());
    let session = Setup::new(vec![
        tool_round(vec![call("call-1", "spawn_child", serde_json::json!({}))]),
        text_round("done"),
    ])
    .tools(vec![Arc::new(AsksAsChild {
        child,
        asker: Arc::clone(&asker),
    })])
    .approving_at(Permission::Read)
    .asking(ANSWERS)
    .asker_into(asker)
    .open()
    .await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    let turn = start(&session, says("spawn")).await;
    let prompt = opened(&mut events).await;
    assert_eq!((prompt.asked_by, prompt.turn_id), (child, Some(turn)));
    assert!(matches!(&prompt.kind, PromptKind::Approval { .. }));
    answer(&session, &events, prompt.id, approve(ApprovalAnswer::Allow))
        .await
        .expect("answered");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some("Allow"));
}

/// A prompt still open when its turn ends is closed as canceled before the turn's end.
#[tokio::test(start_paused = true)]
async fn a_prompt_open_when_its_turn_ends_is_closed_before_the_turns_end() {
    let (said, mut heard) = mpsc::unbounded_channel();
    let returns = Arc::new(Notify::new());
    let session = gated_with(
        vec![
            tool_round(vec![call("call-1", "elsewhere", serde_json::json!({}))]),
            text_round("done"),
        ],
        ANSWERS,
        vec![Arc::new(AsksElsewhere {
            returns: Some(Arc::clone(&returns)),
            said,
        })],
    )
    .await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    let turn = start(&session, says("ask")).await;
    let prompt = opened(&mut events).await;
    assert_eq!(prompt.turn_id, Some(turn));
    returns.notify_one();
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        matches!(
            prompt_events(&seen).last(),
            Some(PromptEvent::Closed { id, outcome: PromptOutcome::Canceled, .. }) if *id == prompt.id
        ),
        "{:?}",
        prompt_events(&seen)
    );
    assert_eq!(within(heard.recv()).await.as_deref(), Some("Canceled"));
}

/// A prompt still open when the session is let go is closed as canceled before the subscription's
/// `Closed`.
#[tokio::test(start_paused = true)]
async fn a_prompt_open_at_a_release_is_closed_before_closed() {
    let session = gated(Vec::new(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    let (said, mut heard) = mpsc::unbounded_channel();
    let run = run_detached(
        Arc::clone(&session.agent.cells().asks),
        CancellationToken::new(),
        said,
    );
    let prompt = opened(&mut events).await;
    within(session.handle.release(Undelivered::Stay))
        .await
        .expect("released");
    let mut rest = Vec::new();
    while let Some(published) = within(events.next()).await {
        rest.push(published.event);
    }
    assert!(matches!(
        prompt_events(&rest).as_slice(),
        [PromptEvent::Closed { id, outcome: PromptOutcome::Canceled, .. }] if *id == prompt.id
    ));
    assert!(matches!(
        rest.last().map(|event| &**event),
        Some(Event::Closed)
    ));
    within(run).await.expect("the run ends");
    assert_eq!(within(heard.recv()).await.as_deref(), Some("Canceled"));
}

/// Where the two absence rules meet: a held turn nobody watches is stopped as abandoned, and its
/// prompt closes as canceled ahead of its end.
#[tokio::test(start_paused = true)]
async fn a_held_turn_nobody_watches_is_stopped_and_its_prompt_closes_ahead_of_its_end() {
    let given_back = Arc::new(Notify::new());
    let session = Setup::new(deploying())
        .tools(vec![Arc::new(Gated("deploy"))])
        .approving_at(Permission::Read)
        .asking(ANSWERS)
        .slots(Arc::new(GivenBack(Arc::clone(&given_back))))
        .open()
        .await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    start(&session, holding_on("deploy")).await;
    let seen = loop {
        let published = next(&mut events).await;
        if matches!(&*published.event, Event::Prompt(PromptEvent::Opened(_))) {
            break published;
        }
    };
    let Event::Prompt(PromptEvent::Opened(prompt)) = &*seen.event else {
        unreachable!("an opened prompt");
    };
    let prompt = prompt.clone();
    drop(events);
    // Waited out by the clock alone: nobody is attached, and the turn's slot is given back as it
    // ends.
    within(given_back.notified()).await;
    let (mut again, _) = attach(&session.handle, Observer {
        reads_from: ReadFrom::After(seen.id.expect("numbered")),
        ..Observer::default()
    })
    .await;
    let (rest, ended) = until_ended(&mut again).await;
    assert!(matches!(
        prompt_events(&rest).as_slice(),
        [PromptEvent::Closed { id, outcome: PromptOutcome::Canceled, .. }] if *id == prompt.id
    ));
    assert_eq!(ended.ending.reason, Some(CancelReason::Abandoned));
}

/// An answer sent while the mailbox waits for another turn's admission is served after that turn
/// is announced, in the order it was sent.
#[tokio::test(start_paused = true)]
async fn an_answer_sent_while_another_turn_is_admitted_is_served_after_it_is_announced() {
    let starting = Trap::at(Spot::TurnsRow, Act::Hold);
    let session = Setup::new(vec![text_round("hello")])
        .tools(vec![Arc::new(Gated("deploy"))])
        .approving_at(Permission::Read)
        .asking(ANSWERS)
        .trapped(Arc::clone(&starting))
        .open()
        .await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    let (said, mut heard) = mpsc::unbounded_channel();
    let _run = run_detached(
        Arc::clone(&session.agent.cells().asks),
        CancellationToken::new(),
        said,
    );
    let prompt = opened(&mut events).await;
    let admitted = session.handle.start(says("hello"));
    within(starting.reached.notified()).await;
    let answered = session
        .handle
        .answer(events.id(), prompt.id, approve(ApprovalAnswer::Allow));
    starting.open.notify_one();
    within(admitted).await.expect("admitted");
    within(answered).await.expect("answered");
    let mut order = Vec::new();
    loop {
        let event = next(&mut events).await.event;
        match &*event {
            Event::Turn(TurnEvent::Started(_)) => order.push("started"),
            Event::Prompt(PromptEvent::Closed { .. }) => order.push("answered"),
            Event::Turn(TurnEvent::Ended(_)) => break,
            _ => {}
        }
    }
    assert_eq!(order, vec!["started", "answered"]);
    assert_eq!(within(heard.recv()).await.as_deref(), Some("Allow"));
}

// Answering.

/// An answer from an observer that does not attend, and from one that left, is refused as not an
/// answerer's; the prompt stays open.
#[tokio::test(start_paused = true)]
async fn an_answer_from_an_observer_that_does_not_attend_or_that_left_is_refused() {
    let session = gated(deploying(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    let (left, _) = attach(&session.handle, attending(None)).await;
    let watcher = watch(&session.handle).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    let refused = answer(
        &session,
        &watcher,
        prompt.id,
        approve(ApprovalAnswer::Allow),
    )
    .await;
    assert!(
        matches!(refused, Err(MekaError::NotAnAnswerer { prompt: refused }) if refused == prompt.id.0),
        "{refused:?}"
    );
    let gone = left.id();
    drop(left);
    // The session hears of the departure before it serves a command sent after it.
    within(session.handle.status()).await.expect("a status");
    let refused = within(
        session
            .handle
            .answer(gone, prompt.id, approve(ApprovalAnswer::Allow)),
    )
    .await;
    assert!(
        matches!(refused, Err(MekaError::NotAnAnswerer { .. })),
        "{refused:?}"
    );
    answer(&session, &events, prompt.id, approve(ApprovalAnswer::Deny))
        .await
        .expect("still open");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some(DENIED));
}

/// An answer to a prompt that has closed is refused as gone.
#[tokio::test(start_paused = true)]
async fn an_answer_to_a_prompt_that_expired_is_refused_as_gone() {
    let session = gated(deploying(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(Some(Duration::from_secs(10)))).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    closed(&mut events, prompt.id).await;
    let refused = answer(&session, &events, prompt.id, approve(ApprovalAnswer::Allow)).await;
    assert!(
        matches!(refused, Err(MekaError::PromptGone { prompt: refused }) if refused == prompt.id.0),
        "{refused:?}"
    );
}

/// Of two answers sent at once, the first sent wins and the second finds the prompt gone.
#[tokio::test(start_paused = true)]
async fn of_two_answers_racing_the_first_sent_wins() {
    let session = gated(deploying(), ANSWERS).await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    let (other, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    let first = session
        .handle
        .answer(other.id(), prompt.id, approve(ApprovalAnswer::Deny));
    let second = session
        .handle
        .answer(events.id(), prompt.id, approve(ApprovalAnswer::Allow));
    assert!(matches!(
        within(second).await,
        Err(MekaError::PromptGone { .. })
    ));
    within(first).await.expect("the first wins");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some(DENIED));
}

/// An answer of the other kind than its prompt is refused, and the prompt stays open.
#[tokio::test(start_paused = true)]
async fn an_answer_of_the_other_kind_is_refused() {
    let session = gated(deploying(), ANSWERS).await;
    let observer = Observer {
        attends: Some(None),
        elicits: Some(ElicitationKinds::BOTH),
        ..Observer::default()
    };
    let (mut events, _) = attach(&session.handle, observer).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    let refused = answer(
        &session,
        &events,
        prompt.id,
        PromptAnswer::Elicitation(ElicitationResponse::Decline),
    )
    .await;
    assert!(
        matches!(refused, Err(MekaError::AnswerMismatch { .. })),
        "{refused:?}"
    );
    answer(&session, &events, prompt.id, approve(ApprovalAnswer::Allow))
        .await
        .expect("still open");
    until_ended(&mut events).await;
}

/// An observer that attaches while a prompt is open finds it in its snapshot, and can answer it;
/// what the session shows counts it while it is open.
#[tokio::test(start_paused = true)]
async fn a_late_joiner_finds_the_open_prompt_in_its_snapshot_and_answers_it() {
    let session = gated(deploying(), ON_RETURN).await;
    let mut events = watch(&session.handle).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    assert_eq!(session.handle.live().prompts_open, 1);
    let (late, snapshot): (Subscription, Snapshot) = attach(&session.handle, attending(None)).await;
    assert_eq!(
        snapshot
            .prompts
            .iter()
            .map(|open| open.id)
            .collect::<Vec<_>>(),
        vec![prompt.id]
    );
    answer(&session, &late, prompt.id, approve(ApprovalAnswer::Allow))
        .await
        .expect("answered");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some(RAN));
    assert_eq!(session.handle.live().prompts_open, 0);
}

// Elicitations.

fn eliciting_rounds(kind: &str) -> Vec<Vec<MockEvent>> {
    vec![tool_round(vec![elicit("call-1", kind)]), text_round("done")]
}

async fn asking_elicitation(kind: &str, answers: ClientAnswers) -> Opened {
    Setup::new(eliciting_rounds(kind))
        .tools(vec![Arc::new(Elicits)])
        .asking(answers)
        .open()
        .await
}

/// An elicitation answered reaches the server as it was answered: an acceptance of a form, and a
/// decline.
#[tokio::test(start_paused = true)]
async fn an_elicitation_is_answered_as_the_observer_answers_it() {
    for (given, said) in [
        (
            ElicitationResponse::Accept {
                content: Some(serde_json::json!({"name": "Ada"})),
            },
            "accept",
        ),
        (ElicitationResponse::Decline, "decline"),
    ] {
        let session = asking_elicitation("form", ANSWERS).await;
        let (mut events, _) = attach(&session.handle, eliciting(ElicitationKinds::BOTH)).await;
        let turn = start(&session, says("ask")).await;
        let prompt = opened(&mut events).await;
        assert_eq!(prompt.turn_id, Some(turn));
        assert!(matches!(
            &prompt.kind,
            PromptKind::Elicitation { server, kind: ElicitationKind::Form { .. }, .. }
                if server == "bridge"
        ));
        answer(
            &session,
            &events,
            prompt.id,
            PromptAnswer::Elicitation(given),
        )
        .await
        .expect("answered");
        let (seen, _) = until_ended(&mut events).await;
        assert_eq!(result_of(&seen, "call-1").as_deref(), Some(said));
    }
}

/// An elicitation expires after its minute, and the server is told the person declined.
#[tokio::test(start_paused = true)]
async fn an_elicitation_expires_after_its_minute() {
    let session = asking_elicitation("form", ANSWERS).await;
    let (mut events, _) = attach(&session.handle, eliciting(ElicitationKinds::BOTH)).await;
    start(&session, says("ask")).await;
    let prompt = opened(&mut events).await;
    assert_eq!(
        prompt.expires_at,
        Some(prompt.opened_at + chrono::Duration::seconds(60))
    );
    let early = for_a_while(&mut events, ELICITATION_TIMEOUT - Duration::from_millis(1)).await;
    assert_eq!(closes(&early), 0);
    // The MCP client's own bound falls at the same instant, and whichever is served first, the
    // prompt expired.
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        matches!(
            prompt_events(&seen).as_slice(),
            [PromptEvent::Closed { id, outcome: PromptOutcome::Expired, asked: Asked::Elicitation }] if *id == prompt.id
        ),
        "{:?}",
        prompt_events(&seen)
    );
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some("decline"));
}

/// An elicitation nobody attached can show is declined with a notice and never opened.
#[tokio::test(start_paused = true)]
async fn an_elicitation_nobody_attached_can_show_is_declined_with_a_notice_and_never_opened() {
    let session = asking_elicitation("form", ANSWERS).await;
    let shows_links = ElicitationKinds {
        form: false,
        url: true,
    };
    let (mut events, _) = attach(&session.handle, eliciting(shows_links)).await;
    start(&session, says("ask")).await;
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        prompt_events(&seen).is_empty(),
        "{:?}",
        prompt_events(&seen)
    );
    assert_eq!(
        nobody_to_ask(&seen),
        Some((
            Unasked::Form {
                server: "bridge".to_string()
            },
            Unanswerable::NobodyAttached
        ))
    );
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some("decline"));
}

/// An observer attached that shows forms is asked one on a session created to take no
/// elicitations: who can answer is what an observer declared.
#[tokio::test(start_paused = true)]
async fn an_observer_that_shows_forms_is_asked_on_a_session_created_to_take_no_elicitations() {
    let session = asking_elicitation("form", ClientAnswers {
        elicitations: false,
        ..ANSWERS
    })
    .await;
    let (mut events, _) = attach(&session.handle, eliciting(ElicitationKinds::BOTH)).await;
    start(&session, says("ask")).await;
    let prompt = opened(&mut events).await;
    answer(
        &session,
        &events,
        prompt.id,
        PromptAnswer::Elicitation(ElicitationResponse::Accept {
            content: Some(serde_json::json!({"name": "Ada"})),
        }),
    )
    .await
    .expect("answered");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some("accept"));
}

/// An elicitation of work nobody holds, on a session whose client comes back to answer but takes
/// no elicitations, waits for nobody: with nobody attached to show it, it is declined, and the
/// notice says the session takes none.
#[tokio::test(start_paused = true)]
async fn an_exempt_elicitation_on_a_session_that_takes_none_is_declined_as_the_sessions() {
    let session = asking_elicitation("form", ClientAnswers {
        elicitations: false,
        ..ON_RETURN
    })
    .await;
    let mut events = watch(&session.handle).await;
    start(&session, says("ask")).await;
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        prompt_events(&seen).is_empty(),
        "{:?}",
        prompt_events(&seen)
    );
    assert_eq!(
        nobody_to_ask(&seen).map(|(_, because)| because),
        Some(Unanswerable::SessionTakesNone)
    );
}

/// An elicitation is canceled once the last observer that could show it has been gone for the
/// grace.
#[tokio::test(start_paused = true)]
async fn an_elicitation_is_canceled_a_grace_after_the_last_who_could_show_it_left() {
    let session = asking_elicitation("url", ANSWERS).await;
    let mut events = watch(&session.handle).await;
    let (shower, _) = attach(&session.handle, eliciting(ElicitationKinds::BOTH)).await;
    start(&session, says("ask")).await;
    let prompt = opened(&mut events).await;
    drop(shower);
    let early = for_a_while(&mut events, GRACE - Duration::from_millis(1)).await;
    assert_eq!(closes(&early), 0);
    assert!(matches!(
        closed(&mut events, prompt.id).await,
        PromptOutcome::Canceled
    ));
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(result_of(&seen, "call-1").as_deref(), Some("cancel"));
}

/// An elicitation is canceled when its turn is stopped.
#[tokio::test(start_paused = true)]
async fn an_elicitation_is_canceled_when_its_turn_is_stopped() {
    let session = asking_elicitation("form", ANSWERS).await;
    let (mut events, _) = attach(&session.handle, eliciting(ElicitationKinds::BOTH)).await;
    start(&session, says("ask")).await;
    let prompt = opened(&mut events).await;
    within(session.handle.stop(None)).await.expect("stopped");
    assert!(matches!(
        closed(&mut events, prompt.id).await,
        PromptOutcome::Canceled
    ));
    let (_, ended) = until_ended(&mut events).await;
    assert_eq!(ended.ending.status, TurnStatus::Canceled);
}

/// On a session whose client comes back to answer, an elicitation in a turn nobody holds is opened
/// with nobody attached who could show it, and waits out an approval's half hour.
#[tokio::test(start_paused = true)]
async fn an_elicitation_in_a_turn_nobody_holds_waits_half_an_hour_on_a_session_that_answers_on_return()
 {
    let session = asking_elicitation("form", ON_RETURN).await;
    let mut events = watch(&session.handle).await;
    start(&session, says("ask")).await;
    let prompt = opened(&mut events).await;
    let limit = chrono::Duration::from_std(APPROVAL_TIMEOUT).expect("a limit");
    assert_eq!(prompt.expires_at, Some(prompt.opened_at + limit));
    let early = for_a_while(&mut events, GRACE * 10).await;
    assert_eq!(closes(&early), 0, "no grace cancels it");
}

// Files.

/// A working directory of the test's own with one file in it on the disk.
fn workspace(text: &str) -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().expect("a directory");
    let path = meka_base::workspace::canonical_for_test(directory.path()).join("notes.txt");
    std::fs::write(&path, text).expect("written");
    (directory, path)
}

/// A session at `workspace` with the file tools, in `directory`, running `rounds`.
async fn editing(directory: &tempfile::TempDir, rounds: Vec<Vec<MockEvent>>) -> Opened {
    let session = Setup::new(rounds)
        .approving_at(Permission::Workspace)
        .asking(ANSWERS)
        .file_tools()
        .open()
        .await;
    within(
        session
            .handle
            .set(SettingChange::Directory(directory.path().to_path_buf())),
    )
    .await
    .expect("moved");
    session
}

fn edit(id: &str, path: &Path) -> Vec<MockEvent> {
    call(
        id,
        "file_edit",
        serde_json::json!({
            "path": path.display().to_string(),
            "old_string": "text",
            "new_string": "edited",
            "force": true,
        }),
    )
}

fn read(id: &str, path: &Path) -> Vec<MockEvent> {
    call(
        id,
        "file_read",
        serde_json::json!({"path": path.display().to_string()}),
    )
}

/// An edit reads and writes through the service of the observer that attached with one: the
/// editor's buffer is edited, and the disk is not.
#[tokio::test(start_paused = true)]
async fn an_edit_reads_and_writes_through_the_attached_file_service() {
    let (directory, path) = workspace("disk text");
    let session = editing(&directory, vec![
        tool_round(vec![edit("call-1", &path)]),
        text_round("done"),
    ])
    .await;
    let editor = Arc::new(Editor::holding(&path, "buffer text"));
    let (mut events, _) = attach(&session.handle, Observer {
        files: Some(editor.clone()),
        ..Observer::default()
    })
    .await;
    start(&session, says("edit")).await;
    until_ended(&mut events).await;
    assert_eq!(editor.written(), vec![(
        path.clone(),
        "buffer edited".to_string()
    )]);
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "disk text");
}

/// With no file service attached, an edit reads and writes the disk.
#[tokio::test(start_paused = true)]
async fn an_edit_with_no_file_service_reads_and_writes_the_disk() {
    let (directory, path) = workspace("disk text");
    let session = editing(&directory, vec![
        tool_round(vec![edit("call-1", &path)]),
        text_round("done"),
    ])
    .await;
    let mut events = watch(&session.handle).await;
    start(&session, says("edit")).await;
    until_ended(&mut events).await;
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "disk edited");
}

/// A write the service fails is the call's failure, and never lands on the disk instead.
#[tokio::test(start_paused = true)]
async fn a_write_the_file_service_fails_never_touches_the_disk() {
    let (directory, path) = workspace("disk text");
    let session = editing(&directory, vec![
        tool_round(vec![edit("call-1", &path)]),
        text_round("done"),
    ])
    .await;
    let editor = Arc::new(Editor {
        fails_writes: true,
        ..Editor::holding(&path, "buffer text")
    });
    let (mut events, _) = attach(&session.handle, Observer {
        files: Some(editor.clone()),
        ..Observer::default()
    })
    .await;
    start(&session, says("edit")).await;
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        result_of(&seen, "call-1").is_some_and(|said| said.contains("refused the write")),
        "{:?}",
        result_of(&seen, "call-1")
    );
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "disk text");
}

/// A write whose read was served by an editor that has since left fails, and goes neither to the
/// disk nor to that editor; the next read of the file is served afresh, by the editor attached
/// then.
#[tokio::test(start_paused = true)]
async fn a_write_whose_reading_editor_left_fails_and_the_next_read_is_served_afresh() {
    let (directory, path) = workspace("disk text");
    let session = editing(&directory, vec![
        tool_round(vec![edit("call-1", &path)]),
        tool_round(vec![read("call-2", &path)]),
        text_round("done"),
    ])
    .await;
    let reached = Arc::new(Notify::new());
    let let_go = Arc::new(Notify::new());
    let leaving = Arc::new(Editor {
        holds_reads: Some((Arc::clone(&reached), Arc::clone(&let_go))),
        ..Editor::holding(&path, "buffer text")
    });
    let mut events = watch(&session.handle).await;
    let (attached, _) = attach(&session.handle, Observer {
        files: Some(leaving.clone()),
        ..Observer::default()
    })
    .await;
    start(&session, says("edit")).await;
    within(reached.notified()).await;
    drop(attached);
    within(session.handle.status()).await.expect("a status");
    let staying = Arc::new(Editor::holding(&path, "another buffer"));
    let (_staying, _) = attach(&session.handle, Observer {
        files: Some(staying.clone()),
        ..Observer::default()
    })
    .await;
    let_go.notify_one();
    let (seen, _) = until_ended(&mut events).await;
    assert!(
        result_of(&seen, "call-1").is_some_and(|said| said.contains("no longer attached")),
        "{:?}",
        result_of(&seen, "call-1")
    );
    assert!(leaving.written().is_empty() && staying.written().is_empty());
    assert_eq!(std::fs::read_to_string(&path).expect("read"), "disk text");
    assert_eq!(staying.reads.load(Ordering::SeqCst), 1, "read afresh");
    assert!(
        result_of(&seen, "call-2").is_some_and(|said| said.contains("another buffer")),
        "{:?}",
        result_of(&seen, "call-2")
    );
}

/// A second observer that would serve the session's files while one does is refused.
#[tokio::test(start_paused = true)]
async fn a_second_file_service_is_refused() {
    let session = Setup::new(Vec::new()).asking(ANSWERS).open().await;
    let first = within(session.handle.attach(Observer {
        files: Some(Arc::new(Editor::default())),
        ..Observer::default()
    }))
    .await
    .expect("the first serves");
    let refused = within(session.handle.attach(Observer {
        files: Some(Arc::new(Editor::default())),
        ..Observer::default()
    }))
    .await;
    assert!(matches!(refused, Err(MekaError::FileServiceTaken)));
    drop(first);
    within(session.handle.status()).await.expect("a status");
    within(session.handle.attach(Observer {
        files: Some(Arc::new(Editor::default())),
        ..Observer::default()
    }))
    .await
    .expect("served again once the first left");
}

/// A read the service says is not its own is read from the disk.
#[tokio::test(start_paused = true)]
async fn a_read_the_file_service_says_is_not_its_own_is_read_from_the_disk() {
    let (directory, path) = workspace("disk text");
    let session = editing(&directory, vec![
        tool_round(vec![read("call-1", &path)]),
        text_round("done"),
    ])
    .await;
    let editor = Arc::new(Editor::default());
    let (mut events, _) = attach(&session.handle, Observer {
        files: Some(editor.clone()),
        ..Observer::default()
    })
    .await;
    start(&session, says("read")).await;
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(
        editor.reads.load(Ordering::SeqCst),
        1,
        "the editor was asked"
    );
    assert!(
        result_of(&seen, "call-1").is_some_and(|said| said.contains("disk text")),
        "{:?}",
        result_of(&seen, "call-1")
    );
}

/// A read the service fails is the call's error, and is never read from the disk instead.
#[tokio::test(start_paused = true)]
async fn a_read_the_file_service_fails_is_the_calls_error_and_never_a_read_of_the_disk() {
    let (directory, path) = workspace("disk text");
    let session = editing(&directory, vec![
        tool_round(vec![read("call-1", &path)]),
        text_round("done"),
    ])
    .await;
    let editor = Arc::new(Editor {
        fails_reads: true,
        ..Editor::holding(&path, "buffer text")
    });
    let (mut events, _) = attach(&session.handle, Observer {
        files: Some(editor.clone()),
        ..Observer::default()
    })
    .await;
    start(&session, says("read")).await;
    let (seen, _) = until_ended(&mut events).await;
    let said = result_of(&seen, "call-1").expect("a result");
    assert!(
        said.contains("failed the read") && !said.contains("disk text"),
        "{said}"
    );
}

/// Two prompts of one tool open at once, answered allow for the session and then deny for the
/// session, leave the tool allowed for the session, as every host keeps such answers.
#[tokio::test(start_paused = true)]
async fn answers_for_the_session_to_two_prompts_of_one_tool_keep_its_allow_as_every_host_does() {
    let session = gated(
        vec![
            tool_round(vec![
                call("call-1", "deploy", serde_json::json!({})),
                call("call-2", "deploy", serde_json::json!({})),
            ]),
            tool_round(vec![call("call-3", "deploy", serde_json::json!({}))]),
            text_round("done"),
        ],
        ANSWERS,
    )
    .await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let first = opened(&mut events).await;
    let second = opened(&mut events).await;
    answer(
        &session,
        &events,
        first.id,
        approve(ApprovalAnswer::AllowForTheSession),
    )
    .await
    .expect("answered");
    answer(
        &session,
        &events,
        second.id,
        approve(ApprovalAnswer::DenyForTheSession),
    )
    .await
    .expect("answered");
    let (seen, _) = until_ended(&mut events).await;
    assert_eq!(
        prompt_events(&seen)
            .iter()
            .filter(|event| matches!(event, PromptEvent::Opened(_)))
            .count(),
        0,
        "the third call is not asked about"
    );
    assert_eq!(result_of(&seen, "call-3").as_deref(), Some(RAN));
}

/// An ask from a task that is neither the turn's nor a detached run's, taken while a turn waits for
/// the engine's admission, names no turn: that turn has run no call, and may yet be refused.
#[tokio::test(start_paused = true)]
async fn an_ask_from_a_task_that_is_neither_names_no_turn_while_one_waits_for_its_admission() {
    let starting = Trap::at(Spot::TurnsRow, Act::Hold);
    let session = Setup::new(vec![text_round("hello")])
        .asking(ANSWERS)
        .trapped(Arc::clone(&starting))
        .open()
        .await;
    let (mut events, _) = attach(&session.handle, attending(None)).await;
    let admitted = session.handle.start(says("hello"));
    within(starting.reached.notified()).await;
    let asks = Arc::clone(&session.agent.cells().asks);
    let asked = tokio::spawn(async move {
        asks.approve(approval_request(CancellationToken::new()))
            .await
    });
    let prompt = opened(&mut events).await;
    assert_eq!(prompt.turn_id, None);
    starting.open.notify_one();
    within(admitted).await.expect("admitted");
    answer(&session, &events, prompt.id, approve(ApprovalAnswer::Allow))
        .await
        .expect("answered");
    assert_eq!(
        within(asked).await.expect("asked"),
        PermissionOutcome::Allow
    );
}

/// Whether the turn in flight is held does not outlive the turn: after a held turn has ended, an
/// elicitation asked from a task that is neither, with no turn in flight, waits as work nobody
/// holds does.
#[tokio::test(start_paused = true)]
async fn the_held_turns_patience_does_not_outlive_the_turn() {
    let session = Setup::new(vec![text_round("hello")])
        .asking(ON_RETURN)
        .open()
        .await;
    let mut events = watch(&session.handle).await;
    start(&session, holding_on("hello")).await;
    until_ended(&mut events).await;
    let asks = Arc::clone(&session.agent.cells().asks);
    let patience = within(tokio::spawn(async move { asks.elicitation_timeout() }))
        .await
        .expect("measured");
    assert_eq!(patience, APPROVAL_TIMEOUT);
}

/// A session's asker names the session its prompts reach once the session has an id, and none
/// before.
#[tokio::test(start_paused = true)]
async fn a_sessions_asker_names_the_session_its_prompts_reach_once_it_has_an_id() {
    let session = Setup::new(vec![text_round("hello")])
        .unwritten()
        .asking(ANSWERS)
        .open()
        .await;
    let asks = Arc::clone(&session.agent.cells().asks);
    assert_eq!(asks.prompts_reach(), None);
    let mut events = watch(&session.handle).await;
    start(&session, says("hello")).await;
    until_ended(&mut events).await;
    assert!(session.handle.id().is_some());
    assert_eq!(asks.prompts_reach(), session.handle.id());
}

/// An observer that cannot answer a prompt's kind, attaching or leaving during its grace, neither
/// ends the grace nor starts it again: the prompt is canceled a grace after its last answerer
/// left.
#[tokio::test(start_paused = true)]
async fn an_observer_that_cannot_answer_neither_ends_nor_restarts_a_prompts_grace() {
    let session = gated(deploying(), ANSWERS).await;
    let mut events = watch(&session.handle).await;
    let (answerer, _) = attach(&session.handle, attending(None)).await;
    start(&session, says("deploy")).await;
    let prompt = opened(&mut events).await;
    drop(answerer);
    // The session hears of the departure before it serves a command sent after it.
    within(session.handle.status()).await.expect("a status");
    let left = Instant::now();
    assert_eq!(closes(&for_a_while(&mut events, GRACE / 3).await), 0);
    let passer_by = watch(&session.handle).await;
    assert_eq!(closes(&for_a_while(&mut events, GRACE / 3).await), 0);
    drop(passer_by);
    within(session.handle.status()).await.expect("a status");
    assert!(matches!(
        closed(&mut events, prompt.id).await,
        PromptOutcome::Canceled
    ));
    assert_eq!(Instant::now() - left, GRACE);
}

// Prompts and the asker on their own, where the order of what happens is the test's.

fn at_the_start() -> DateTime<Utc> {
    "2030-01-01T00:00:00Z".parse().expect("a time")
}

/// A question for approval of `deploy`, asked off every work's own task under `stop`, and where
/// its answer arrives.
fn asking_approval(stop: Option<CancellationToken>) -> (Ask, oneshot::Receiver<Reply>) {
    let (reply, answered) = oneshot::channel();
    let ask = Ask {
        asked_by: None,
        work: Work::Elsewhere,
        stop,
        question: Question::Approval {
            tool_name: "deploy".to_string(),
            input: serde_json::json!({}),
            primary_param: None,
            call: None,
        },
        reply,
    };
    (ask, answered)
}

fn prompts_on(answers: ClientAnswers) -> Prompts {
    Prompts::new(answers, GRACE, Arc::new(Desk::default()))
}

/// One observer, that answers approvals and never lets one expire.
fn one_attending() -> (ObserverId, HashMap<ObserverId, Observer>) {
    let id = ObserverId::for_test(1);
    (id, HashMap::from([(id, attending(None))]))
}

/// One observer, that serves the session's files through `editor`.
fn serving(editor: &Arc<Editor>) -> (ObserverId, HashMap<ObserverId, Observer>) {
    let id = ObserverId::for_test(1);
    let observer = Observer {
        files: Some(editor.clone()),
        ..Observer::default()
    };
    (id, HashMap::from([(id, observer)]))
}

fn opened_by(event: Option<Event>) -> Prompt {
    match event {
        Some(Event::Prompt(PromptEvent::Opened(prompt))) => prompt,
        other => panic!("no prompt opened: {other:?}"),
    }
}

fn is_canceled(answered: &mut oneshot::Receiver<Reply>) -> bool {
    matches!(
        answered.try_recv(),
        Ok(Reply::Approval(PermissionOutcome::Canceled))
    )
}

/// An answer to a prompt whose work was stopped before it was served finds the prompt gone, which
/// it closes as canceled; the work is answered canceled, and no "always" is kept.
#[tokio::test(start_paused = true)]
async fn an_answer_after_the_work_that_asked_was_stopped_finds_the_prompt_gone_and_keeps_nothing() {
    let mut prompts = prompts_on(ANSWERS);
    let (by, observers) = one_attending();
    let stop = CancellationToken::new();
    let (ask, mut answered) = asking_approval(Some(stop.clone()));
    let prompt = opened_by(prompts.ask(ask, at_the_start(), None, false, &observers));
    stop.cancel();
    let (result, closing) = prompts.answer(
        by,
        prompt.id,
        approve(ApprovalAnswer::AllowForTheSession),
        &observers,
    );
    assert!(
        matches!(result, Err(MekaError::PromptGone { .. })),
        "{result:?}"
    );
    assert!(
        matches!(
            closing,
            Some(Event::Prompt(PromptEvent::Closed { id, outcome: PromptOutcome::Canceled, .. }))
                if id == prompt.id
        ),
        "{closing:?}"
    );
    assert!(is_canceled(&mut answered));
    let (again, _answered) = asking_approval(None);
    opened_by(prompts.ask(again, at_the_start(), None, false, &observers));
}

/// A question asked as the session lets go opens nothing, and is answered canceled.
#[tokio::test(start_paused = true)]
async fn a_question_asked_as_the_session_lets_go_opens_nothing_and_is_answered_canceled() {
    let mut prompts = prompts_on(ANSWERS);
    let (_, observers) = one_attending();
    let (ask, mut answered) = asking_approval(None);
    let event = prompts.ask(ask, at_the_start(), None, true, &observers);
    assert!(event.is_none(), "{event:?}");
    assert_eq!(prompts.count(), 0);
    assert!(is_canceled(&mut answered));
}

/// A question whose work was stopped before it was taken opens nothing, and is answered canceled.
#[tokio::test(start_paused = true)]
async fn a_question_whose_work_was_already_stopped_opens_nothing() {
    let mut prompts = prompts_on(ANSWERS);
    let (_, observers) = one_attending();
    let stop = CancellationToken::new();
    stop.cancel();
    let (ask, mut answered) = asking_approval(Some(stop));
    let event = prompts.ask(ask, at_the_start(), None, false, &observers);
    assert!(event.is_none(), "{event:?}");
    assert_eq!(prompts.count(), 0);
    assert!(is_canceled(&mut answered));
}

/// An "always" answer that reached no asker, its work having gone, is not kept: the tool's next
/// call is asked again.
#[tokio::test(start_paused = true)]
async fn an_always_answer_that_reached_no_asker_is_not_kept() {
    let mut prompts = prompts_on(ANSWERS);
    let (by, observers) = one_attending();
    let (ask, answered) = asking_approval(None);
    let prompt = opened_by(prompts.ask(ask, at_the_start(), None, false, &observers));
    drop(answered);
    let (result, _) = prompts.answer(
        by,
        prompt.id,
        approve(ApprovalAnswer::AllowForTheSession),
        &observers,
    );
    assert!(
        matches!(result, Err(MekaError::PromptGone { .. })),
        "{result:?}"
    );
    let (again, _answered) = asking_approval(None);
    opened_by(prompts.ask(again, at_the_start(), None, false, &observers));
}

/// An approval nobody attends says why: the session was created to show none, or nobody attached
/// answers approvals.
#[tokio::test(start_paused = true)]
async fn an_approval_nobody_attends_says_whether_the_session_shows_approvals() {
    for (answers, because) in [
        (
            ClientAnswers {
                approvals: false,
                ..ANSWERS
            },
            Unanswerable::SessionTakesNone,
        ),
        (ANSWERS, Unanswerable::NobodyAttached),
    ] {
        let mut prompts = prompts_on(answers);
        let (ask, _answered) = asking_approval(None);
        let event = prompts.ask(ask, at_the_start(), None, false, &HashMap::new());
        assert!(
            matches!(
                &event,
                Some(Event::Notice(Notice { kind: NoticeKind::NobodyToAsk { because: found, .. }, .. }))
                    if *found == because
            ),
            "{event:?}"
        );
    }
}

/// An approval of work nobody holds waits for its client on a session that answers on return,
/// whether or not the session's own stream shows approvals: whoever attends once the client is
/// back answers it. An elicitation there waits only when the session takes elicitations.
#[tokio::test(start_paused = true)]
async fn an_exempt_approval_is_opened_on_a_session_whose_client_shows_none() {
    let mut prompts = prompts_on(ClientAnswers {
        approvals: false,
        ..ON_RETURN
    });
    let (ask, _answered) = asking_approval(None);
    let prompt = opened_by(prompts.ask(ask, at_the_start(), None, false, &HashMap::new()));
    assert_eq!(prompt.turn_id, None);
    assert_eq!(prompts.count(), 1);
}

/// The start step of a call that detaches runs on the turn's task with the call's stop set, and
/// asks as the turn's.
#[tokio::test(start_paused = true)]
async fn the_start_step_of_a_call_that_detaches_asks_as_the_turns() {
    let turn = Uuid::new_v4();
    let work = within_turn(
        turn,
        true,
        CancellationToken::new(),
        meka_base::ports::scope_call_cancellation(CancellationToken::new(), async {
            Work::of_this_task()
        }),
    )
    .await;
    assert!(
        matches!(work, Work::Turn { turn: found, held: true, .. } if found == turn),
        "{work:?}"
    );
}

/// The asker of a session posted on `desk`, sending where nothing reads.
fn asker(desk: &Arc<Desk>) -> Asking {
    let (reports, _) = crate::sink::Sink::channel();
    Asking::new(reports, ANSWERS, Arc::clone(desk))
}

/// A write with no read before it goes to the service attached now, not to the disk.
#[tokio::test(start_paused = true)]
async fn a_write_with_no_read_before_it_goes_to_the_service_attached_now() {
    let desk = Arc::new(Desk::default());
    let mut prompts = Prompts::new(ANSWERS, GRACE, Arc::clone(&desk));
    let asking = asker(&desk);
    let editor = Arc::new(Editor::default());
    let (id, observers) = serving(&editor);
    prompts.attached(id, &observers);
    let path = PathBuf::from("/workspace/notes.txt");
    let wrote = asking.write(&path, "words").await;
    assert!(matches!(wrote, Delegation::Served(())), "{wrote:?}");
    assert_eq!(editor.written(), vec![(path, "words".to_string())]);
}

/// A read takes the pin its path had: once the editor that served a path's read has left, a read
/// of it from the disk lets its write go to the disk.
#[tokio::test(start_paused = true)]
async fn a_read_from_the_disk_after_the_reading_editor_left_lets_its_write_go_to_the_disk() {
    let desk = Arc::new(Desk::default());
    let mut prompts = Prompts::new(ANSWERS, GRACE, Arc::clone(&desk));
    let asking = asker(&desk);
    let path = PathBuf::from("/workspace/notes.txt");
    let editor = Arc::new(Editor::holding(&path, "buffer text"));
    let (id, observers) = serving(&editor);
    prompts.attached(id, &observers);
    let wrote = within_turn(Uuid::new_v4(), false, CancellationToken::new(), async {
        let read = asking.read(&path, None, None).await;
        assert!(matches!(read, Delegation::Served(_)), "{read:?}");
        prompts.detached(id, &HashMap::new());
        let read = asking.read(&path, None, None).await;
        assert!(matches!(read, Delegation::Local), "{read:?}");
        asking.write(&path, "words").await
    })
    .await;
    assert!(matches!(wrote, Delegation::Local), "{wrote:?}");
}

/// A stop during the service's read answers the read canceled: the service is handed the stop of
/// the work that reads.
#[tokio::test(start_paused = true)]
async fn a_stop_during_the_file_services_read_answers_it_canceled() {
    let desk = Arc::new(Desk::default());
    let mut prompts = Prompts::new(ANSWERS, GRACE, Arc::clone(&desk));
    let asking = asker(&desk);
    let reached = Arc::new(Notify::new());
    let editor = Arc::new(Editor {
        stops_reads: Some(Arc::clone(&reached)),
        ..Editor::default()
    });
    let (id, observers) = serving(&editor);
    prompts.attached(id, &observers);
    let path = PathBuf::from("/workspace/notes.txt");
    let stop = CancellationToken::new();
    let read = within(within_turn(Uuid::new_v4(), false, stop.clone(), async {
        let (read, ()) = tokio::join!(asking.read(&path, None, None), async {
            reached.notified().await;
            stop.cancel();
        });
        read
    }))
    .await;
    assert!(
        matches!(&read, Delegation::Failed(error) if error.is_canceled()),
        "{read:?}"
    );
}

/// A detached run's read pins its write: once the editor that served the read has left, the run's
/// write fails, and goes neither to the disk nor to that editor.
#[tokio::test(start_paused = true)]
async fn a_detached_runs_write_fails_once_the_editor_that_served_its_read_left() {
    let path = PathBuf::from("/workspace/notes.txt");
    let editor = Arc::new(Editor::holding(&path, "buffer text"));
    let run = tokio::spawn(meka_base::ports::scope_call_cancellation(
        CancellationToken::new(),
        {
            let editor = Arc::clone(&editor);
            async move {
                let desk = Arc::new(Desk::default());
                let mut prompts = Prompts::new(ANSWERS, GRACE, Arc::clone(&desk));
                let asking = asker(&desk);
                let (id, observers) = serving(&editor);
                prompts.attached(id, &observers);
                let read = asking.read(&path, None, None).await;
                assert!(matches!(read, Delegation::Served(_)), "{read:?}");
                prompts.detached(id, &HashMap::new());
                asking.write(&path, "words").await
            }
        },
    ));
    let wrote = within(run).await.expect("the run ends");
    assert!(
        matches!(&wrote, Delegation::Failed(error) if !error.is_unservable_path() && !error.is_canceled()),
        "{wrote:?}"
    );
    assert!(editor.written().is_empty());
}
