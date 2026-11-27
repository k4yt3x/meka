//! The browser logins through the runtime (`Runtime::logins`): an account's or an MCP server's,
//! each run on a task the process holds with the host's own `oauth::LoginPrompt` as the person's
//! side, and its credential committed through the queue of the installation's edits.
//!
//! One login waits per subject: a login begun on a subject ends the one waiting there, and starts
//! its flow once every task still ending on the subject has ended, since an account's flow holds
//! the port it binds until its task ends; a server's probe may hold its port past its task, to its
//! connector's own bound. A login ends when it commits or fails, when its lifetime passes, when its
//! address is not out within a minute, when another replaces it, when a write leaves the file
//! without its subject, and at shutdown, each its own [`LoginEnd`]; once its commit has begun, only
//! the commit's answer ends it. Nothing of a login is on the process stream but the `Applied` its
//! commit tells.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use chrono::{DateTime, Utc};
use meka_base::{
    config::{Backend, McpOverlay, McpServerConfig},
    error::{MekaError, Result},
    oauth::{Completion, LoginPrompt},
    paths::Directories,
};
use meka_store::{AuthCredential, McpCredentialKind, TokenStore};
use tokio::{task::JoinHandle, time::Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    apply::{Applied, Edited, require_account, require_server},
    assembly::InstallationFailure,
    handle::{Answer, Pending, answer_later, reply},
    process::{Runtime, WeakRuntime},
};
use crate::installation::{
    account::{self, CredentialKind, LoginTerms},
    mcp::{self, McpGrant},
};

/// How long an account's login waits for the person: the life of its id, and of the loopback
/// listener a `chatgpt-subscription` login holds.
const ACCOUNT_LOGIN_LIFETIME: Duration = Duration::from_secs(600);

/// How long an MCP server's login waits: its flow's callback wait follows the discovery, and the
/// connect holds both.
const SERVER_LOGIN_LIFETIME: Duration =
    meka_mcp::auth::OAUTH_CALLBACK_TIMEOUT.saturating_add(mcp::PROBE_CONNECT_TIMEOUT);

/// How long a login may take to put its address and what completes it out: an account's are out
/// at once, an MCP server's follow the discovery and the metadata fetch at the server.
const ADDRESS_WAIT: Duration = Duration::from_secs(60);

/// How long a login's flow, once the login has ended, may take to end on its own before it is
/// dropped where it stands: enough for a flow at an await to see the end. An MCP server's flow
/// dropped here leaves its connector and the listener it bound to the connector's own bound.
const END_GRACE: Duration = Duration::from_secs(2);

// What a login is.

/// What a login is for: an account's credential, or an MCP server's grant. One name may be both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoginSubject {
    Account(String),
    Server(String),
}

impl LoginSubject {
    fn noun(&self) -> &'static str {
        match self {
            Self::Account(_) => "account",
            Self::Server(_) => "MCP server",
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Account(name) | Self::Server(name) => name,
        }
    }
}

/// A login, as [`Logins::begin`] named it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct LoginId(pub(crate) Uuid);

impl std::fmt::Display for LoginId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Where a login stands.
#[derive(Debug, Clone)]
pub(crate) enum LoginState {
    /// Waiting for the person, or, once `committing`, for its commit's answer.
    Waiting {
        subject: LoginSubject,
        expires_at: DateTime<Utc>,
        committing: bool,
    },
    Ended(LoginEnd),
}

/// How a login ended.
#[derive(Debug, Clone)]
pub(crate) enum LoginEnd {
    /// Its credential is stored and the file served.
    Committed(Box<Applied>),
    /// Its flow failed, or its commit was refused, or written and not served, or its task ended
    /// before the login did.
    Failed(MekaError),
    /// Its lifetime passed before its commit began.
    Lapsed,
    /// Its address and what completes it were not out within a minute.
    NoAddress,
    /// Another login began on its subject.
    Replaced,
    /// A write left the file without its subject.
    SubjectRemoved,
    /// The process shut down, or was leaving before its commit could start.
    ShutDown,
}

