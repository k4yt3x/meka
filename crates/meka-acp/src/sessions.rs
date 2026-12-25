//! The sessions the editor has open. For each: the handle it attached to, the translator the
//! request layer and the session's reader share, and the reader, a task of its own that reads the
//! session's events, sends what they tell, puts its prompts to the editor, and answers each request
//! whose answer follows events once it has read what was published ahead of the answer.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use agent_client_protocol::{
    Client,
    v1::{
        ConnectionTo, Responder,
        schema::{
            ClientCapabilities, ForkSessionResponse, LoadSessionResponse, NewSessionResponse,
            PromptResponse, ResumeSessionResponse, SessionConfigOption, SessionId,
            SessionModeState, SessionUpdate, SetSessionConfigOptionResponse,
            SetSessionModeResponse, StopReason,
        },
    },
};
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use meka_base::{
    conversation::{ContentBlock, ToolResultContent},
    error::MekaError,
    image::ImageSource,
    turn::TurnSource,
};
use meka_runtime::{
    catalog::Blob,
    edits::Compacted,
    event::{Event, Published, ReadFrom, Recorded, Row, RowPosition, SessionRecord, Snapshot},
    handle::{Pending, Released, SessionHandle, SettingChange, Stopped, TurnAdmitted, Undelivered},
    history::HistoryEdge,
    observer::{ElicitationKinds, Observer, Subscription},
    process::{OpenOptions, Runtime, Workspace},
    prompt::ClientAnswers,
    tree::TaskFilter,
};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use super::{
    Latch, Sent, Serving, Wire,
    asks::{EditorFiles, Relay, Relayed},
    cards::EditorThread,
    client::SharedClientState,
    errors::{acp_error_for, internal_error},
    host_stop,
    prompt::available_commands,
    updates::{AskedBy, HostStop, Said, Stored, TurnAnswer, Updates},
};

/// How many entries of history a replay reads at a time. A test's page is a few entries, so that
/// the short histories tests make take several reads.
pub(super) const REPLAY_PAGE_ENTRIES: usize = if cfg!(test) { 3 } else { 2_000 };

/// Who answers the prompts of a session the editor has open: the editor, which shows approvals,
/// elicitations and reasoning, and does not come back to answer once it has left.
pub(super) const ANSWERS: ClientAnswers = ClientAnswers {
    approvals: true,
    elicitations: true,
    on_return: false,
    shows_reasoning: true,
};

/// The connection's sessions, and what serves them.
pub(super) struct Host {
    pub(super) runtime: Runtime,
    pub(super) serving: Serving,
    /// What the editor advertised at `initialize`.
    pub(super) client: SharedClientState,
    pub(super) latch: Latch,
    sessions: std::sync::Mutex<HashMap<Uuid, Open>>,
    readers: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Where a test holds every reader as it is about to take its session's `Closed`.
    #[cfg(test)]
    held_at_closed: std::sync::Mutex<Option<Arc<HeldForTest>>>,
    /// Where a test holds every reader as it is about to take a turn's end.
    #[cfg(test)]
    held_at_ended: std::sync::Mutex<Option<Arc<HeldForTest>>>,
    /// Where a test holds every reader as it is about to answer a prompt with the turn's end it
    /// has read.
    #[cfg(test)]
    held_at_answering: std::sync::Mutex<Option<Arc<HeldForTest>>>,
    /// Where a test holds every delete the runtime has answered, ahead of the host forgetting its
    /// session.
    #[cfg(test)]
    held_at_forgetting: std::sync::Mutex<Option<Arc<HeldForTest>>>,
    /// A test has every reader take a turn's end before the admission of the prompt that started
    /// it.
    #[cfg(test)]
    ends_ahead_of_admissions: AtomicBool,
    /// A test has every reader take a turn's end before a compaction's answer that is an error,
    /// and is told each time one holds such an answer.
    #[cfg(test)]
    ends_ahead_of_compaction_errors: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
}

/// A point a test holds a reader or a delete at: it says it has reached it, and waits to be let
/// go.
#[cfg(test)]
#[derive(Default)]
pub(super) struct HeldForTest {
    pub(super) reached: tokio::sync::Notify,
    pub(super) go: tokio::sync::Notify,
}

/// A session the editor has open, as the table holds it.
struct Open {
    session: Session,
    /// What it is opened again with once it has been let go for idleness: no workspace, so the
    /// row's.
    reopen: OpenOptions,
}

/// What one reader of a session is handed, and the request layer reaches the session by: a session
/// opened again has another, so a reader that ends touches nothing of the one that follows it.
#[derive(Clone)]
pub(super) struct Session {
    pub(super) handle: SessionHandle,
    translator: Arc<std::sync::Mutex<Translator>>,
    jobs: mpsc::UnboundedSender<Job>,
    pub(super) wire: Wire,
    phase: Arc<Phase>,
}

/// The session's translator, which its reader builds from the snapshot it attached with: until
/// then, the marks the request layer makes, in the order it made them.
#[derive(Default)]
struct Translator {
    updates: Option<Updates>,
    early: Vec<Early>,
    /// How many times the editor has canceled the session's work so far: each `session/cancel`,
    /// and its `session/close`. Counted beside the translator, so a prompt's answer is written
    /// either wholly before a cancel or after it is counted ([`Session::answer`]).
    cancels: u64,
}

impl Translator {
    /// Hold `updates` from now on, told first the marks made meanwhile, in the order they were
    /// made.
    fn ready(&mut self, mut updates: Updates) {
        for early in std::mem::take(&mut self.early) {
            match early {
                Early::Asking(change) => updates.asking(&change),
                Early::Stopped(turn, stop) => updates.host_stopped(turn, stop),
                Early::NothingStopped(stop) => updates.nothing_stopped(stop),
            }
        }
        self.updates = Some(updates);
    }
}

/// A mark made before the translator exists.
enum Early {
    Asking(SettingChange),
    Stopped(Option<Uuid>, HostStop),
    NothingStopped(HostStop),
}

/// Where one reader of a session stands.
struct Phase {
    /// The reader holds the snapshot: the session opened, and a request that finds it let go opens
    /// it again.
    opened: AtomicBool,
    /// Why it never opened.
    failed: OnceLock<MekaError>,
    /// Closed as the reader ends.
    ended: watch::Receiver<()>,
}

/// A `session/prompt` still to answer: where its answer goes, and how many of the editor's cancels
/// had been counted when it arrived ([`Session::owed`]).
pub(super) struct Owed {
    pub(super) responder: Responder<PromptResponse>,
    cancels: u64,
}

