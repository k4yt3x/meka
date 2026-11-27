//! Prompts: what a session's work asks the people attached to it, and the editor's files it reads
//! and writes through the one of them that serves them.
//!
//! Two sides, as the sink has. The turn's side is [`Asking`], the [`Asks`] a session's sink is
//! built with: it puts each question on the sink's channel, behind what the engine said before
//! asking, and waits for the answer on the task that asked. The session's side is [`Prompts`],
//! which the session's task owns: it answers a question at once or opens a prompt as it takes one,
//! and closes every prompt it opened in one of the ways `target.md` 4.5 names, each decided on the
//! session's own task: answered; expired; canceled once nobody who could answer it has been
//! attached for the grace; canceled because the work that asked was stopped. The fifth, refused
//! because nobody can answer, is a prompt never opened.
//!
//! A file read or write is no prompt: the asker calls the service the one observer that serves the
//! session's files attached with, which the session posts on the [`Desk`] its askers read.

use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::Duration,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use meka_base::{
    error::{MekaError, Result},
    frontend::{
        APPROVAL_TIMEOUT, Delegation, ELICITATION_TIMEOUT, ElicitationKind, ElicitationPrompt,
        ElicitationResponse, FrontendError, NoticeLevel, PermissionOutcome, PermissionRequest,
        StickyApprovals,
    },
};
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use uuid::Uuid;

use super::{
    event::{
        Answer as PromptAnswer, ApprovalAnswer, Asked, Event, Notice, NoticeKind, ObserverId,
        Prompt, PromptEvent, PromptId, PromptKind, PromptOutcome, Unanswerable, Unasked,
    },
    observer::Observer,
    sink::Report,
};

// The port the turn asks through.

/// What a turn asks of the people attached to its session: approvals, an MCP server's
/// elicitations, and an editor's files. The session's sink forwards the engine's and the tools'
/// questions here.
#[async_trait]
pub(crate) trait Asks: Send + Sync {
    async fn approve(&self, request: PermissionRequest) -> PermissionOutcome;
    async fn elicit(&self, prompt: ElicitationPrompt) -> ElicitationResponse;
    /// How long an elicitation stays answerable before it is declined for the person.
    fn elicitation_timeout(&self) -> Duration;
    async fn read_file(
        &self,
        path: &Path,
        line: Option<u32>,
        limit: Option<u32>,
    ) -> Delegation<String>;
    async fn write_file(&self, path: &Path, content: &str) -> Delegation<()>;
    /// Whether writes are served too.
    fn writes_files(&self) -> bool;
    /// The session whose observers answer what is asked here.
    fn prompts_reach(&self) -> Option<Uuid>;
}

/// The stand-in for prompts in the runtime's tests where prompts are not the subject: allows every
/// call, declines every elicitation, and leaves files to the local disk.
#[cfg(test)]
pub(crate) struct AllowingAsks;

#[cfg(test)]
#[async_trait]
impl Asks for AllowingAsks {
    async fn approve(&self, _request: PermissionRequest) -> PermissionOutcome {
        PermissionOutcome::Allow
    }

    async fn elicit(&self, _prompt: ElicitationPrompt) -> ElicitationResponse {
        ElicitationResponse::Decline
    }

    fn elicitation_timeout(&self) -> Duration {
        ELICITATION_TIMEOUT
    }

    async fn read_file(
        &self,
        _path: &Path,
        _line: Option<u32>,
        _limit: Option<u32>,
    ) -> Delegation<String> {
        Delegation::Local
    }

    async fn write_file(&self, _path: &Path, _content: &str) -> Delegation<()> {
        Delegation::Local
    }

    fn writes_files(&self) -> bool {
        false
    }

    fn prompts_reach(&self) -> Option<Uuid> {
        None
    }
}

// Who answers.

/// Who answers a session's prompts, as the session was created: stored on its row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ClientAnswers {
    /// Its client shows approval prompts: what a host attaches its own stream of a turn by. The
    /// session reads it only to say why an approval nobody attends was not asked.
    pub(crate) approvals: bool,
    /// Its clients show an MCP server's elicitations: what a host attaches its own stream by, and
    /// what lets an elicitation of work nobody holds wait with nobody attached to show it. An
    /// observer attached that shows a kind is asked it either way.
    pub(crate) elicitations: bool,
    /// Its client comes back to answer: a prompt of work nobody holds waits out its own limit,
    /// with nobody attached or once everyone who could answer it has left.
    pub(crate) on_return: bool,
    /// Its client is shown reasoning as it streams: what a host attaches its own stream by. Kept
    /// with the rest so a write of them loses nothing; the session reads it nowhere.
    pub(crate) shows_reasoning: bool,
}