/// What a login's flow obtained, which its commit stores: made by this module alone.
pub(super) enum LoginCommit {
    Account {
        name: String,
        /// What the account stated as the login began, which the commit holds it to.
        began: LoginTerms,
        credential: AuthCredential,
    },
    Server {
        name: String,
        grant: Box<McpGrant>,
    },
}

/// A flow a test runs in place of the installation's, handed the login's subject and the prompt.
#[cfg(test)]
pub(super) type ScriptedFlow = Arc<
    dyn Fn(
            LoginSubject,
            Arc<dyn LoginPrompt>,
        ) -> futures::future::BoxFuture<'static, Result<LoginCommit>>
        + Send
        + Sync,
>;

// The table.

/// Every login of the process: the ones waiting or committing, and the ones that ended within
/// their lifetime, which their status still reads or whose task is still ending.
#[derive(Default)]
pub(super) struct LoginTable {
    held: Mutex<Held>,
    #[cfg(test)]
    scripted: Mutex<Option<ScriptedFlow>>,
}

#[derive(Default)]
struct Held {
    logins: HashMap<LoginId, Login>,
    /// Closed by the shutdown: no login begins after.
    closed: bool,
}

struct Login {
    subject: LoginSubject,
    expires_at: DateTime<Utc>,
    /// When its lifetime passes, by the clock its task waits on.
    lapses: Instant,
    phase: Phase,
    /// The answer `begin` waits on: its id once the address and what completes it are out, or
    /// once it has ended.
    begun: Option<Answer<LoginId>>,
    /// Who asked for its end and waits.
    waiters: Vec<Answer<LoginEnd>>,
    /// Told as the login ends: its flow sees it at its next paste read.
    ending: CancellationToken,
    /// Told once its task has ended, and with it the flow: an account's with the port it held.
    finished: CancellationToken,
    task: Option<JoinHandle<()>>,
}

enum Phase {
    Waiting,
    Committing,
    Ended(LoginEnd),
}

impl Login {
    fn is_waiting(&self) -> bool {
        matches!(self.phase, Phase::Waiting)
    }

    /// End the login with `end`, unless it has ended already: `begin` and every caller of `ended`
    /// are answered, and the flow is told.
    fn end(&mut self, login: LoginId, end: LoginEnd) {
        if matches!(self.phase, Phase::Ended(_)) {
            return;
        }
        if let Some(begun) = self.begun.take() {
            reply(begun, Ok(login));
        }
        for waiter in self.waiters.drain(..) {
            reply(waiter, Ok(end.clone()));
        }
        self.ending.cancel();
        self.phase = Phase::Ended(end);
    }
}

impl Held {
    /// Let go of each login that has ended, whose lifetime has passed and whose task has ended.
    fn sweep(&mut self) {
        let now = Instant::now();
        self.logins.retain(|_, login| {
            !matches!(login.phase, Phase::Ended(_))
                || login.lapses > now
                || !login.finished.is_cancelled()
        });
    }
}