/// What a request hands the session's reader, whose answer follows the session's events.
pub(super) enum Job {
    /// A prompt, sent as `admitted`: answered at its turn's end, or with the start's refusal.
    Prompted {
        admitted: Pending<TurnAdmitted>,
        owed: Owed,
    },
    /// A change of a setting the editor asked for `by` one of its requests, sent as `answer`.
    Changed {
        by: AskedBy,
        change: SettingChange,
        answer: Pending<SessionRecord>,
        responder: ChangeResponder,
    },
    /// A compaction a prompt asked for, sent as `compacted`: answered as its turn's end answers,
    /// or with the refusal of one that never began.
    Compacted {
        compacted: Pending<Compacted>,
        owed: Owed,
    },
    /// A stop the editor asked for, marked as `stop` and sent as `stopped`: settled on the
    /// translator once answered.
    Stopped {
        stop: HostStop,
        stopped: Pending<Stopped>,
    },
}

/// The request a change answers.
pub(super) enum ChangeResponder {
    Mode(Responder<SetSessionModeResponse>),
    Option(Responder<SetSessionConfigOptionResponse>),
}

/// What a reader opens the session for, and the request it answers once it has.
pub(super) enum Opening {
    New(Responder<NewSessionResponse>),
    Load(Responder<LoadSessionResponse>),
    Resume(Responder<ResumeSessionResponse>),
    Fork(Responder<ForkSessionResponse>),
    /// Again, behind a request that found it let go for idleness: answering nothing, the editor
    /// showing the thread.
    Again,
}

impl Opening {
    /// What the editor already shows of the session.
    fn thread(&self) -> EditorThread {
        match self {
            Self::New(_) | Self::Load(_) => EditorThread::Empty,
            Self::Resume(_) | Self::Fork(_) | Self::Again => EditorThread::Inherited,
        }
    }
}