/// An editor's files, served for one session by the observer that attached with it: what its
/// buffers hold is what a file tool reads, and where an edit computed from them lands.
#[async_trait]
pub(crate) trait FileService: Send + Sync {
    async fn read(
        &self,
        path: &Path,
        line: Option<u32>,
        limit: Option<u32>,
        stop: &CancellationToken,
    ) -> Served<String>;
    async fn write(&self, path: &Path, content: &str, stop: &CancellationToken) -> Served<()>;
    /// Whether writes are served too. Fixed for the life of the attachment.
    fn writes(&self) -> bool;
}

/// What a file service answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Served<T> {
    Done(T),
    /// Not the service's to serve: the local disk holds the same bytes, and is the only route.
    NotMine,
    /// The service failed. Never answered from the disk instead: the editor may hold unsaved text.
    Failed {
        message: String,
        transient: bool,
    },
    Stopped,
}

// The work that asks.

tokio::task_local! {
    /// The session's turn running on this task, which every ask made on it names: its calls, a
    /// sub-agent inside one of them, a compaction's checkpoint, the start step of a call that
    /// detaches.
    static TURN: TurnWork;
}

/// The turn a task runs, as its asks name it.
struct TurnWork {
    turn: Uuid,
    held: bool,
    stop: CancellationToken,
    /// The service each path's last read was served by, for the write that follows it. Gone with
    /// the turn.
    pins: Mutex<HashMap<PathBuf, Serving>>,
}

/// Run `future`, the session's turn `turn`, as the work every ask made on its task names.
pub(crate) async fn within_turn<F: Future>(
    turn: Uuid,
    held: bool,
    stop: CancellationToken,
    future: F,
) -> F::Output {
    let work = TurnWork {
        turn,
        held,
        stop,
        pins: Mutex::new(HashMap::new()),
    };
    TURN.scope(work, future).await
}

/// Whose work an ask made on this task now would be: what a sub-agent's turn runs as, read on the
/// task of the call that runs it.
pub(crate) fn this_work() -> Work {
    Work::of_this_task()
}

/// Run `future` as `work`, so every ask made on its task is that work's: a sub-agent's turn as the
/// call that runs it, whose turn, or run, the sub-agent's prompts are. Its own turn's id names
/// none.
pub(crate) async fn as_work<F: Future>(work: Work, future: F) -> F::Output {
    match work {
        Work::Turn { turn, held, stop } => within_turn(turn, held, stop, future).await,
        Work::Run { stop } => meka_base::frontend::scope_call_cancellation(stop, future).await,
        Work::Elsewhere => future.await,
    }
}

/// Whose work an ask is, each case told by a fact the asking task holds.
#[derive(Debug, Clone)]
pub(crate) enum Work {
    /// The session's turn: asked on the turn's own task.
    Turn {
        turn: Uuid,
        held: bool,
        stop: CancellationToken,
    },
    /// A detached run, outside every turn: asked on its task, which carries its stop.
    Run { stop: CancellationToken },
    /// Neither: a task that is not the asking work's own, as an MCP client answering a server's
    /// question on a task of its own. The work is the turn in flight as the session takes the
    /// ask, or none.
    Elsewhere,
}

impl Work {
    fn of_this_task() -> Self {
        if let Ok(work) = TURN.try_with(|work| Self::Turn {
            turn: work.turn,
            held: work.held,
            stop: work.stop.clone(),
        }) {
            return work;
        }
        match meka_base::frontend::current_call_cancellation() {
            Some(stop) => Self::Run { stop },
            None => Self::Elsewhere,
        }
    }

    /// What stops a file service's call made for this work: none for work that names no stop.
    fn stop(&self) -> CancellationToken {
        match self {
            Self::Turn { stop, .. } | Self::Run { stop } => stop.clone(),
            Self::Elsewhere => CancellationToken::new(),
        }
    }
}

// What travels.

/// A question on its way from the work that asks to the session's task, on the sink's channel.
#[derive(Debug)]
pub(crate) struct Ask {
    /// The sub-agent whose work asks; none for the session's own.
    asked_by: Option<Uuid>,
    work: Work,
    /// What stops the asking: an approval's call's own stop.
    stop: Option<CancellationToken>,
    question: Question,
    reply: oneshot::Sender<Reply>,
}

#[derive(Debug)]
enum Question {
    Approval {
        tool_name: String,
        input: serde_json::Value,
        primary_param: Option<String>,
        call: Option<meka_base::frontend::PromptedCall>,
    },
    Elicitation {
        server: String,
        message: String,
        kind: ElicitationKind,
        /// The MCP client's own bound on the question: the earlier of its patience and the end of
        /// the call that asked.
        deadline: Instant,
    },
}