impl LoginTable {
    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        meka_base::sync::lock(&self.held)
    }

    /// End `login` with `end` if it still waits for the person.
    fn end_waiting(&self, login: LoginId, end: LoginEnd) {
        if let Some(entry) = self.held().logins.get_mut(&login)
            && entry.is_waiting()
        {
            entry.end(login, end);
        }
    }

    /// End `login` with `end`, waiting or committing.
    fn end_open(&self, login: LoginId, end: LoginEnd) {
        if let Some(entry) = self.held().logins.get_mut(&login) {
            entry.end(login, end);
        }
    }

    /// Begin `login`'s commit with what `queue` queues, if the login still waits: decided under
    /// the lock, so nothing ends a login whose commit is queued but the commit's answer.
    fn commit(
        &self,
        login: LoginId,
        queue: impl FnOnce() -> Pending<Applied>,
    ) -> Option<Pending<Applied>> {
        let mut held = self.held();
        let entry = held
            .logins
            .get_mut(&login)
            .filter(|entry| entry.is_waiting())?;
        entry.phase = Phase::Committing;
        let committed = queue();
        drop(held);
        Some(committed)
    }

    /// `login`'s address and what completes it are out: `begin` is answered.
    fn address_out(&self, login: LoginId) {
        if let Some(begun) = self
            .held()
            .logins
            .get_mut(&login)
            .and_then(|entry| entry.begun.take())
        {
            reply(begun, Ok(login));
        }
    }

    /// Abort every login's task where it stands, as the last runtime is dropped without a
    /// shutdown.
    pub(super) fn abort_every_task(&self) {
        let tasks: Vec<JoinHandle<()>> = self
            .held()
            .logins
            .values_mut()
            .filter_map(|login| login.task.take())
            .collect();
        for task in tasks {
            task.abort();
        }
    }
}

// The door.

impl Runtime {
    /// The browser logins.
    pub(crate) fn logins(&self) -> Logins {
        Logins {
            runtime: self.clone(),
        }
    }
}

/// The door for the browser logins: an account's or an MCP server's, each with the host's own
/// prompt as the person's side of it. A host asks it where a login stands; nothing of a login is
/// on the process stream but the `Applied` its commit tells.
pub(crate) struct Logins {
    runtime: Runtime,
}

impl Logins {
    /// Begin a login on `subject`, `prompt` the person's side of it, against the file as written:
    /// answered with its id once its address and what completes it are both out, or once it has
    /// ended, which [`Self::status`] and [`Self::ended`] then say. Refused as
    /// [`MekaError::Leaving`] once leaving has begun, as the file's own refusal when it cannot be
    /// served, as not found for a subject the file lacks, and as
    /// [`MekaError::AccountCredentialKind`] for an account that takes a key. A login waiting on
    /// the subject ends [`LoginEnd::Replaced`]. One still beginning as leaving begins is answered
    /// with its id all the same, ended [`LoginEnd::ShutDown`].
    pub(crate) fn begin(
        &self,
        subject: LoginSubject,
        prompt: Arc<dyn LoginPrompt>,
    ) -> Pending<LoginId> {
        let (answer, pending) = answer_later();
        if self.runtime.is_leaving() {
            reply(answer, Err(MekaError::Leaving));
            return pending;
        }
        match self.runtime.login_flow(&subject) {
            Ok(flow) => self.runtime.start_login(subject, flow, prompt, answer),
            Err(error) => reply(answer, Err(error)),
        }
        pending
    }

    /// Where `login` stands; `None` for one never begun here, or ended with its lifetime passed.
    pub(crate) fn status(&self, login: LoginId) -> Option<LoginState> {
        let mut held = self.runtime.login_table().held();
        held.sweep();
        let state = held.logins.get(&login).map(|entry| match &entry.phase {
            Phase::Ended(end) => LoginState::Ended(end.clone()),
            phase => LoginState::Waiting {
                subject: entry.subject.clone(),
                expires_at: entry.expires_at,
                committing: matches!(phase, Phase::Committing),
            },
        });
        drop(held);
        state
    }

    /// How `login` ended, once it has: at once for one that has. Refused as
    /// [`MekaError::LoginNotFound`] for one never begun here, or ended with its lifetime passed.
    pub(crate) fn ended(&self, login: LoginId) -> Pending<LoginEnd> {
        let (answer, pending) = answer_later();
        let mut held = self.runtime.login_table().held();
        match held.logins.get_mut(&login) {
            None => reply(answer, Err(MekaError::LoginNotFound { login: login.0 })),
            Some(entry) => match &entry.phase {
                Phase::Ended(end) => reply(answer, Ok(end.clone())),
                Phase::Waiting | Phase::Committing => entry.waiters.push(answer),
            },
        }
        pending
    }
}