impl Host {
    /// A host with no sessions open yet.
    pub(super) fn new(runtime: Runtime, serving: Serving) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            serving,
            client: SharedClientState::default(),
            latch: Latch::default(),
            sessions: std::sync::Mutex::default(),
            readers: std::sync::Mutex::default(),
            #[cfg(test)]
            held_at_closed: std::sync::Mutex::default(),
            #[cfg(test)]
            held_at_ended: std::sync::Mutex::default(),
            #[cfg(test)]
            held_at_answering: std::sync::Mutex::default(),
            #[cfg(test)]
            held_at_forgetting: std::sync::Mutex::default(),
            #[cfg(test)]
            ends_ahead_of_admissions: AtomicBool::new(false),
            #[cfg(test)]
            ends_ahead_of_compaction_errors: std::sync::Mutex::default(),
        })
    }

    /// Have every reader take a turn's end before the admission of the prompt that started it.
    #[cfg(test)]
    pub(super) fn read_ends_ahead_of_admissions_for_test(&self) {
        self.ends_ahead_of_admissions.store(true, Ordering::SeqCst);
    }

    /// Have every reader take a turn's end before a compaction's answer that is an error, from now
    /// on: what this answers is told each time a reader holds one.
    #[cfg(test)]
    pub(super) fn read_ends_ahead_of_compaction_errors_for_test(&self) -> Arc<tokio::sync::Notify> {
        let held = Arc::new(tokio::sync::Notify::new());
        *meka_base::sync::lock(&self.ends_ahead_of_compaction_errors) = Some(Arc::clone(&held));
        held
    }

    /// Hold no reader from now on.
    #[cfg(test)]
    pub(super) fn stop_holding_for_test(&self) {
        *meka_base::sync::lock(&self.held_at_closed) = None;
        *meka_base::sync::lock(&self.held_at_ended) = None;
        *meka_base::sync::lock(&self.held_at_answering) = None;
    }

    /// Hold every reader as it is about to take its session's `Closed`, from now on.
    #[cfg(test)]
    pub(super) fn hold_at_closed_for_test(&self) -> Arc<HeldForTest> {
        let held = Arc::new(HeldForTest::default());
        *meka_base::sync::lock(&self.held_at_closed) = Some(Arc::clone(&held));
        held
    }

    /// Hold every reader as it is about to take a turn's end, from now on.
    #[cfg(test)]
    pub(super) fn hold_at_ended_for_test(&self) -> Arc<HeldForTest> {
        let held = Arc::new(HeldForTest::default());
        *meka_base::sync::lock(&self.held_at_ended) = Some(Arc::clone(&held));
        held
    }

    /// Hold every reader as it is about to answer a prompt with the turn's end it has read, from
    /// now on.
    #[cfg(test)]
    pub(super) fn hold_at_answering_for_test(&self) -> Arc<HeldForTest> {
        let held = Arc::new(HeldForTest::default());
        *meka_base::sync::lock(&self.held_at_answering) = Some(Arc::clone(&held));
        held
    }

    /// Hold every delete the runtime has answered as it is about to forget its session, from now
    /// on.
    #[cfg(test)]
    pub(super) fn hold_at_forgetting_for_test(&self) -> Arc<HeldForTest> {
        let held = Arc::new(HeldForTest::default());
        *meka_base::sync::lock(&self.held_at_forgetting) = Some(Arc::clone(&held));
        held
    }

    /// Where a delete the runtime has answered waits while a test holds it.
    #[cfg(test)]
    pub(super) async fn forgetting_for_test(&self) {
        let held = meka_base::sync::lock(&self.held_at_forgetting).clone();
        if let Some(held) = held {
            held.reached.notify_one();
            held.go.notified().await;
        }
    }

    /// What a session opened with `directory` and `roots` the editor named is opened with. Opened
    /// again once it has been let go for idleness, it takes them from its row, which another
    /// process may have moved meanwhile ([`Self::open`]).
    pub(super) fn opened_with(&self, directory: PathBuf, roots: Vec<PathBuf>) -> OpenOptions {
        OpenOptions {
            workspace: Some(Workspace { directory, roots }),
            run_roots: self.serving.run_roots.clone(),
            readable_roots: Some(self.serving.readable_roots.clone()),
            answers: Some(ANSWERS),
            ..OpenOptions::default()
        }
    }

    /// Attach to session `id`, `handle`, opened with `reopen`, for the editor on `connection`, and
    /// start its reader, which answers what `opening` asks: the session is open from now on, so a
    /// request for it behind this one is sent to the same handle and served once it has opened.
    /// Opened again after idleness, it is opened as `reopen` but for the workspace, its row's.
    pub(super) fn open(
        self: &Arc<Self>,
        id: Uuid,
        handle: SessionHandle,
        reopen: OpenOptions,
        opening: Opening,
        connection: &ConnectionTo<Client>,
    ) {
        let mut sessions = meka_base::sync::lock(&self.sessions);
        self.attach(&mut sessions, id, handle, reopen, opening, connection);
    }

    /// [`Self::open`], in `sessions` the caller has locked: the entry is in before its reader can
    /// look for it.
    fn attach(
        self: &Arc<Self>,
        sessions: &mut HashMap<Uuid, Open>,
        id: Uuid,
        handle: SessionHandle,
        reopen: OpenOptions,
        opening: Opening,
        connection: &ConnectionTo<Client>,
    ) {
        let wire = Wire {
            connection: connection.clone(),
            session_id: SessionId::new(id.to_string()),
            latch: self.latch.clone(),
        };
        let capabilities = self.client.capabilities();
        let attaching = handle.attach(Observer {
            reads_from: ReadFrom::Now,
            attends: Some(Some(meka_base::ports::APPROVAL_TIMEOUT)),
            elicits: elicits(&capabilities),
            files: EditorFiles::attached(
                wire.clone(),
                &capabilities,
                self.serving.client_filesystem,
            ),
            shows_reasoning: true,
            // Let go a day after its last activity, as an editor need never close what it opened.
            keeps_loaded: false,
            misses_nothing: true,
            holds_no_turn: false,
        });
        let (ends, ended) = watch::channel(());
        let phase = Arc::new(Phase {
            opened: AtomicBool::new(false),
            failed: OnceLock::new(),
            ended,
        });
        let (jobs, taken) = mpsc::unbounded_channel();
        let session = Session {
            handle,
            translator: Arc::default(),
            jobs,
            wire,
            phase,
        };
        sessions.insert(id, Open {
            session: session.clone(),
            reopen: OpenOptions {
                workspace: None,
                ..reopen
            },
        });
        let reader = Reader {
            host: Arc::clone(self),
            id,
            session,
            jobs: taken,
            ends,
            relay: None,
            pending: FuturesUnordered::new(),
            waiting: HashMap::new(),
            unclaimed: HashMap::new(),
            prompted_turns: HashSet::new(),
            compaction_turns: HashSet::new(),
            compactions_ended: VecDeque::new(),
        };
        let task = tokio::spawn(reader.run(attaching, opening));
        let mut readers = meka_base::sync::lock(&self.readers);
        readers.retain(|reader| !reader.is_finished());
        readers.push(task);
    }

    /// Session `id`, which the editor has open, its command to be sent: opened and attached anew
    /// first when it was let go for idleness. None for an id the editor has not open.
    pub(super) fn session_for(
        self: &Arc<Self>,
        id: Uuid,
        connection: &ConnectionTo<Client>,
    ) -> Option<Session> {
        let mut sessions = meka_base::sync::lock(&self.sessions);
        let open = sessions.get(&id)?;
        // A session still opening is served once it has, or answers why it could not.
        if open.session.phase.opened.load(Ordering::SeqCst) {
            let handle = self.runtime.session_with(id, open.reopen.clone());
            if !handle.is_same_session_as(&open.session.handle) {
                let reopen = open.reopen.clone();
                self.attach(
                    &mut sessions,
                    id,
                    handle,
                    reopen,
                    Opening::Again,
                    connection,
                );
            }
        }
        sessions.get(&id).map(|open| open.session.clone())
    }

    /// Session `id`, when the editor has it open, as the table holds it: what a stop is sent to,
    /// which never opens a session to find nothing running. One let go has a handle that reaches no
    /// mailbox, so a stop sent to it is sent to nobody.
    pub(super) fn resident(&self, id: Uuid) -> Option<Session> {
        meka_base::sync::lock(&self.sessions)
            .get(&id)
            .map(|open| open.session.clone())
    }

    /// Whether the editor has session `id` open: opening or opened, and not let go nor refused.
    /// An entry that is neither is forgotten here, for the opening that asks.
    pub(super) fn is_open(&self, id: Uuid) -> bool {
        let mut sessions = meka_base::sync::lock(&self.sessions);
        let Some(open) = sessions.get(&id) else {
            return false;
        };
        let phase = &open.session.phase;
        let gone = phase.failed.get().is_some()
            || (phase.opened.load(Ordering::SeqCst)
                && !self
                    .runtime
                    .lookup(id)
                    .is_some_and(|(handle, _)| handle.is_same_session_as(&open.session.handle)));
        if gone {
            sessions.remove(&id);
        }
        !gone
    }

    /// Session `id` taken out of the table: the editor closes it, or it was deleted, and a request
    /// naming it from now on is answered as one for a session the editor has not open.
    pub(super) fn take(&self, id: Uuid) -> Option<Session> {
        meka_base::sync::lock(&self.sessions)
            .remove(&id)
            .map(|open| open.session)
    }

    /// Forget session `id` when the table still holds the one `phase` is of.
    fn forget(&self, id: Uuid, phase: &Arc<Phase>) {
        let mut sessions = meka_base::sync::lock(&self.sessions);
        if sessions
            .get(&id)
            .is_some_and(|open| Arc::ptr_eq(&open.session.phase, phase))
        {
            sessions.remove(&id);
        }
    }

    /// Until every reader started so far has ended: what the way out waits for once the runtime
    /// has shut down, so each answer they owe has gone out.
    pub(super) async fn readers_ended(&self) {
        let readers = std::mem::take(&mut *meka_base::sync::lock(&self.readers));
        for reader in readers {
            if let Err(error) = reader.await {
                tracing::warn!("a session's reader ended abnormally: {error}");
            }
        }
    }

    /// Send `update` for `session`, stopping every turn when the connection turns out gone.
    pub(super) fn tell(&self, session: &Session, update: SessionUpdate) {
        if session.wire.send(update) == Sent::Tripped {
            self.trip();
        }
    }

    /// The connection was found gone: the process begins leaving and every turn is stopped as the
    /// shutdown's, as nobody is left to show it to, rather than left to spend on a reply nobody
    /// reads; what each was opened on waits for whoever serves its session next. The translators of
    /// the sessions whose turn it stops are told nothing, which is no loss, since no editor is left
    /// to answer. It is not the way out: the process leaves as ever, on standard input closing or
    /// a signal.
    fn trip(&self) {
        let stopped = self.runtime.stop_for_leaving();
        tokio::spawn(async move {
            match stopped.await {
                Ok(turns) => tracing::debug!("the editor is gone; stopped {turns} turn(s)"),
                Err(error) => tracing::warn!("failed to stop the turns of a gone editor: {error}"),
            }
        });
    }

    /// The projects a session may be put on, as the options offer them.
    async fn projects(&self) -> Vec<String> {
        match self.runtime.installation().projects().await {
            Ok(projects) => projects.into_iter().map(|project| project.name).collect(),
            Err(error) => {
                tracing::warn!("failed to list projects for the config options: {error}");
                Vec::new()
            }
        }
    }

    /// The modes and the options a session with `record`'s settings is offered.
    async fn offered(
        &self,
        record: &SessionRecord,
    ) -> (SessionModeState, Vec<SessionConfigOption>) {
        let installation = self.runtime.installation();
        let levels = installation.levels();
        let projects = self.projects().await;
        (
            super::options::modes(&record.settings, &levels),
            super::options::options(
                &record.settings,
                &levels,
                &installation.profiles(),
                &projects,
            ),
        )
    }

    /// The skills the editor's palette lists and `/<name>` invokes: every installed one, whatever
    /// `[skills] enabled` says, since that switch keeps skills from the model alone, as the
    /// screen's `/skill` and a run's `--skill` reach them.
    pub(super) async fn skill_index(&self) -> Arc<meka_base::skills::SkillIndex> {
        self.runtime.skills().list().await
    }
}