impl Question {
    fn into_kind(self) -> (PromptKind, Option<Instant>) {
        match self {
            Self::Approval {
                tool_name,
                input,
                primary_param,
                call,
            } => (
                PromptKind::Approval {
                    tool_name,
                    input,
                    primary_param,
                    call,
                },
                None,
            ),
            Self::Elicitation {
                server,
                message,
                kind,
                deadline,
            } => (
                PromptKind::Elicitation {
                    server,
                    message,
                    kind,
                },
                Some(deadline),
            ),
        }
    }
}

/// What the session answers the work that asked.
#[derive(Debug)]
enum Reply {
    Approval(PermissionOutcome),
    Elicitation(ElicitationResponse),
}

impl Reply {
    /// The answer to a prompt nobody could answer, or that expired: a call is not consented to by
    /// silence, and a server is told the person declined.
    fn unanswered(kind: &PromptKind) -> Self {
        match kind {
            PromptKind::Approval { .. } => Self::Approval(PermissionOutcome::Deny),
            PromptKind::Elicitation { .. } => Self::Elicitation(ElicitationResponse::Decline),
        }
    }

    /// The answer to a prompt that was canceled.
    fn canceled(kind: &PromptKind) -> Self {
        match kind {
            PromptKind::Approval { .. } => Self::Approval(PermissionOutcome::Canceled),
            PromptKind::Elicitation { .. } => Self::Elicitation(ElicitationResponse::Cancel),
        }
    }
}

/// Send `reply` to an asker, which may have gone: its work was cut, and nothing waits for it.
fn tell(asker: oneshot::Sender<Reply>, reply: Reply) {
    if asker.send(reply).is_err() {
        tracing::debug!("the work that asked a prompt is gone before its answer");
    }
}

// What the session posts for its askers.

/// What the session's task posts for its askers to read without asking it: the session they ask,
/// whether the turn in flight is held, and the file service attached now. Only the session's task
/// writes it.
#[derive(Default)]
pub(crate) struct Desk {
    session: OnceLock<Uuid>,
    held: AtomicBool,
    files: RwLock<Option<Serving>>,
}

impl Desk {
    fn serving(&self) -> Option<Serving> {
        meka_base::sync::read(&self.files).clone()
    }

    /// Whether `observer` still serves the session's files.
    fn serves(&self, observer: ObserverId) -> bool {
        meka_base::sync::read(&self.files)
            .as_ref()
            .is_some_and(|serving| serving.observer == observer)
    }
}

/// The file service attached now, and the observer that attached with it.
#[derive(Clone)]
struct Serving {
    observer: ObserverId,
    service: Arc<dyn FileService>,
}

// The turn's side.

/// The turn's side: the [`Asks`] a session's sink is built with, which sends on the sink's own
/// channel so a question reaches the session behind what the engine said before it asked.
pub(crate) struct Asking {
    reports: mpsc::Sender<Report>,
    answers: ClientAnswers,
    desk: Arc<Desk>,
    /// The sub-agent session whose work asks through this asker, when it is one's.
    child: Option<Uuid>,
    /// Each detached run's pins, by the task it runs on and the path, with the run's stop. A pin
    /// goes when the run's stop fires or the run reads or writes the path again; the session fires
    /// a run's stop as the run ends, so what the run pinned goes with it.
    runs: Mutex<HashMap<(tokio::task::Id, PathBuf), (CancellationToken, Serving)>>,
}

impl Asking {
    /// The asker of the session `desk` is posted for, sending on `reports`, the sink's channel.
    pub(crate) fn new(
        reports: mpsc::Sender<Report>,
        answers: ClientAnswers,
        desk: Arc<Desk>,
    ) -> Self {
        Self {
            reports,
            answers,
            desk,
            child: None,
            runs: Mutex::new(HashMap::new()),
        }
    }

    /// The asker of `child`, a sub-agent session in this session's tree: its questions are this
    /// session's prompts naming the child, and its files are this session's.
    pub(crate) fn for_child(&self, child: Uuid) -> Self {
        Self {
            reports: self.reports.clone(),
            answers: self.answers,
            desk: Arc::clone(&self.desk),
            child: Some(child),
            runs: Mutex::new(HashMap::new()),
        }
    }

    /// Put `question` to the session and wait for its answer: none when the session is gone.
    async fn ask(
        &self,
        asked_by: Option<Uuid>,
        stop: Option<CancellationToken>,
        question: Question,
    ) -> Option<Reply> {
        let (reply, answered) = oneshot::channel();
        let ask = Ask {
            asked_by: asked_by.or(self.child),
            work: Work::of_this_task(),
            stop,
            question,
            reply,
        };
        if self
            .reports
            .send(Report::Asked(Box::new(ask)))
            .await
            .is_err()
        {
            tracing::debug!("a question reached a session that is gone");
            return None;
        }
        answered.await.ok()
    }