/// What a login runs, read off the file as written as it began.
enum Flow {
    Account {
        name: String,
        backend: Backend,
        began: LoginTerms,
        client_id: Option<String>,
        oauth_token_url: Option<String>,
    },
    Server {
        name: String,
        servers: Vec<McpServerConfig>,
        overlay: McpOverlay,
        token_store: TokenStore,
        directories: Directories,
    },
    #[cfg(test)]
    Scripted {
        subject: LoginSubject,
        script: ScriptedFlow,
    },
}

impl Flow {
    /// Run the flow to what its commit stores, `prompt` the person's side of it.
    async fn obtain(self, prompt: Arc<Watched>) -> Result<LoginCommit> {
        match self {
            Self::Account {
                name,
                backend,
                began,
                client_id,
                oauth_token_url,
            } => {
                let credential = account::browser_login(
                    backend,
                    client_id.as_deref(),
                    oauth_token_url.as_deref(),
                    ACCOUNT_LOGIN_LIFETIME,
                    prompt.as_ref(),
                )
                .await
                .map_err(|error| account_failure(&name, &error))?;
                Ok(LoginCommit::Account {
                    name,
                    began,
                    credential,
                })
            }
            Self::Server {
                name,
                servers,
                overlay,
                token_store,
                directories,
            } => {
                let grant = mcp::obtain_login(
                    &servers,
                    &overlay,
                    &token_store,
                    &name,
                    prompt,
                    &directories,
                )
                .await
                // The failure is the login's end, handed whole to who asked, who says it: a
                // warning here is a second telling on a screen that draws warnings as rows.
                .inspect_err(|error| {
                    tracing::debug!("the login for MCP server '{name}' failed: {error}");
                })?;
                Ok(LoginCommit::Server {
                    name,
                    grant: Box::new(grant),
                })
            }
            #[cfg(test)]
            Self::Scripted { subject, script } => script(subject, prompt).await,
        }
    }
}

/// An account flow's failure as the error it ends the login with, logged once as HTTP logs it: a
/// rejection in the authorization server's own words, an exchange with no answer Meka can read
/// as the endpoint's, every other as Meka's own sentence about what the person did.
fn account_failure(account: &str, error: &anyhow::Error) -> MekaError {
    if error.downcast_ref::<account::ExchangeRejected>().is_some() {
        tracing::warn!("the browser login for '{account}' failed: {error}");
        MekaError::AccountLoginRejected {
            account: account.to_string(),
            message: error.to_string(),
        }
    } else if error.downcast_ref::<account::ExchangeFailed>().is_some() {
        tracing::warn!("the token exchange for '{account}' failed: {error}");
        MekaError::AccountLoginUnanswered {
            account: account.to_string(),
        }
    } else {
        tracing::warn!("the browser login for '{account}' ended: {error}");
        crate::installation::refusal(error.to_string())
    }
}

impl Runtime {
    /// The flow a login on `subject` runs, against the file as written, or the refusal its begin
    /// is answered with.
    fn login_flow(&self, subject: &LoginSubject) -> Result<Flow> {
        let (installation, _) = self.installation_edits();
        let file = installation
            .installation_as_written()
            .map_err(|unservable| {
                self.installation_refusal(InstallationFailure::Unservable(unservable))
            })?;
        let assembly = self.assembly();
        let flow = match subject {
            LoginSubject::Account(name) => {
                let configured = require_account(&file, name)?;
                let backend = account::validate_backend(&configured.backend)?;
                if matches!(account::credential_kind(backend), CredentialKind::ApiKey) {
                    return Err(MekaError::AccountCredentialKind {
                        account: name.clone(),
                        backend: backend.name().to_string(),
                        key_given: false,
                    });
                }
                Flow::Account {
                    name: name.clone(),
                    backend,
                    began: LoginTerms::of(configured),
                    client_id: configured.client_id.clone(),
                    oauth_token_url: configured.oauth_token_url.clone(),
                }
            }
            LoginSubject::Server(name) => {
                require_server(&file, name)?;
                Flow::Server {
                    name: name.clone(),
                    servers: file.mcp_servers(),
                    overlay: assembly.config.mcp_overlay.clone(),
                    token_store: assembly.store.token_store(),
                    directories: assembly.config.directories.clone(),
                }
            }
        };
        #[cfg(test)]
        if let Some(script) = meka_base::sync::lock(&self.login_table().scripted).clone() {
            return Ok(Flow::Scripted {
                subject: subject.clone(),
                script,
            });
        }
        Ok(flow)
    }