impl Session {
    /// Stop the turn `turn` names, or the one running, as the editor asking: the one door for a
    /// stop of this session. The stop is sent now; the translator is marked first, or, while the
    /// reader has no snapshot yet, the mark waits for it.
    pub(super) fn stop(&self, turn: Option<Uuid>, stop: HostStop) -> Pending<Stopped> {
        let mut translator = meka_base::sync::lock(&self.translator);
        let stopped = match translator.updates.as_mut() {
            Some(updates) => host_stop(updates, &self.handle, turn, stop),
            None => {
                translator.early.push(Early::Stopped(turn, stop));
                self.handle.stop(turn)
            }
        };
        drop(translator);
        stopped
    }

    /// [`Self::stop`], its answer handed to the session's reader: a stop that found nothing to stop
    /// is told to the translator ahead of every event published after the answer, so the turn a
    /// prompt behind it starts is not taken for the one it stopped.
    pub(super) fn stop_and_settle(&self, turn: Option<Uuid>, stop: HostStop) {
        let stopped = self.stop(turn, stop);
        self.hand(Job::Stopped { stop, stopped });
    }

    /// Cancel the session's work as the editor's `session/cancel` asks: counted first, so every
    /// prompt sent ahead of it and not yet answered answers `cancelled` ([`Self::answer`]), its
    /// turn ended or not, then the turn running, or the one the prompt behind it starts, stopped.
    pub(super) fn cancel(&self) {
        meka_base::sync::lock(&self.translator).cancels += 1;
        self.stop_and_settle(None, HostStop::new());
    }

    /// Let the session go as the editor's close asks, which the protocol has cancel the session's
    /// work as `session/cancel` does, and which stops its turn as its holder going: counted as a
    /// cancel and marked on the translator first, so the prompt in flight answers `cancelled`
    /// whatever its turn ends on. The mark is never taken back: no turn starts once the release is
    /// served, so the only turn it can stand for is the one the release stops.
    pub(super) fn close(&self) -> Pending<Released> {
        let mut translator = meka_base::sync::lock(&self.translator);
        translator.cancels += 1;
        let stop = HostStop::new();
        match translator.updates.as_mut() {
            Some(updates) => updates.host_stopped(None, stop),
            None => translator.early.push(Early::Stopped(None, stop)),
        }
        drop(translator);
        self.handle.release(Undelivered::Stay)
    }

    /// `responder`'s prompt as it arrives, to be answered with its turn's end ([`Self::answer`]):
    /// behind the cancels counted so far, and ahead of any counted after.
    pub(super) fn owed(&self, responder: Responder<PromptResponse>) -> Owed {
        Owed {
            responder,
            cancels: meka_base::sync::lock(&self.translator).cancels,
        }
    }

    /// Answer `owed` with its turn's end, `answer`, which spent `usage`: `cancelled` with that
    /// spend once the editor has canceled since the prompt arrived, as the protocol answers every
    /// prompt a `session/cancel` reached before its answer did, however its turn ended. Written
    /// under the lock a cancel is counted under, so no cancel counted ahead of the answer goes
    /// unseen.
    pub(super) fn answer(
        &self,
        owed: Owed,
        answer: Result<PromptResponse, agent_client_protocol::Error>,
        usage: agent_client_protocol::v1::schema::Usage,
    ) -> Result<(), agent_client_protocol::Error> {
        let translator = meka_base::sync::lock(&self.translator);
        let answer = if translator.cancels > owed.cancels {
            Ok(super::updates::cancelled(usage))
        } else {
            answer
        };
        let answered = owed.responder.respond_with_result(answer);
        drop(translator);
        answered
    }

    /// The answer of the stop marked as `stop`: one that found nothing takes back its own mark.
    fn settle(&self, stop: HostStop, answer: meka_base::error::Result<Stopped>) {
        match answer {
            Ok(Stopped { turn: None }) | Err(MekaError::TurnMismatch { .. }) => {
                let mut translator = meka_base::sync::lock(&self.translator);
                match translator.updates.as_mut() {
                    Some(updates) => updates.nothing_stopped(stop),
                    None => translator.early.push(Early::NothingStopped(stop)),
                }
            }
            Ok(Stopped { turn: Some(_) }) => {}
            Err(error) => tracing::debug!("a stop of the editor's was not served: {error}"),
        }
    }

    /// Ask for `change`, the editor's own, answered to `responder` by the reader: the translator is
    /// told first, or the mark waits for it, and the change is sent now.
    pub(super) fn change(&self, by: AskedBy, change: SettingChange, responder: ChangeResponder) {
        {
            let mut translator = meka_base::sync::lock(&self.translator);
            match translator.updates.as_mut() {
                Some(updates) => updates.asking(&change),
                None => translator.early.push(Early::Asking(change.clone())),
            }
        }
        let answer = self.handle.set(change.clone());
        self.hand(Job::Changed {
            by,
            change,
            answer,
            responder,
        });
    }

    /// Hand `job` to the session's reader; one that has ended has a session that is gone, and the
    /// job is answered with what its command is.
    pub(super) fn hand(&self, job: Job) {
        if let Err(mpsc::error::SendError(job)) = self.jobs.send(job) {
            tokio::spawn(unheard(job));
        }
    }

    /// Until the session's reader has ended.
    pub(super) async fn ended(&self) {
        let mut ended = self.phase.ended.clone();
        while ended.changed().await.is_ok() {}
    }

    /// Refuse `images` attached to a prompt as the record the session's reader holds says: nothing
    /// is refused until the reader holds the snapshot, and the engine's admission answers then.
    pub(super) fn refuse_images(&self, images: usize) -> Result<(), MekaError> {
        meka_base::sync::lock(&self.translator)
            .updates
            .as_ref()
            .map_or(Ok(()), |updates| updates.refuse_images(images))
    }
}

/// Answer `job`, which no reader took, with what its command is answered: the refusal of a session
/// that is gone.
async fn unheard(job: Job) {
    let gone = || acp_error_for(&MekaError::SessionClosed, false);
    let answered = match job {
        Job::Prompted { admitted, owed } => {
            if let Err(error) = admitted.await {
                tracing::debug!("a prompt behind a session that is gone: {error}");
            }
            owed.responder.respond_with_error(gone())
        }
        Job::Changed {
            answer, responder, ..
        } => {
            if let Err(error) = answer.await {
                tracing::debug!("a change behind a session that is gone: {error}");
            }
            match responder {
                ChangeResponder::Mode(responder) => responder.respond_with_error(gone()),
                ChangeResponder::Option(responder) => responder.respond_with_error(gone()),
            }
        }
        Job::Compacted { compacted, owed } => {
            if let Err(error) = compacted.await {
                tracing::debug!("a compaction behind a session that is gone: {error}");
            }
            owed.responder.respond_with_error(gone())
        }
        // Nothing of a session that is gone to settle, and nobody to answer.
        Job::Stopped { stopped, .. } => {
            if let Err(error) = stopped.await {
                tracing::debug!("a stop behind a session that is gone: {error}");
            }
            Ok(())
        }
    };
    if let Err(error) = answered {
        tracing::debug!("failed to answer the editor: {error}");
    }
}