    /// Pin `serving` as what served `path`'s read for `work`'s write of it.
    fn pin(&self, work: &Work, path: &Path, serving: Serving) {
        match work {
            Work::Turn { .. } => {
                if TURN
                    .try_with(|turn| {
                        meka_base::sync::lock(&turn.pins).insert(path.to_path_buf(), serving)
                    })
                    .is_err()
                {
                    tracing::debug!("a turn's read was served off the turn's task");
                }
            }
            Work::Run { stop } => {
                if let Some(task) = tokio::task::try_id() {
                    let mut runs = meka_base::sync::lock(&self.runs);
                    runs.retain(|_, (stop, _)| !stop.is_cancelled());
                    runs.insert((task, path.to_path_buf()), (stop.clone(), serving));
                }
            }
            Work::Elsewhere => {}
        }
    }

    /// Take `work`'s pin of `path`: a read replaces it, and the write it pins releases it. A run's
    /// pins go once its stop has fired.
    fn unpin(&self, work: &Work, path: &Path) -> Option<Serving> {
        match work {
            Work::Turn { .. } => TURN
                .try_with(|turn| meka_base::sync::lock(&turn.pins).remove(path))
                .ok()
                .flatten(),
            Work::Run { .. } => {
                let task = tokio::task::try_id()?;
                let mut runs = meka_base::sync::lock(&self.runs);
                runs.retain(|_, (stop, _)| !stop.is_cancelled());
                let pinned = runs.remove(&(task, path.to_path_buf()));
                drop(runs);
                pinned.map(|(_, serving)| serving)
            }
            Work::Elsewhere => None,
        }
    }
}

#[async_trait]
impl Asks for Asking {
    async fn approve(&self, request: PermissionRequest) -> PermissionOutcome {
        let PermissionRequest {
            tool_name,
            primary_param,
            input,
            cancellation,
            tool_call,
            subagent_id,
        } = request;
        let question = Question::Approval {
            tool_name,
            input,
            primary_param,
            call: tool_call,
        };
        match self.ask(subagent_id, Some(cancellation), question).await {
            Some(Reply::Approval(outcome)) => outcome,
            // The session is gone, and its work was stopped with it.
            Some(Reply::Elicitation(_)) | None => PermissionOutcome::Canceled,
        }
    }

    async fn elicit(&self, prompt: ElicitationPrompt) -> ElicitationResponse {
        let ElicitationPrompt {
            server_name,
            kind,
            message,
            deadline,
            subagent_id,
        } = prompt;
        let question = Question::Elicitation {
            server: server_name,
            message,
            kind,
            deadline,
        };
        match self.ask(subagent_id, None, question).await {
            Some(Reply::Elicitation(response)) => response,
            Some(Reply::Approval(_)) | None => ElicitationResponse::Cancel,
        }
    }

    /// An approval's half hour where the session's client comes back to answer and the work that
    /// asks is not a held turn, as an approval waits there; the minute otherwise. Whose work it is
    /// is told as an ask tells it: a held turn is the turn's task's, a detached run is held by
    /// nobody, and a task that is neither asks for the turn in flight.
    fn elicitation_timeout(&self) -> Duration {
        let held = match Work::of_this_task() {
            Work::Turn { held, .. } => held,
            Work::Run { .. } => false,
            Work::Elsewhere => self.desk.held.load(Ordering::SeqCst),
        };
        if self.answers.on_return && !held {
            APPROVAL_TIMEOUT
        } else {
            ELICITATION_TIMEOUT
        }
    }

    async fn read_file(
        &self,
        path: &Path,
        line: Option<u32>,
        limit: Option<u32>,
    ) -> Delegation<String> {
        let work = Work::of_this_task();
        // A read replaces the pin its path had, whatever serves it.
        self.unpin(&work, path);
        let Some(serving) = self.desk.serving() else {
            return Delegation::Local;
        };
        match serving.service.read(path, line, limit, &work.stop()).await {
            Served::Done(text) => {
                self.pin(&work, path, serving);
                Delegation::Served(text)
            }
            served => delegation(served, "read"),
        }
    }

    async fn write_file(&self, path: &Path, content: &str) -> Delegation<()> {
        let work = Work::of_this_task();
        // A write goes where the read it follows was served, or nowhere: an edit computed from one
        // editor's buffer is neither the disk's nor another editor's to take.
        let serving = match self.unpin(&work, path) {
            Some(pinned) if self.desk.serves(pinned.observer) => pinned,
            Some(_) => {
                return Delegation::Failed(FrontendError::new(
                    "the editor that served this file's read is no longer attached",
                ));
            }
            None => match self.desk.serving() {
                Some(serving) => serving,
                None => return Delegation::Local,
            },
        };
        match serving.service.write(path, content, &work.stop()).await {
            Served::Done(()) => Delegation::Served(()),
            served => delegation(served, "write"),
        }
    }

    fn writes_files(&self) -> bool {
        self.desk
            .serving()
            .is_some_and(|serving| serving.service.writes())
    }