    /// Hold the login on `subject` in the table and start its task, ending the one waiting on the
    /// subject; `begin` is answered through `answer`.
    fn start_login(
        &self,
        subject: LoginSubject,
        flow: Flow,
        prompt: Arc<dyn LoginPrompt>,
        answer: Answer<LoginId>,
    ) {
        let table = Arc::clone(self.login_table());
        let mut held = table.held();
        if held.closed {
            drop(held);
            reply(answer, Err(MekaError::Leaving));
            return;
        }
        held.sweep();
        let login = LoginId(Uuid::new_v4());
        let mut earlier = Vec::new();
        for (other, entry) in held
            .logins
            .iter_mut()
            .filter(|(_, entry)| entry.subject == subject)
        {
            if entry.is_waiting() {
                entry.end(*other, LoginEnd::Replaced);
            }
            // One committing has let its listener go; one still ending may hold the port.
            if !matches!(entry.phase, Phase::Committing) && !entry.finished.is_cancelled() {
                earlier.push(entry.finished.clone());
            }
        }
        let lifetime = match subject {
            LoginSubject::Account(_) => ACCOUNT_LOGIN_LIFETIME,
            LoginSubject::Server(_) => SERVER_LOGIN_LIFETIME,
        };
        let lapses = Instant::now() + lifetime;
        let ending = CancellationToken::new();
        let watched = Arc::new(Watched {
            host: prompt,
            table: Arc::clone(&table),
            login,
            authorized: AtomicBool::new(false),
            completes: AtomicBool::new(false),
            out: CancellationToken::new(),
            ending: ending.clone(),
        });
        tracing::info!(
            "began a login for {noun} '{name}'",
            noun = subject.noun(),
            name = subject.name()
        );
        let task = tokio::spawn(run_login(
            self.downgrade(),
            Arc::clone(&table),
            (login, subject.clone()),
            flow,
            watched,
            earlier,
            lapses,
        ));
        held.logins.insert(login, Login {
            subject,
            expires_at: self.assembly().store.clock().now()
                + chrono::Duration::from_std(lifetime).unwrap_or_default(),
            lapses,
            phase: Phase::Waiting,
            begun: Some(answer),
            waiters: Vec::new(),
            ending,
            finished: CancellationToken::new(),
            task: Some(task),
        });
    }

    /// Store what a login obtained through the file's one sequence, held to what the login began
    /// against: run by the edits' task, as an edit is.
    pub(super) async fn run_commit(&self, commit: LoginCommit) -> Result<Applied> {
        let token_store = self.assembly().store.token_store();
        let directories = self.assembly().config.directories.clone();
        let (applied, _) = match commit {
            LoginCommit::Account {
                name,
                began,
                credential,
            } => {
                let edit = Edited::AccountCredentialStored { name: name.clone() };
                self.through_the_file(edit, async |file| {
                    account::commit_login(file, &name, &began, &credential, &token_store).await
                })
                .await?
            }
            LoginCommit::Server { name, grant } => {
                let edit = Edited::ServerSecretStored {
                    name,
                    kind: McpCredentialKind::OAuth,
                };
                self.through_the_file(edit, async |file| {
                    mcp::commit_login(file, *grant, &token_store, &directories).await
                })
                .await?
            }
        };
        Ok(applied)
    }