/// The kinds of elicitation an editor that advertised `capabilities` shows: none for one that shows
/// neither.
pub(super) fn elicits(capabilities: &ClientCapabilities) -> Option<ElicitationKinds> {
    capabilities
        .elicitation
        .as_ref()
        .map(|kinds| ElicitationKinds {
            form: kinds.form.is_some(),
            url: kinds.url.is_some(),
        })
        .filter(|kinds| kinds.form || kinds.url)
}

/// What a job's command answered, as the reader takes it.
enum Arrived {
    Admitted(Box<Admitted>),
    Changed(Box<Changed>),
    Compacted(Box<Compaction>),
    Stopped(HostStop, meka_base::error::Result<Stopped>),
}

/// A compaction's answer, as the reader takes it.
struct Compaction {
    answer: meka_base::error::Result<Compacted>,
    owed: Owed,
}

/// A prompt's admission, as the reader takes it.
struct Admitted {
    answer: meka_base::error::Result<TurnAdmitted>,
    owed: Owed,
}

/// A change's answer, as the reader takes it.
struct Changed {
    by: AskedBy,
    change: SettingChange,
    answer: meka_base::error::Result<SessionRecord>,
    responder: ChangeResponder,
}

type Arriving = Pin<Box<dyn Future<Output = Arrived> + Send>>;

/// A session's history up to a position, read for a replay a page at a time, so the rows of a long
/// history and the bytes of their images are never all read at once.
pub(super) struct ReplayPages {
    runtime: Runtime,
    session: Uuid,
    /// The last row to replay: one above it arrives as an event.
    through: RowPosition,
    /// The position the next page begins after; none when no page is left to read.
    after: Option<RowPosition>,
    /// The session's task rows, which a report names by id: read for the first page that has a
    /// report to say, not on every load.
    tasks: Option<Vec<meka_base::task::BackgroundTask>>,
}

/// One page of a session's history, oldest entry first, with the bytes behind its image blocks,
/// prompts' and tool results', by hash.
pub(super) struct ReplayPage {
    pub(super) entries: Vec<Recorded>,
    images: HashMap<String, Blob>,
}

impl ReplayPages {
    pub(super) fn new(runtime: &Runtime, session: Uuid, through: RowPosition) -> Self {
        Self {
            runtime: runtime.clone(),
            session,
            through,
            after: Some(RowPosition(0)),
            tasks: None,
        }
    }

    /// The next page, or none once the history has been read through. A page that cannot be read
    /// is the last asked for.
    pub(super) async fn next(&mut self) -> meka_base::error::Result<Option<ReplayPage>> {
        let Some(after) = self.after.take() else {
            return Ok(None);
        };
        let page = self.runtime.catalog().history(
            self.session,
            HistoryEdge::After(after),
            REPLAY_PAGE_ENTRIES,
        );
        let page = page.await?;
        let Some(last) = page.entries.last().map(|recorded| recorded.position) else {
            return Ok(None);
        };
        if page.more && last < self.through {
            self.after = Some(last);
        }
        let entries: Vec<Recorded> = page
            .entries
            .into_iter()
            .filter(|recorded| recorded.position <= self.through)
            .collect();
        if entries.is_empty() {
            return Ok(None);
        }
        let images = self.images_of(&entries).await;
        if self.tasks.is_none() && holds_a_report(&entries) {
            self.tasks = Some(self.read_tasks().await);
        }
        Ok(Some(ReplayPage { entries, images }))
    }

    /// What a replay draws `page` with that its rows do not hold.
    pub(super) fn stored<'a>(&'a self, page: &'a ReplayPage) -> Stored<'a> {
        Stored {
            images: &page.images,
            tasks: self.tasks.as_deref().unwrap_or_default(),
        }
    }

    /// The bytes of the images `entries` hold, by hash; one that cannot be read is replayed
    /// without them.
    async fn images_of(&self, entries: &[Recorded]) -> HashMap<String, Blob> {
        let mut images = HashMap::new();
        for hash in entries.iter().flat_map(image_hashes) {
            if images.contains_key(hash) {
                continue;
            }
            match self.runtime.catalog().blob(self.session, hash).await {
                Ok(blob) => {
                    images.insert(hash.clone(), blob);
                }
                Err(error) => tracing::warn!("failed to read an image for the replay: {error}"),
            }
        }
        images
    }

    /// The session's task rows: none when they cannot be read, and a report is replayed without
    /// them.
    async fn read_tasks(&self) -> Vec<meka_base::task::BackgroundTask> {
        let filter = TaskFilter {
            session: Some(self.session),
            status: None,
        };
        match self.runtime.tasks().list(filter).await {
            Ok(tasks) => tasks,
            Err(error) => {
                tracing::warn!("failed to read the background tasks for the replay: {error}");
                Vec::new()
            }
        }
    }
}

/// The hashes of the images `recorded` holds in its blocks and in its tool results.
fn image_hashes(recorded: &Recorded) -> Vec<&String> {
    let Row::Message { body, .. } = &recorded.row else {
        return Vec::new();
    };
    let mut hashes = Vec::new();
    for block in &body.content {
        match block {
            ContentBlock::Image {
                source: ImageSource::Blob { hash, .. },
            } => hashes.push(hash),
            ContentBlock::ToolResult { content, .. } => {
                hashes.extend(content.iter().filter_map(|part| match part {
                    ToolResultContent::Image {
                        source: ImageSource::Blob { hash, .. },
                    } => Some(hash),
                    _ => None,
                }));
            }
            _ => {}
        }
    }
    hashes
}

/// Whether one of `entries` holds a background report.
fn holds_a_report(entries: &[Recorded]) -> bool {
    entries.iter().any(|recorded| match &recorded.row {
        Row::Message { body, .. } => body
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::BackgroundReport { .. })),
        _ => false,
    })
}

/// The reader of one session the editor has open.
struct Reader {
    host: Arc<Host>,
    id: Uuid,
    session: Session,
    jobs: mpsc::UnboundedReceiver<Job>,
    /// Dropped as the reader ends.
    ends: watch::Sender<()>,
    relay: Option<Relay>,
    /// The answers of the jobs' commands, still to come.
    pending: FuturesUnordered<Arriving>,
    /// The prompts admitted whose turn has not ended, by the turn.
    waiting: HashMap<Uuid, Owed>,
    /// A prompted turn's end read ahead of its admission's answer.
    unclaimed: HashMap<Uuid, TurnAnswer>,
    /// The turns a person's prompt started, whose end a prompt is owed.
    prompted_turns: HashSet<Uuid>,
    /// The compactions between turns begun and not ended, whose end the prompt that asked for one
    /// is owed.
    compaction_turns: HashSet<Uuid>,
    /// Their ends as the translator answers them, in the order they ended, each until the
    /// compaction's own answer arrives behind it.
    compactions_ended: VecDeque<TurnAnswer>,
}