    fn prompts_reach(&self) -> Option<Uuid> {
        self.desk.session.get().copied()
    }
}

/// What a file service's answer other than done is to a file tool: one that is not the service's
/// to serve is the editor not serving the path, which routes a read to the disk; a failure never
/// does; a stop is the stop it is.
fn delegation<T>(served: Served<T>, what: &str) -> Delegation<T> {
    match served {
        Served::Done(value) => Delegation::Served(value),
        Served::NotMine => Delegation::Failed(FrontendError::unservable_path(format!(
            "the editor does not serve this file's {what}"
        ))),
        Served::Failed { message, .. } => Delegation::Failed(FrontendError::new(message)),
        Served::Stopped => {
            Delegation::Failed(FrontendError::canceled(&format!("the editor's {what}")))
        }
    }
}

// The session's side.

/// The turn in flight as the session knows it: the work an ask made on a task that is neither a
/// turn's nor a detached run's is taken to be.
pub(crate) struct CurrentTurn {
    pub(crate) turn: Uuid,
    pub(crate) held: bool,
    pub(crate) stop: CancellationToken,
}

/// What came due among the open prompts.
pub(crate) enum Due {
    /// The work that asked was stopped.
    Stopped(PromptId),
    /// The work that asked no longer waits for the answer: the call was cut, the server withdrew
    /// its question, or the task died.
    Gone(PromptId),
    /// A limit or a grace was reached.
    Time,
}

/// The session's side: its open prompts and the answers it keeps for the session, which only the
/// session's task holds.
pub(crate) struct Prompts {
    answers: ClientAnswers,
    grace: Duration,
    desk: Arc<Desk>,
    /// In the order they were opened.
    open: Vec<Open>,
    /// Each tool answered "for the session", and how, by the rule every host keeps them by. Kept
    /// while the session is resident.
    always: StickyApprovals,
}

/// A prompt that is open.
struct Open {
    prompt: Prompt,
    asker: oneshot::Sender<Reply>,
    /// The stop of the work that asked, read where an answer meets it, and what the loop waits on.
    stop: Option<(CancellationToken, Pin<Box<WaitForCancellationFutureOwned>>)>,
    deadline: Option<Instant>,
    /// Of work nobody holds, on a session whose client comes back to answer: it waits out its own
    /// limit whoever leaves.
    exempt: bool,
    /// Since when nobody attached could answer it.
    unanswered_since: Option<Instant>,
}

/// How an open prompt closes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Closing {
    Expired,
    /// Nobody who could answer it stayed attached.
    Abandoned,
    /// Its work was stopped, or its turn ended.
    Stopped,
    /// The work that asked went: past its limit it expired, and short of it was canceled.
    Gone,
}

impl Prompts {
    /// No prompt open yet, on a session created with `answers` whose absence rule waits `grace`,
    /// posting for its askers on `desk`.
    pub(crate) fn new(answers: ClientAnswers, grace: Duration, desk: Arc<Desk>) -> Self {
        Self {
            answers,
            grace,
            desk,
            open: Vec::new(),
            always: StickyApprovals::default(),
        }
    }

    /// The session's id, once it has one, for the prompts its own work asks.
    pub(crate) fn know_session(&self, id: Uuid) {
        self.desk.session.get_or_init(|| id);
    }

    /// Whether the turn now in flight is held, for an elicitation's patience asked off every
    /// work's own task.
    pub(crate) fn held_in_flight(&self, held: bool) {
        self.desk.held.store(held, Ordering::SeqCst);
    }

    /// Refuse an observer that would serve the session's files while another one does.
    pub(crate) fn may_attach(&self, observer: &Observer) -> Result<()> {
        if observer.files.is_some() && self.desk.serving().is_some() {
            return Err(MekaError::FileServiceTaken);
        }
        Ok(())
    }

    /// The observer `id` attached: it serves the session's files when it came with a service, and
    /// it may answer prompts nobody attached could.
    pub(crate) fn attached(&mut self, id: ObserverId, observers: &HashMap<ObserverId, Observer>) {
        if let Some(service) = observers
            .get(&id)
            .and_then(|observer| observer.files.clone())
        {
            *meka_base::sync::write(&self.desk.files) = Some(Serving {
                observer: id,
                service,
            });
        }
        self.attendance_changed(observers);
    }

    /// The observer `id` left: what it served is served no more, and a prompt only it could
    /// answer starts its grace.
    pub(crate) fn detached(&mut self, id: ObserverId, observers: &HashMap<ObserverId, Observer>) {
        {
            let mut files = meka_base::sync::write(&self.desk.files);
            if files.as_ref().is_some_and(|serving| serving.observer == id) {
                *files = None;
            }
        }
        self.attendance_changed(observers);
    }