    /// End every login waiting on an account or an MCP server the file no longer names: what
    /// follows a write, served or not. Read off the file as it now stands, one that does not parse
    /// ending nothing. Each login's task ends on its own; nothing here waits for it.
    pub(super) fn end_logins_whose_subject_is_gone(&self) {
        let table = self.login_table();
        if !table.held().logins.values().any(Login::is_waiting) {
            return;
        }
        let Ok(file) =
            meka_base::config::load_config_file_or_err(&self.assembly().config.directories)
        else {
            return;
        };
        let servers = file.mcp_servers();
        for (login, entry) in &mut table.held().logins {
            let named = match &entry.subject {
                LoginSubject::Account(name) => file.accounts.contains_key(name),
                LoginSubject::Server(name) => servers.iter().any(|server| server.name == *name),
            };
            if !named && entry.is_waiting() {
                entry.end(*login, LoginEnd::SubjectRemoved);
            }
        }
    }

    /// As the process begins leaving: no login begins from here, and each one waiting ends as
    /// shut down; one whose commit has begun is left to its commit.
    pub(super) fn end_waiting_logins(&self) {
        let mut held = self.login_table().held();
        held.closed = true;
        for (login, entry) in &mut held.logins {
            if entry.is_waiting() {
                entry.end(*login, LoginEnd::ShutDown);
            }
        }
    }

    /// At shutdown, ahead of the edits' drain: no login begins from here, each waiting one ends,
    /// and every task not waiting on a commit is waited out, each within the grace its end gives
    /// it. A commit queued is the drain's to answer.
    pub(super) async fn end_logins_at_shutdown(&self) {
        self.end_waiting_logins();
        let ending: Vec<CancellationToken> = self
            .login_table()
            .held()
            .logins
            .values()
            .filter(|entry| !matches!(entry.phase, Phase::Committing))
            .map(|entry| entry.finished.clone())
            .collect();
        for finished in ending {
            finished.cancelled().await;
        }
    }

    /// After the drain, which has answered every commit: the tasks of the logins that waited on
    /// one, waited out.
    pub(super) async fn wait_out_logins(&self) {
        let tasks: Vec<CancellationToken> = self
            .login_table()
            .held()
            .logins
            .values()
            .map(|entry| entry.finished.clone())
            .collect();
        for finished in tasks {
            finished.cancelled().await;
        }
    }

    /// Run a login's flow with `script` in place of the installation's.
    #[cfg(test)]
    pub(super) fn script_logins_for_test(&self, script: ScriptedFlow) {
        *meka_base::sync::lock(&self.login_table().scripted) = Some(script);
    }
}

/// A login's task: the tasks still ending on its subject waited out, its flow run against the
/// login's end, its lifetime and the wait for its address, then its commit queued and its answer
/// awaited.
async fn run_login(
    runtime: WeakRuntime,
    table: Arc<LoginTable>,
    (login, subject): (LoginId, LoginSubject),
    flow: Flow,
    prompt: Arc<Watched>,
    earlier: Vec<CancellationToken>,
    lapses: Instant,
) {
    let _finished = Finished {
        table: Arc::clone(&table),
        login,
    };
    let ending = prompt.ending.clone();
    for task in earlier {
        tokio::select! {
            () = task.cancelled() => {}
            () = ending.cancelled() => return,
        }
    }
    let address_by = Instant::now() + ADDRESS_WAIT;
    let out = prompt.out.clone();
    let mut obtaining = std::pin::pin!(flow.obtain(prompt));
    // What the flow obtained first: a login ended as its flow returns has what it returned
    // refused by its commit's check, never committed.
    let obtained = tokio::select! {
        biased;
        obtained = &mut obtaining => Some(obtained),
        () = ending.cancelled() => None,
        () = tokio::time::sleep_until(lapses) => {
            table.end_waiting(login, LoginEnd::Lapsed);
            None
        }
        () = no_address_by(&out, address_by) => {
            table.end_waiting(login, LoginEnd::NoAddress);
            None
        }
    };
    let Some(obtained) = obtained else {
        // Told at its next paste read, the flow ends on its own; one that does not is dropped
        // where it stands. An account's flow lets go of its listener with it; a server's lets go
        // of its own handle alone, its connector's task and the callback listener it bound living
        // on to the connector's own bound.
        if tokio::time::timeout(END_GRACE, obtaining).await.is_err() {
            tracing::debug!("the flow of login {login} did not end within its grace; dropped");
        }
        return;
    };
    let commit = match obtained {
        Ok(commit) => commit,
        Err(error) => {
            table.end_open(login, LoginEnd::Failed(error));
            return;
        }
    };
    let Some(runtime) = runtime.upgrade() else {
        return;
    };
    let Some(committed) = table.commit(login, || runtime.commit_login(commit)) else {
        return;
    };
    drop(runtime);
    let end = match committed.await {
        Ok(applied) => {
            tracing::info!(
                "logged in {noun} '{name}' through the browser",
                noun = subject.noun(),
                name = subject.name()
            );
            LoginEnd::Committed(Box::new(applied))
        }
        Err(MekaError::Leaving) => LoginEnd::ShutDown,
        Err(error) => LoginEnd::Failed(error),
    };
    table.end_open(login, end);
}