impl Reader {
    async fn run(mut self, attaching: Pending<Subscription>, opening: Opening) {
        match self.attached(attaching, opening.thread()).await {
            Ok((mut subscription, told, snapshot)) => {
                self.say_opening(opening, &snapshot).await;
                self.read(&mut subscription, told).await;
            }
            Err(error) => self.never_opened(opening, error),
        }
        self.wind_down().await;
        drop(self.ends);
    }

    /// The subscription, the relay's channel and the snapshot, once attached; the translator built
    /// from the snapshot, with the marks made meanwhile, before any event is taken.
    async fn attached(
        &mut self,
        attaching: Pending<Subscription>,
        thread: EditorThread,
    ) -> meka_base::error::Result<(
        Subscription,
        mpsc::UnboundedReceiver<Relayed>,
        Box<Snapshot>,
    )> {
        let mut subscription = attaching.await?;
        let first = subscription.next().await;
        let Some(Event::Attached(snapshot)) = first.as_ref().map(|first| &*first.event) else {
            return Err(MekaError::SessionClosed);
        };
        let snapshot = snapshot.clone();
        let updates = Updates::new(
            &snapshot,
            thread,
            self.host.client.clone(),
            self.host.serving.relay_provider_errors,
        );
        meka_base::sync::lock(&self.session.translator).ready(updates);
        self.session.phase.opened.store(true, Ordering::SeqCst);
        let (relay, told) = Relay::new(
            self.session.wire.clone(),
            self.host.client.clone(),
            self.session.handle.clone(),
            subscription.id(),
        );
        self.relay = Some(relay);
        Ok((subscription, told, snapshot))
    }

    /// The session's opening refused: said to the request that asked for it, and the session
    /// forgotten.
    fn never_opened(&mut self, opening: Opening, error: MekaError) {
        let refused = acp_error_for(&error, self.host.serving.relay_provider_errors);
        if self.session.phase.failed.set(error).is_err() {
            tracing::debug!("session {} was refused twice as it opened", self.id);
        }
        self.host.forget(self.id, &self.session.phase);
        let answered = match opening {
            Opening::New(responder) => responder.respond_with_error(refused),
            Opening::Load(responder) => responder.respond_with_error(refused),
            Opening::Resume(responder) => responder.respond_with_error(refused),
            Opening::Fork(responder) => responder.respond_with_error(refused),
            Opening::Again => Ok(()),
        };
        self.answered(answered);
    }

    /// What the opening says before the reader reads on, in this order against its response.
    /// Whatever must be read is read ahead of the response, so nothing is waited on behind it and
    /// a request the editor sends once it has the response is answered after all of it.
    async fn say_opening(&mut self, opening: Opening, snapshot: &Snapshot) {
        let gauge = self.session.handle.live().gauge;
        let seed = || {
            Updates::seed(gauge.used, gauge.window)
                .into_iter()
                .collect::<Vec<_>>()
        };
        let again = matches!(opening, Opening::Again);
        let (commands, offered) = if again {
            (None, None)
        } else {
            let index = self.host.skill_index().await;
            (
                Some(available_commands(&index)),
                Some(self.host.offered(&snapshot.session).await),
            )
        };
        let session_id = self.session.wire.session_id.clone();
        match (opening, offered) {
            (Opening::New(responder), Some((modes, options))) => {
                let answered = responder.respond(
                    NewSessionResponse::new(session_id)
                        .modes(modes)
                        .config_options(options),
                );
                self.answered(answered);
                self.send_all(commands);
                self.say(seed()).await;
                self.say_in_flight().await;
            }
            (Opening::Load(responder), Some((modes, options))) => {
                let plan = self.with(|updates| updates.plan_now().into_iter().collect());
                self.say(plan).await;
                self.say(seed()).await;
                self.replay_history(snapshot).await;
                self.say_in_flight().await;
                let title = self.with(Updates::title_now);
                self.say(title).await;
                self.send_all(commands);
                let answered = responder.respond(
                    LoadSessionResponse::new()
                        .modes(modes)
                        .config_options(options),
                );
                self.answered(answered);
            }
            (Opening::Resume(responder), Some((modes, options))) => {
                self.say_in_flight().await;
                let plan = self.with(|updates| updates.plan_now().into_iter().collect());
                self.say(plan).await;
                let title = self.with(Updates::title_now);
                self.say(title).await;
                self.send_all(commands);
                self.say(seed()).await;
                let answered = responder.respond(
                    ResumeSessionResponse::new()
                        .modes(modes)
                        .config_options(options),
                );
                self.answered(answered);
            }
            (Opening::Fork(responder), Some((modes, options))) => {
                let answered = responder.respond(
                    ForkSessionResponse::new(session_id)
                        .modes(modes)
                        .config_options(options),
                );
                self.answered(answered);
                self.say_in_flight().await;
                let title = self.with(Updates::title_now);
                self.say(title).await;
                self.send_all(commands);
                let plan = self.with(|updates| updates.plan_now().into_iter().collect());
                self.say(plan).await;
                self.say(seed()).await;
            }
            // The editor still shows the thread, and is told what the session holds live, and its
            // plan, as an opening tells it.
            (..) => {
                self.say_in_flight().await;
                let plan = self.with(|updates| updates.plan_now().into_iter().collect());
                self.say(plan).await;
            }
        }
    }

    async fn say_in_flight(&mut self) {
        let said = self.with(Updates::in_flight);
        self.say(said).await;
    }

    /// Replay the session's history up to the snapshot's position, the whole of it, each page said
    /// as it is read.
    async fn replay_history(&mut self, snapshot: &Snapshot) {
        let mut pages = ReplayPages::new(&self.host.runtime, self.id, snapshot.position);
        // Read no further once the editor is gone: nobody is left to replay to.
        while !self.session.wire.latch.is_tripped() {
            let replayed = match pages.next().await {
                Ok(Some(page)) => {
                    self.with(|updates| updates.replay(&page.entries, &pages.stored(&page)))
                }
                Ok(None) => break,
                // The read after a failed one finds no page left.
                Err(error) => {
                    tracing::warn!("failed to read the history for the replay: {error}");
                    self.with(Updates::replay_failed)
                }
            };
            self.say(replayed).await;
        }
        let closed = self.with(Updates::replay_ended);
        self.say(closed).await;
    }

    /// Read the session's events until it has closed. What a request handed over is taken ahead of
    /// the next event, and what its command answered ahead of the events published after it.
    async fn read(
        &mut self,
        subscription: &mut Subscription,
        mut told: mpsc::UnboundedReceiver<Relayed>,
    ) {
        let mut jobs_open = true;
        let mut told_open = true;
        loop {
            tokio::select! {
                biased;
                job = self.jobs.recv(), if jobs_open => match job {
                    Some(job) => self.take_job(job),
                    None => jobs_open = false,
                },
                Some(arrived) = self.pending.next(), if !self.pending.is_empty() => {
                    self.arrived(arrived, Some(subscription)).await;
                }
                relayed = told.recv(), if told_open => match relayed {
                    Some(relayed) => self.relayed(relayed),
                    None => told_open = false,
                },
                published = subscription.next() => match published {
                    Some(published) => {
                        self.taken(&published).await;
                        self.drain(subscription).await;
                    }
                    None => return,
                },
            }
        }
    }