    fn attendance_changed(&mut self, observers: &HashMap<ObserverId, Observer>) {
        let now = Instant::now();
        for open in &mut self.open {
            if anyone_answers(observers, &open.prompt.kind) {
                open.unanswered_since = None;
            } else {
                open.unanswered_since.get_or_insert(now);
            }
        }
    }

    /// Take `ask`: answer it at once, or open its prompt. A session letting go asks nothing new;
    /// an "always" answer settles it; work already stopped has nobody to ask; a prompt nobody can
    /// answer is never opened, the call denied or the elicitation declined with a notice. What to
    /// publish is answered.
    pub(crate) fn ask(
        &mut self,
        ask: Ask,
        now: DateTime<Utc>,
        current: Option<CurrentTurn>,
        closing: bool,
        observers: &HashMap<ObserverId, Observer>,
    ) -> Option<Event> {
        let Ask {
            asked_by,
            work,
            stop,
            question,
            reply,
        } = ask;
        let (turn_id, held, work_stop) = match work {
            Work::Turn { turn, held, stop } => (Some(turn), held, Some(stop)),
            Work::Run { stop } => (None, false, Some(stop)),
            Work::Elsewhere => match current {
                Some(current) => (Some(current.turn), current.held, Some(current.stop)),
                None => (None, false, None),
            },
        };
        let stop = stop.or(work_stop);
        let (kind, deadline) = question.into_kind();
        if closing {
            tell(reply, Reply::canceled(&kind));
            return None;
        }
        if let PromptKind::Approval { tool_name, .. } = &kind
            && let Some(remembered) = self.always.remembered(tool_name)
        {
            tell(reply, Reply::Approval(remembered));
            return None;
        }
        if stop.as_ref().is_some_and(CancellationToken::is_cancelled) {
            tell(reply, Reply::canceled(&kind));
            return None;
        }
        let exempt = self.answers.on_return && !held;
        let answerable = anyone_answers(observers, &kind);
        if let Some(because) = self.unanswerable(&kind, answerable, exempt) {
            tell(reply, Reply::unanswered(&kind));
            return Some(Event::Notice(nobody_to_ask(kind, because)));
        }
        let at = Instant::now();
        let deadline = match &kind {
            PromptKind::Approval { .. } => approval_limit(observers).map(|limit| at + limit),
            PromptKind::Elicitation { .. } => deadline,
        };
        let prompt = Prompt {
            id: PromptId(Uuid::new_v4()),
            // No work asks before the session's row is written: the engine writes it ahead of the
            // turn it opens.
            asked_by: asked_by
                .or_else(|| self.desk.session.get().copied())
                .unwrap_or_default(),
            turn_id,
            opened_at: now,
            expires_at: deadline.map(|deadline| {
                now + chrono::Duration::from_std(deadline.saturating_duration_since(at))
                    .unwrap_or(chrono::Duration::MAX)
            }),
            kind,
        };
        // An exempt prompt is opened though nobody is attached: its client comes back to answer it.
        self.open.push(Open {
            prompt: prompt.clone(),
            asker: reply,
            stop: stop.map(|stop| (stop.clone(), Box::pin(stop.cancelled_owned()))),
            deadline,
            exempt,
            unanswered_since: (!answerable).then_some(at),
        });
        Some(Event::Prompt(PromptEvent::Opened(prompt)))
    }

    /// Why nobody can answer a prompt of `kind`, when nobody can. An observer attached that
    /// answers the kind is asked, whatever the session was created with. Else an exempt prompt
    /// waits for its client: an approval always, an elicitation when the session takes them.
    /// Else nobody can, because the session takes none of the kind or because nobody attached
    /// answers it.
    fn unanswerable(
        &self,
        kind: &PromptKind,
        answerable: bool,
        exempt: bool,
    ) -> Option<Unanswerable> {
        if answerable {
            return None;
        }
        let takes = match kind {
            PromptKind::Approval { .. } => self.answers.approvals,
            PromptKind::Elicitation { .. } => self.answers.elicitations,
        };
        if exempt && (takes || matches!(kind, PromptKind::Approval { .. })) {
            return None;
        }
        Some(if takes {
            Unanswerable::NobodyAttached
        } else {
            Unanswerable::SessionTakesNone
        })
    }