/// Ready at `deadline` unless the address is out by then; pending otherwise.
async fn no_address_by(out: &CancellationToken, deadline: Instant) {
    if tokio::time::timeout_at(deadline, out.cancelled())
        .await
        .is_ok()
    {
        std::future::pending::<()>().await;
    }
}

/// Told as a login's task ends, however it ends, its flow dropped where it stood or the task
/// unwound by a panic included: a login still open then ends as one whose task ended first.
struct Finished {
    table: Arc<LoginTable>,
    login: LoginId,
}

impl Drop for Finished {
    fn drop(&mut self) {
        let mut held = self.table.held();
        if let Some(entry) = held.logins.get_mut(&self.login) {
            entry.end(
                self.login,
                LoginEnd::Failed(MekaError::Internal(
                    "the login's task ended before the login did".to_string(),
                )),
            );
            entry.finished.cancel();
        }
    }
}

/// The host's side of a login as the runtime hands it to the flow: what the host shows and reads,
/// passed through until the login has ended, and nothing after; the address noted as out, never
/// kept; a paste read cut short by the login's end.
struct Watched {
    host: Arc<dyn LoginPrompt>,
    table: Arc<LoginTable>,
    login: LoginId,
    authorized: AtomicBool,
    completes: AtomicBool,
    /// Told once the address and what completes the login are both out.
    out: CancellationToken,
    /// Told as the login ends.
    ending: CancellationToken,
}

impl Watched {
    fn note_out(&self) {
        if self.authorized.load(Ordering::SeqCst)
            && self.completes.load(Ordering::SeqCst)
            && !self.out.is_cancelled()
        {
            self.out.cancel();
            self.table.address_out(self.login);
        }
    }
}

#[async_trait::async_trait]
impl LoginPrompt for Watched {
    fn authorize_at(&self, url: &str) {
        if self.ending.is_cancelled() {
            return;
        }
        self.host.authorize_at(url);
        self.authorized.store(true, Ordering::SeqCst);
        self.note_out();
    }

    fn awaiting(&self, completion: Completion) {
        if self.ending.is_cancelled() {
            return;
        }
        self.host.awaiting(completion);
        self.completes.store(true, Ordering::SeqCst);
        self.note_out();
    }

    fn accepts_paste(&self) -> bool {
        self.host.accepts_paste()
    }

    async fn read_pasted_line(&self) -> std::result::Result<Option<String>, String> {
        // The end first: a line the host holds is not spent by a flow whose login has ended.
        tokio::select! {
            biased;
            () = self.ending.cancelled() => Err("the login has ended".to_string()),
            read = self.host.read_pasted_line() => read,
        }
    }

    fn paste_refused(&self, reason: &str) {
        if self.ending.is_cancelled() {
            return;
        }
        self.host.paste_refused(reason);
    }
}

#[cfg(test)]
mod tests;