    /// Take every event published so far, then say what waits for that.
    async fn drain(&mut self, subscription: &mut Subscription) {
        while let Some(Some(published)) = subscription.next().now_or_never() {
            self.taken(&published).await;
        }
        let said = self.with(Updates::drained);
        self.say(said).await;
    }

    async fn taken(&mut self, published: &Published) {
        let event = &*published.event;
        #[cfg(test)]
        {
            let held = match event {
                Event::Closed => meka_base::sync::lock(&self.host.held_at_closed).clone(),
                Event::Turn(meka_runtime::event::TurnEvent::Ended(_)) => {
                    meka_base::sync::lock(&self.host.held_at_ended).clone()
                }
                _ => None,
            };
            if let Some(held) = held {
                held.reached.notify_one();
                held.go.notified().await;
            }
        }
        let started = match event {
            Event::Turn(meka_runtime::event::TurnEvent::Started(opening)) => Some(opening),
            _ => None,
        };
        match started.map(|opening| (opening.source, opening.turn_id)) {
            Some((TurnSource::Client, turn)) => {
                self.prompted_turns.insert(turn);
            }
            Some((TurnSource::Compaction, turn)) => {
                self.compaction_turns.insert(turn);
            }
            _ => {}
        }
        let said = self.with(|updates| updates.take(event));
        self.say(said).await;
    }

    fn take_job(&mut self, job: Job) {
        match job {
            Job::Prompted { admitted, owed } => self.pending.push(Box::pin(async move {
                Arrived::Admitted(Box::new(Admitted {
                    answer: admitted.await,
                    owed,
                }))
            })),
            Job::Changed {
                by,
                change,
                answer,
                responder,
            } => self.pending.push(Box::pin(async move {
                Arrived::Changed(Box::new(Changed {
                    by,
                    change,
                    answer: answer.await,
                    responder,
                }))
            })),
            Job::Compacted { compacted, owed } => self.pending.push(Box::pin(async move {
                Arrived::Compacted(Box::new(Compaction {
                    answer: compacted.await,
                    owed,
                }))
            })),
            Job::Stopped { stop, stopped } => {
                self.pending.push(Box::pin(
                    async move { Arrived::Stopped(stop, stopped.await) },
                ))
            }
        }
    }