    /// Answer the prompt `id` with `answer`, from the observer `by`: the first answer wins, and the
    /// work that asked is handed it. Refused for a prompt that is not open, an observer that is not
    /// attached or did not declare it answers that kind, and an answer of the other kind. Answers
    /// the command's result and what to publish.
    pub(crate) fn answer(
        &mut self,
        by: ObserverId,
        id: PromptId,
        answer: PromptAnswer,
        observers: &HashMap<ObserverId, Observer>,
    ) -> (Result<()>, Option<Event>) {
        let prompt = id.0;
        let Some((at, open)) = self
            .open
            .iter()
            .enumerate()
            .find(|(_, open)| open.prompt.id == id)
        else {
            return (Err(MekaError::PromptGone { prompt }), None);
        };
        // A stop served before the answer closed the prompt, whichever arm of the loop runs first:
        // work that was stopped is never handed an answer that would run its call.
        if open
            .stop
            .as_ref()
            .is_some_and(|(stop, _)| stop.is_cancelled())
        {
            let closed = self.close(id, Closing::Stopped, Instant::now());
            return (Err(MekaError::PromptGone { prompt }), closed);
        }
        let kind = &open.prompt.kind;
        if !observers
            .get(&by)
            .is_some_and(|observer| answers(observer, kind))
        {
            return (Err(MekaError::NotAnAnswerer { prompt }), None);
        }
        let reply = match (kind, &answer) {
            (PromptKind::Approval { .. }, PromptAnswer::Approval(approval)) => {
                Reply::Approval(outcome_of(*approval))
            }
            (PromptKind::Elicitation { .. }, PromptAnswer::Elicitation(response)) => {
                Reply::Elicitation(response.clone())
            }
            _ => return (Err(MekaError::AnswerMismatch { prompt }), None),
        };
        let Open {
            prompt: opened,
            asker,
            deadline,
            ..
        } = self.open.remove(at);
        if asker.send(reply).is_err() {
            // The work that asked went before the answer reached it: nothing waits for the answer.
            return (
                Err(MekaError::PromptGone { prompt }),
                Some(closed(&opened, gone(deadline, Instant::now()))),
            );
        }
        // An "always" answer is kept only when the asker received the answer it came with.
        if let (PromptKind::Approval { tool_name, .. }, PromptAnswer::Approval(approval)) =
            (&opened.kind, &answer)
        {
            match approval {
                ApprovalAnswer::AllowForTheSession => self.always.remember_allow(tool_name),
                ApprovalAnswer::DenyForTheSession => self.always.remember_deny(tool_name),
                ApprovalAnswer::Allow | ApprovalAnswer::Deny => {}
            }
        }
        (
            Ok(()),
            Some(closed(&opened, PromptOutcome::Answered(answer))),
        )
    }

    /// What comes due first among the open prompts: the stop of the work that asked, an asker
    /// gone, or a limit or a grace reached. Never while none is open. One future for all of them,
    /// so the session's loop serves every prompt's deadlines in one arm.
    pub(crate) async fn due(&mut self) -> Due {
        if self.open.is_empty() {
            return std::future::pending().await;
        }
        let next = self.next_deadline();
        let mut sleep = std::pin::pin!(until(next));
        std::future::poll_fn(|context| {
            for open in &mut self.open {
                if let Some((_, stop)) = &mut open.stop
                    && stop.as_mut().poll(context).is_ready()
                {
                    return Poll::Ready(Due::Stopped(open.prompt.id));
                }
                if open.asker.poll_closed(context).is_ready() {
                    return Poll::Ready(Due::Gone(open.prompt.id));
                }
            }
            sleep.as_mut().poll(context).map(|()| Due::Time)
        })
        .await
    }

    /// The earliest of the open prompts' limits and graces.
    fn next_deadline(&self) -> Option<Instant> {
        self.open
            .iter()
            .flat_map(|open| {
                let grace = open
                    .unanswered_since
                    .filter(|_| !open.exempt)
                    .map(|since| since + self.grace);
                open.deadline.into_iter().chain(grace)
            })
            .min()
    }

    /// Close what `due` says came due, answering the work that asked. What to publish is answered.
    pub(crate) fn settle(&mut self, due: Due) -> Vec<Event> {
        let now = Instant::now();
        let closing: Vec<(PromptId, Closing)> = match due {
            Due::Stopped(id) => vec![(id, Closing::Stopped)],
            Due::Gone(id) => vec![(id, Closing::Gone)],
            Due::Time => self
                .open
                .iter()
                .filter_map(|open| {
                    if open.deadline.is_some_and(|deadline| deadline <= now) {
                        return Some((open.prompt.id, Closing::Expired));
                    }
                    let abandoned = !open.exempt
                        && open
                            .unanswered_since
                            .is_some_and(|since| since + self.grace <= now);
                    abandoned.then_some((open.prompt.id, Closing::Abandoned))
                })
                .collect(),
        };
        closing
            .into_iter()
            .filter_map(|(id, how)| self.close(id, how, now))
            .collect()
    }

    /// Close every prompt of `turn`, which has ended: the work that asked them is over.
    pub(crate) fn close_turn(&mut self, turn: Uuid) -> Vec<Event> {
        let now = Instant::now();
        let ids: Vec<PromptId> = self
            .open
            .iter()
            .filter(|open| open.prompt.turn_id == Some(turn))
            .map(|open| open.prompt.id)
            .collect();
        ids.into_iter()
            .filter_map(|id| self.close(id, Closing::Stopped, now))
            .collect()
    }