    /// Where a test has the reader take a turn's end before the admission that arrived.
    #[cfg(test)]
    async fn end_ahead_of_admission_for_test<'a>(
        &mut self,
        admitted: bool,
        mut subscription: Option<&'a mut Subscription>,
    ) -> Option<&'a mut Subscription> {
        if admitted
            && self.host.ends_ahead_of_admissions.load(Ordering::SeqCst)
            && let Some(subscription) = subscription.as_deref_mut()
        {
            while let Some(published) = subscription.next().await {
                let ended = matches!(
                    &*published.event,
                    Event::Turn(meka_runtime::event::TurnEvent::Ended(_))
                );
                self.taken(&published).await;
                if ended {
                    break;
                }
            }
        }
        subscription
    }

    /// Where a test has the reader take a turn's end before a compaction's answer that is an error,
    /// which `error` says it is.
    #[cfg(test)]
    async fn end_ahead_of_compaction_error_for_test<'a>(
        &mut self,
        error: bool,
        mut subscription: Option<&'a mut Subscription>,
    ) -> Option<&'a mut Subscription> {
        let held = meka_base::sync::lock(&self.host.ends_ahead_of_compaction_errors).clone();
        if error
            && let Some(held) = held
            && let Some(subscription) = subscription.as_deref_mut()
        {
            held.notify_one();
            while let Some(published) = subscription.next().await {
                let ended = matches!(
                    &*published.event,
                    Event::Turn(meka_runtime::event::TurnEvent::Ended(_))
                );
                self.taken(&published).await;
                if ended {
                    break;
                }
            }
        }
        subscription
    }

    /// What a job's command answered: a prompt waits for its turn's end; a change is answered
    /// once what was published ahead of its answer has been said, with what it pushes.
    async fn arrived(&mut self, arrived: Arrived, subscription: Option<&mut Subscription>) {
        #[cfg(test)]
        let subscription = self
            .end_ahead_of_admission_for_test(matches!(arrived, Arrived::Admitted(_)), subscription)
            .await;
        match arrived {
            Arrived::Admitted(admitted) => match *admitted {
                Admitted {
                    answer: Ok(TurnAdmitted { turn_id }),
                    owed,
                } => match self.unclaimed.remove(&turn_id) {
                    Some(ended) => {
                        let answered = self.session.answer(owed, ended.answer, ended.usage);
                        self.answered(answered);
                    }
                    None => {
                        self.waiting.insert(turn_id, owed);
                    }
                },
                Admitted {
                    answer: Err(error),
                    owed,
                } => {
                    let refused = super::requests::start_refused(
                        &error,
                        self.host.serving.relay_provider_errors,
                    );
                    self.answered(owed.responder.respond_with_error(refused));
                }
            },
            Arrived::Changed(changed) => {
                let Changed {
                    by,
                    change,
                    answer,
                    responder,
                } = *changed;
                if let Some(subscription) = subscription {
                    self.drain(subscription).await;
                }
                // A reader that never opened has no translator, and the editor no session to draw
                // the change on: the change's refusal is all there is to say.
                if self.session.phase.opened.load(Ordering::SeqCst) {
                    let said = self.with(|updates| updates.answered(by, &change, answer.as_ref()));
                    self.say(said).await;
                }
                let relay = self.host.serving.relay_provider_errors;
                let answered = match (responder, answer) {
                    (ChangeResponder::Mode(responder), Ok(_)) => {
                        responder.respond(SetSessionModeResponse::new())
                    }
                    (ChangeResponder::Option(responder), Ok(record)) => {
                        let (_, options) = self.host.offered(&record).await;
                        responder.respond(SetSessionConfigOptionResponse::new(options))
                    }
                    (ChangeResponder::Mode(responder), Err(error)) => responder.respond_with_error(
                        super::requests::change_refused(&change, &error, relay),
                    ),
                    (ChangeResponder::Option(responder), Err(error)) => responder
                        .respond_with_error(super::requests::change_refused(
                            &change, &error, relay,
                        )),
                };
                self.answered(answered);
            }
            Arrived::Stopped(stop, answer) => self.session.settle(stop, answer),
            // Its end was published ahead of its answer: once read, a compaction that began is
            // answered as its turn's end answers, and one refused before it began with the refusal.
            Arrived::Compacted(compaction) => {
                let Compaction { answer, owed } = *compaction;
                #[cfg(test)]
                let subscription = self
                    .end_ahead_of_compaction_error_for_test(answer.is_err(), subscription)
                    .await;
                if let Some(subscription) = subscription {
                    self.drain(subscription).await;
                }
                let relay = self.host.serving.relay_provider_errors;
                let answered = match answer {
                    // Refused while a turn or an edit runs or the session closes, before anything
                    // began, so an end waiting here is another compaction's: one that began answers
                    // with its outcome or its task's death, never these.
                    Err(
                        error @ (MekaError::TurnInFlight { .. }
                        | MekaError::EditInFlight { .. }
                        | MekaError::SessionClosed),
                    ) => owed
                        .responder
                        .respond_with_error(acp_error_for(&error, relay)),
                    answer => match (self.compactions_ended.pop_front(), answer) {
                        (Some(ended), _) => self.session.answer(owed, ended.answer, ended.usage),
                        (None, Err(error)) => owed
                            .responder
                            .respond_with_error(acp_error_for(&error, relay)),
                        (None, Ok(_)) => {
                            tracing::debug!("session {}'s compaction ended unseen", self.id);
                            let usage = nothing_spent();
                            let answer =
                                PromptResponse::new(StopReason::EndTurn).usage(usage.clone());
                            self.session.answer(owed, Ok(answer), usage)
                        }
                    },
                };
                self.answered(answered);
            }
        }
    }

    fn relayed(&mut self, relayed: Relayed) {
        match relayed {
            Relayed::Cancelled { turn } => {
                self.session.stop_and_settle(Some(turn), HostStop::new());
            }
            Relayed::Tripped => self.host.trip(),
        }
    }

    /// The session has closed, or never opened: what was asked of it is answered with what its
    /// commands answer now, and a prompt whose turn's end never came is told the session is gone.
    async fn wind_down(&mut self) {
        // Closed first: a job handed from now on fails to send, and is answered as one no reader
        // took.
        self.jobs.close();
        while let Some(job) = self.jobs.recv().await {
            self.take_job(job);
        }
        while let Some(arrived) = self.pending.next().await {
            self.arrived(arrived, None).await;
        }
        for (_, owed) in std::mem::take(&mut self.waiting) {
            let answered = owed
                .responder
                .respond_with_error(acp_error_for(&MekaError::SessionClosed, false));
            self.answered(answered);
        }
    }

    /// Do what the translator said, in order.
    async fn say(&mut self, said: Vec<Said>) {
        for one in said {
            match one {
                Said::Update(update) => self.host.tell(&self.session, *update),
                Said::Options(settings) => {
                    let installation = self.host.runtime.installation();
                    let projects = self.host.projects().await;
                    let update = super::options::options_update(
                        &settings,
                        &installation.levels(),
                        &installation.profiles(),
                        &projects,
                    );
                    self.host.tell(&self.session, update);
                }
                Said::Ask(ask) => {
                    if let Some(relay) = self.relay.as_mut() {
                        relay.ask(*ask);
                    }
                }
                Said::Closed { prompt, expired } => {
                    if let Some(relay) = self.relay.as_mut() {
                        relay.closed(prompt, expired);
                    }
                }
                Said::Ended(answer) => {
                    #[cfg(test)]
                    {
                        let held = meka_base::sync::lock(&self.host.held_at_answering).clone();
                        if let Some(held) = held {
                            held.reached.notify_one();
                            held.go.notified().await;
                        }
                    }
                    self.ended(*answer);
                }
            }
        }
    }

    fn send_all(&self, updates: Option<SessionUpdate>) {
        if let Some(update) = updates {
            self.host.tell(&self.session, update);
        }
    }

    /// A turn ended: the prompt that started it is answered, now or once its admission is.
    fn ended(&mut self, ended: TurnAnswer) {
        let turn = ended.turn;
        let prompted = self.prompted_turns.remove(&turn);
        match self.waiting.remove(&turn) {
            Some(owed) => {
                let answered = self.session.answer(owed, ended.answer, ended.usage);
                self.answered(answered);
            }
            None if prompted => {
                self.unclaimed.insert(turn, ended);
            }
            // A compaction's: its prompt is answered with it once the compaction's own answer,
            // which follows its end, arrives.
            None if self.compaction_turns.remove(&turn) => self.compactions_ended.push_back(ended),
            // Out of band: its end was said in a notice.
            None => {}
        }
    }

    /// A response that could not go out: the connection is gone.
    fn answered(&self, answered: Result<(), agent_client_protocol::Error>) {
        if let Err(error) = answered {
            tracing::debug!("failed to answer the editor: {error}");
            if self.session.wire.lost() == Sent::Tripped {
                self.host.trip();
            }
        }
    }

    /// `doing` with the translator, which the reader built from the snapshot before anything else.
    fn with<T: Default>(&self, doing: impl FnOnce(&mut Updates) -> T) -> T {
        self.with_updates(doing).unwrap_or_default()
    }

    fn with_updates<T>(&self, doing: impl FnOnce(&mut Updates) -> T) -> Option<T> {
        let mut translator = meka_base::sync::lock(&self.session.translator);
        let done = translator.updates.as_mut().map(doing);
        drop(translator);
        if done.is_none() {
            tracing::error!(
                "session {}'s reader has no translator to draw with",
                self.id
            );
        }
        done
    }
}

/// A turn's end with nothing to say, for the answer of a local command, which spends nothing.
pub(super) fn nothing_spent() -> agent_client_protocol::v1::schema::Usage {
    super::prompt::usage_of(&meka_base::turn::TurnUsage::default())
}

/// The internal error of a session's row that has no id where one is written.
pub(super) fn no_id() -> agent_client_protocol::Error {
    internal_error("the session was opened with no id")
}

/// What the way out waits for: the runtime's shutdown, run once, on a task of its own, so a way out
/// that is itself cut short leaves it running for the next to wait on.
pub(super) struct Leaving {
    runtime: Runtime,
    started: AtomicBool,
    left: watch::Sender<bool>,
}

impl Leaving {
    pub(super) fn new(runtime: Runtime) -> Arc<Self> {
        Arc::new(Self {
            runtime,
            started: AtomicBool::new(false),
            left: watch::Sender::new(false),
        })
    }

    /// Shut the runtime down, or wait for the shutdown begun already, to its end.
    pub(super) async fn leave(self: &Arc<Self>) {
        if !self.started.swap(true, Ordering::SeqCst) {
            let leaving = Arc::clone(self);
            tokio::spawn(async move {
                let report = leaving.runtime.clone().shutdown().await;
                if !report.released.is_empty() {
                    tracing::info!(
                        "released {count} session(s) the client did not close",
                        count = report.released.len()
                    );
                }
                leaving.left.send_replace(true);
            });
        }
        let mut left = self.left.subscribe();
        if left.wait_for(|left| *left).await.is_err() {
            tracing::debug!("the shutdown's end was not told");
        }
    }
}

#[cfg(test)]
mod tests;