    /// Close every prompt still open, as the session lets go.
    pub(crate) fn close_all(&mut self) -> Vec<Event> {
        let now = Instant::now();
        let ids: Vec<PromptId> = self.open.iter().map(|open| open.prompt.id).collect();
        ids.into_iter()
            .filter_map(|id| self.close(id, Closing::Stopped, now))
            .collect()
    }

    fn close(&mut self, id: PromptId, how: Closing, now: Instant) -> Option<Event> {
        let at = self.open.iter().position(|open| open.prompt.id == id)?;
        let Open {
            prompt,
            asker,
            deadline,
            ..
        } = self.open.remove(at);
        let outcome = match how {
            Closing::Expired => {
                tell(asker, Reply::unanswered(&prompt.kind));
                PromptOutcome::Expired
            }
            Closing::Abandoned | Closing::Stopped => {
                tell(asker, Reply::canceled(&prompt.kind));
                PromptOutcome::Canceled
            }
            Closing::Gone => gone(deadline, now),
        };
        Some(closed(&prompt, outcome))
    }

    /// The prompts open now, in the order they were opened.
    pub(crate) fn open(&self) -> Vec<Prompt> {
        self.open.iter().map(|open| open.prompt.clone()).collect()
    }

    /// How many prompts are open.
    pub(crate) fn count(&self) -> usize {
        self.open.len()
    }
}

/// How a prompt whose asker went closed: an asker gone at or past its limit was cut by that limit,
/// as the MCP client cuts an elicitation at the same instant the session would.
fn gone(deadline: Option<Instant>, now: Instant) -> PromptOutcome {
    if deadline.is_some_and(|deadline| deadline <= now) {
        PromptOutcome::Expired
    } else {
        PromptOutcome::Canceled
    }
}

fn closed(prompt: &Prompt, outcome: PromptOutcome) -> Event {
    Event::Prompt(PromptEvent::Closed {
        id: prompt.id,
        outcome,
        asked: Asked::of(&prompt.kind),
    })
}

fn outcome_of(answer: ApprovalAnswer) -> PermissionOutcome {
    match answer {
        ApprovalAnswer::Allow | ApprovalAnswer::AllowForTheSession => PermissionOutcome::Allow,
        ApprovalAnswer::Deny | ApprovalAnswer::DenyForTheSession => PermissionOutcome::Deny,
    }
}

/// Whether `observer` declared it answers prompts of `kind`: an approval when it attends, an
/// elicitation when it shows its kind.
fn answers(observer: &Observer, kind: &PromptKind) -> bool {
    match kind {
        PromptKind::Approval { .. } => observer.attends.is_some(),
        PromptKind::Elicitation { kind, .. } => {
            observer.elicits.is_some_and(|elicits| elicits.covers(kind))
        }
    }
}

fn anyone_answers(observers: &HashMap<ObserverId, Observer>, kind: &PromptKind) -> bool {
    observers.values().any(|observer| answers(observer, kind))
}

/// An approval's limit, fixed as it opens, so an observer attaching later does not move it: the
/// shortest any observer attending sets, none when one of them lets nothing expire, and an
/// approval's bound when nobody attends, which only an exempt prompt opens with.
fn approval_limit(observers: &HashMap<ObserverId, Observer>) -> Option<Duration> {
    let mut attending = observers
        .values()
        .filter_map(|observer| observer.attends)
        .peekable();
    if attending.peek().is_none() {
        return Some(APPROVAL_TIMEOUT);
    }
    attending.try_fold(Duration::MAX, |shortest, limit| {
        limit.map(|limit| shortest.min(limit))
    })
}

/// The notice that says a prompt nobody could answer was not asked, in the words every host says
/// it in today.
fn nobody_to_ask(kind: PromptKind, because: Unanswerable) -> Notice {
    match kind {
        PromptKind::Approval { tool_name, .. } => Notice {
            level: NoticeLevel::Warn,
            text: meka_base::frontend::Notice::approval_refused_without_asking(&tool_name).text,
            kind: NoticeKind::NobodyToAsk {
                unasked: Unasked::Approval { tool: tool_name },
                because,
            },
        },
        PromptKind::Elicitation { server, kind, .. } => {
            let reason = match because {
                Unanswerable::NobodyAttached => "nobody attached can show it",
                Unanswerable::SessionTakesNone => "the session takes no elicitations",
            };
            let text = meka_base::frontend::Notice::elicitation_declined(&server, reason).text;
            let unasked = match kind {
                ElicitationKind::Form { .. } => Unasked::Form { server },
                ElicitationKind::Url { .. } => Unasked::Url { server },
            };
            Notice {
                level: NoticeLevel::Warn,
                text,
                kind: NoticeKind::NobodyToAsk { unasked, because },
            }
        }
    }
}

/// Until `deadline`, on tokio's clock so a test can advance it; never without one.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
