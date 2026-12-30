//! The browser logins through the runtime: runtimes over an installation in a temporary directory,
//! each login's flow scripted (the one that runs the account flow itself excepted, against a token
//! endpoint on loopback), a host's side that shows the address and hands in what is pasted. Every
//! test paces itself on an answer or on a point in the code under test: the paste read the login's
//! end cuts short, the queue held at a server's state, a port a flow holds.

use std::{collections::VecDeque, net::SocketAddr, sync::atomic::AtomicUsize};

use futures::FutureExt;
use meka_base::{
    config::{AccountConfig, CliOverrides, ConfigFile, ResolvedConfig},
    oauth::Paste,
};
use meka_store::McpCredential;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
};

use super::*;
use crate::{
    apply::InstallationEdit,
    assembly::{HostServing, Unservable},
    event::ReadFrom,
    process::tests::{Install, Scripts, within},
};

// Fixtures.

/// An account a Claude subscription bills, which nothing names, and an MCP server entry that is
/// never connected.
const LOGINS: &str = "\n[accounts.spare]\nbackend = \"claude-subscription\"\n\n[accounts.other]\n\
                      backend = \"claude-subscription\"\n\n[[mcp.servers]]\nname = \"docs\"\n\
                      transport = \"http\"\nurl = \"https://example.invalid/mcp\"\ndisabled = true\n";

/// The account `spare` alone.
const SPARE: &str = "\n[accounts.spare]\nbackend = \"claude-subscription\"\n";

fn spare() -> LoginSubject {
    LoginSubject::Account("spare".to_string())
}

fn docs() -> LoginSubject {
    LoginSubject::Server("docs".to_string())
}

/// `future`, which must end within thirty seconds of the real clock: the bound of the test that
/// runs unpaused on a loopback server.
async fn soon<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), future)
        .await
        .expect("it ends in seconds")
}

/// Whether `future` still waits once nothing else can run: under a paused clock the bound is
/// reached only then.
async fn still_waits(future: &mut (impl Future + Unpin)) -> bool {
    tokio::time::timeout(Duration::from_secs(1), future)
        .await
        .is_err()
}

fn file_of(install: &Install) -> String {
    std::fs::read_to_string(install.config_file()).expect("config.toml")
}

/// A host's side of a login: what it was told, the address first, and the lines a person pastes.
#[derive(Default)]
struct Desk {
    told: Mutex<Vec<String>>,
    pasted: Mutex<VecDeque<String>>,
    pasting: Notify,
}

impl Desk {
    fn paste(&self, line: &str) {
        meka_base::sync::lock(&self.pasted).push_back(line.to_string());
        self.pasting.notify_one();
    }

    /// The address it was shown last.
    fn shown(&self) -> String {
        meka_base::sync::lock(&self.told)
            .iter()
            .rev()
            .find_map(|told| told.strip_prefix("address "))
            .expect("an address was shown")
            .to_string()
    }

    fn told(&self) -> Vec<String> {
        meka_base::sync::lock(&self.told).clone()
    }

    /// How many pasted lines are still to be read.
    fn held(&self) -> usize {
        meka_base::sync::lock(&self.pasted).len()
    }
}

#[async_trait::async_trait]
impl LoginPrompt for Desk {
    fn authorize_at(&self, url: &str) {
        meka_base::sync::lock(&self.told).push(format!("address {url}"));
    }

    fn awaiting(&self, _completion: Completion) {
        meka_base::sync::lock(&self.told).push("awaiting".to_string());
    }

    fn accepts_paste(&self) -> bool {
        true
    }

    async fn read_pasted_line(&self) -> std::result::Result<Option<String>, String> {
        loop {
            if let Some(line) = meka_base::sync::lock(&self.pasted).pop_front() {
                return Ok(Some(line));
            }
            self.pasting.notified().await;
        }
    }

    fn paste_refused(&self, reason: &str) {
        meka_base::sync::lock(&self.told).push(format!("refused {reason}"));
    }
}

/// What a scripted flow does.
#[derive(Clone, Copy)]
enum Act {
    /// Listens, puts its address out, and answers the token pasted.
    Waits,
    /// As [`Self::Waits`], on the port the flows before it listened on: refused, as a bound port
    /// is, while any of them still listens.
    Rebinds,
    /// Listens, puts its address out, and holds the listener whatever ends the login.
    IgnoresItsEnd,
    /// Puts its address out and answers a token at once.
    Commits,
    /// Puts its address out and fails.
    Fails,
    /// Shows the address, waits to be let go, then says what completes the login.
    Pauses,
    /// Puts nothing out, ever.
    GivesNoAddress,
    Panics,
    /// Puts its address out, waits to be let go whatever ends the login, then tells the host again
    /// all it can: an address, what completes the login, a paste refused.
    TellsAgain,
    /// Puts its address out, waits to be let go whatever ends the login, then reads a paste
    /// [`PASTES`] times, counting the lines it gets.
    ReadsAgain,
    /// Puts its address out, waits to be let go whatever ends the login, then answers a token.
    CommitsWhenLetGo,
}

/// How many lines a flow that reads again reads: one taken would show itself in a few, one in
/// two times; none in all of them is the rule.
const PASTES: usize = 16;

/// The scripted flows of one runtime: each login begun takes the next act, [`Act::Waits`] once
/// none is left; and how many of the listeners they bound are still held.
///
/// Each binds a port of its own on loopback, any the system hands out, and the one port they
/// share is the count: the system may hand a port just let go to another test running beside this
/// one, so a test that asked the system whether a port is free would read that test's listener.
#[derive(Default)]
struct Flows {
    acts: Mutex<VecDeque<Act>>,
    live: Arc<AtomicUsize>,
    paused: Notify,
    resume: Notify,
    /// Told once a flow let go has done what it does after.
    done_again: Notify,
    /// The lines a flow read after it was let go.
    read_again: AtomicUsize,
}

/// A listener a flow holds, counted while it lives.
struct Listening {
    _listener: TcpListener,
    live: Arc<AtomicUsize>,
}

impl Drop for Listening {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Flows {
    fn on(runtime: &Runtime) -> Arc<Self> {
        let flows = Arc::new(Self::default());
        let script: ScriptedFlow = Arc::new({
            let flows = Arc::clone(&flows);
            move |subject, prompt| {
                let flows = Arc::clone(&flows);
                async move { flows.run(subject, prompt).await }.boxed()
            }
        });
        runtime.script_logins_for_test(script);
        flows
    }

    fn then(&self, act: Act) -> &Self {
        meka_base::sync::lock(&self.acts).push_back(act);
        self
    }

    /// How many listeners the flows hold now.
    fn listening(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }

    async fn run(
        &self,
        subject: LoginSubject,
        prompt: Arc<dyn LoginPrompt>,
    ) -> Result<LoginCommit> {
        let act = meka_base::sync::lock(&self.acts)
            .pop_front()
            .unwrap_or(Act::Waits);
        match act {
            Act::GivesNoAddress => return std::future::pending().await,
            Act::Panics => panic!("a flow's bug"),
            _ => {}
        }
        if matches!(act, Act::Rebinds) && self.listening() > 0 {
            return Err(crate::installation::refusal(
                "failed to listen: the port is held",
            ));
        }
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .map_err(|error| crate::installation::refusal(format!("failed to listen: {error}")))?;
        self.live.fetch_add(1, Ordering::SeqCst);
        let listening = Listening {
            _listener: listener,
            live: Arc::clone(&self.live),
        };
        prompt.authorize_at("https://auth.example/authorize?state=SECRET-STATE");
        if matches!(act, Act::Pauses) {
            self.paused.notify_one();
            self.resume.notified().await;
        }
        prompt.awaiting(Completion {
            listener_seconds: Some(600),
            paste: Some(Paste::CallbackUrl),
        });
        if matches!(
            act,
            Act::TellsAgain | Act::ReadsAgain | Act::CommitsWhenLetGo
        ) {
            self.paused.notify_one();
            self.resume.notified().await;
        }
        match act {
            Act::TellsAgain => {
                prompt.authorize_at("https://auth.example/again");
                prompt.awaiting(Completion {
                    listener_seconds: None,
                    paste: Some(Paste::CallbackUrl),
                });
                prompt.paste_refused("that was not it");
            }
            Act::ReadsAgain => {
                for _ in 0..PASTES {
                    if let Ok(Some(_)) = prompt.read_pasted_line().await {
                        self.read_again.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
            _ => {}
        }
        if matches!(act, Act::TellsAgain | Act::ReadsAgain) {
            self.done_again.notify_one();
            return std::future::pending().await;
        }
        let token = match act {
            Act::IgnoresItsEnd => std::future::pending().await,
            Act::Commits | Act::CommitsWhenLetGo => "SECRET-ACCESS".to_string(),
            Act::Fails => return Err(crate::installation::refusal("the person declined")),
            _ => prompt
                .read_pasted_line()
                .await
                .map_err(crate::installation::refusal)?
                .unwrap_or_default(),
        };
        drop(listening);
        Ok(commit_of(subject, token))
    }
}

/// What a flow on `subject` obtains, holding `token`.
fn commit_of(subject: LoginSubject, token: String) -> LoginCommit {
    match subject {
        LoginSubject::Account(name) => LoginCommit::Account {
            name,
            began: LoginTerms::of(&AccountConfig {
                backend: "claude-subscription".to_string(),
                ..AccountConfig::default()
            })
            .expect("a backend"),
            credential: AuthCredential::OAuthToken {
                access_token: token,
                refresh_token: Some("SECRET-REFRESH".to_string()),
                expires_at: None,
                account_id: None,
                scopes: None,
            },
        },
        LoginSubject::Server(name) => {
            let file: ConfigFile = toml::from_str(LOGINS).expect("the entry parses");
            let entry = file
                .mcp_servers()
                .into_iter()
                .find(|server| server.name == name)
                .expect("the entry");
            LoginCommit::Server {
                name,
                grant: Box::new(McpGrant::for_test(
                    entry,
                    Some(McpCredential {
                        secret: format!(r#"{{"access_token":"{token}"}}"#),
                        endpoint: "https://example.invalid/mcp".to_string(),
                    }),
                )),
            }
        }
    }
}

/// A runtime over an installation with [`LOGINS`] beside the usual, its flows scripted.
async fn scripted(install: &Install) -> (Runtime, Arc<Flows>) {
    let runtime = install.runtime(&Scripts::new()).await;
    let flows = Flows::on(&runtime);
    (runtime, flows)
}

/// Begin a login on `subject`, answered once its address is out.
async fn begun(runtime: &Runtime, subject: LoginSubject) -> LoginId {
    within(runtime.logins().begin(subject, Arc::new(Desk::default())))
        .await
        .expect("begun")
}

async fn end_of(runtime: &Runtime, login: LoginId) -> LoginEnd {
    within(runtime.logins().ended(login)).await.expect("ended")
}

/// The running entry of the server `docs`: a removal of it waits where the client waits for its
/// state, which a test holds to hold the edits' queue.
fn docs_entry(runtime: &Runtime) -> Arc<meka_mcp::ServerEntry> {
    runtime
        .assembly()
        .mcp_manager
        .as_ref()
        .and_then(|manager| manager.server_entry("docs"))
        .expect("the server's entry")
}

fn remove_docs(runtime: &Runtime) -> Pending<Applied> {
    runtime.apply(InstallationEdit::RemoveServer {
        name: "docs".to_string(),
    })
}

fn stored_token(runtime: &Runtime, account: &str) -> impl Future<Output = Option<String>> {
    let tokens = runtime.store_for_test().token_store();
    let account = account.to_string();
    async move {
        match tokens
            .load_account_credential(&account)
            .await
            .expect("reads")
        {
            Some(AuthCredential::OAuthToken { access_token, .. }) => Some(access_token),
            _ => None,
        }
    }
}

// Beginning.

/// A login is refused before it begins, and nothing of it runs: once leaving has begun, for a
/// file that cannot be served, for an account or a server the file lacks, and for an account that
/// takes a key.
#[tokio::test(start_paused = true)]
async fn a_login_is_refused_before_it_begins_while_leaving_or_for_what_the_file_lacks() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    let begin = |subject: LoginSubject| runtime.logins().begin(subject, Arc::new(Desk::default()));

    let account = within(begin(LoginSubject::Account("missing".to_string())))
        .await
        .expect_err("refused");
    assert!(
        matches!(&account, MekaError::UnknownAccount { name, .. } if name == "missing"),
        "{account:?}"
    );
    let server = within(begin(LoginSubject::Server("missing".to_string())))
        .await
        .expect_err("refused");
    assert!(
        matches!(&server, MekaError::UnknownMcpServer { name, .. } if name == "missing"),
        "{server:?}"
    );
    let keyed = within(begin(LoginSubject::Account("test".to_string())))
        .await
        .expect_err("refused");
    assert!(
        matches!(&keyed, MekaError::AccountCredentialKind { account, given: None, .. } if account == "test"),
        "{keyed:?}"
    );
    let file = file_of(&install);
    std::fs::write(install.config_file(), format!("{file}\n[profiles.\n")).expect("broken");
    let broken = within(begin(spare())).await.expect_err("refused");
    assert!(broken.to_string().contains("fails to parse"), "{broken}");
    std::fs::write(install.config_file(), file).expect("repaired");
    runtime.begin_leaving();
    let leaving = within(begin(spare())).await.expect_err("refused");
    assert!(matches!(leaving, MekaError::Leaving), "{leaving:?}");
    assert_eq!(flows.listening(), 0, "a flow ran");
}

/// `begin` is answered once the address and what completes the login are both out, and the
/// address goes to the host's side alone.
#[tokio::test(start_paused = true)]
async fn begin_is_answered_once_the_address_and_what_completes_the_login_are_out() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::Pauses);
    let desk = Arc::new(Desk::default());
    let began = runtime.store_for_test().clock().now();
    let mut begin = runtime.logins().begin(spare(), Arc::clone(&desk) as _);
    within(flows.paused.notified()).await;
    assert_eq!(
        desk.shown(),
        "https://auth.example/authorize?state=SECRET-STATE"
    );
    assert!(
        still_waits(&mut begin).await,
        "answered with the address alone out"
    );
    flows.resume.notify_one();
    let login = within(begin).await.expect("begun");
    let lapses = began + chrono::Duration::from_std(ACCOUNT_LOGIN_LIFETIME).expect("a lifetime");
    assert!(
        matches!(runtime.logins().status(login), Some(LoginState::Waiting { expires_at }) if expires_at == lapses),
        "{:?}",
        runtime.logins().status(login)
    );
}

/// A second login on a subject replaces the first, and its flow starts once the first's task has
/// ended: a flow that holds its listener past its end holds it until the grace drops it, and the
/// second listens on the port after.
#[tokio::test(start_paused = true)]
async fn a_second_login_replaces_the_first_and_starts_once_its_listener_is_let_go() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::IgnoresItsEnd).then(Act::Rebinds);
    let first = begun(&runtime, spare()).await;
    let second = begun(&runtime, spare()).await;
    assert!(matches!(end_of(&runtime, first).await, LoginEnd::Replaced));
    assert!(
        matches!(
            runtime.logins().status(second),
            Some(LoginState::Waiting { .. })
        ),
        "{:?}",
        runtime.logins().status(second)
    );
}

/// A flow waiting at its paste read is told its login has ended there, and ends on its own at
/// once: the login replacing it listens on its port with no grace run out.
#[tokio::test(start_paused = true)]
async fn a_flow_at_its_paste_read_ends_with_its_login_at_once() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::Waits).then(Act::Rebinds);
    let first = begun(&runtime, spare()).await;
    let started = tokio::time::Instant::now();
    let second = begun(&runtime, spare()).await;
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert!(matches!(end_of(&runtime, first).await, LoginEnd::Replaced));
    assert!(
        matches!(
            runtime.logins().status(second),
            Some(LoginState::Waiting { .. })
        ),
        "{:?}",
        runtime.logins().status(second)
    );
}

/// A login begun on a subject whose earlier login is ending for its removal waits for that
/// login's task too, though this begin replaced nothing.
#[tokio::test(start_paused = true)]
async fn a_begin_on_a_subject_whose_login_is_ending_for_its_removal_waits_for_its_task() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::IgnoresItsEnd).then(Act::Rebinds);
    let first = begun(&runtime, spare()).await;
    within(runtime.apply(InstallationEdit::RemoveAccount {
        name: "spare".to_string(),
    }))
    .await
    .expect("removed");
    assert!(matches!(
        end_of(&runtime, first).await,
        LoginEnd::SubjectRemoved
    ));
    // Added again by hand: nothing is waited on that a paused clock could run past.
    std::fs::write(
        install.config_file(),
        format!("{}{SPARE}", file_of(&install)),
    )
    .expect("added again");
    let second = begun(&runtime, spare()).await;
    assert!(
        matches!(
            runtime.logins().status(second),
            Some(LoginState::Waiting { .. })
        ),
        "{:?}",
        runtime.logins().status(second)
    );
}

/// A login whose commit has begun is not replaced: it ends with its commit's answer, and the
/// second runs beside it.
#[tokio::test(start_paused = true)]
async fn a_login_whose_commit_has_begun_is_left_to_it_and_a_second_runs_beside_it() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::Commits);
    let entry = docs_entry(&runtime);
    let hold = entry.state.read().await;
    let removal = remove_docs(&runtime);
    let first = begun(&runtime, spare()).await;
    let mut first_end = runtime.logins().ended(first);
    assert!(still_waits(&mut first_end).await, "the commit waits");
    assert!(
        matches!(
            runtime.logins().status(first),
            Some(LoginState::Waiting { .. })
        ),
        "{:?}",
        runtime.logins().status(first)
    );
    let second = begun(&runtime, spare()).await;
    drop(hold);
    within(removal).await.expect("removed");
    assert!(
        matches!(within(first_end).await, Ok(LoginEnd::Committed)),
        "{:?}",
        runtime.logins().status(first)
    );
    assert!(matches!(
        runtime.logins().status(second),
        Some(LoginState::Waiting { .. })
    ));
    assert_eq!(
        stored_token(&runtime, "spare").await.as_deref(),
        Some("SECRET-ACCESS")
    );
}

// Its limits.

/// A login lapses once its lifetime passes, but not while its commit waits.
#[tokio::test(start_paused = true)]
async fn a_login_past_its_lifetime_lapses_unless_it_is_committing() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    let waiting = begun(&runtime, spare()).await;
    assert!(matches!(end_of(&runtime, waiting).await, LoginEnd::Lapsed));

    flows.then(Act::Commits);
    let entry = docs_entry(&runtime);
    let hold = entry.state.read().await;
    let removal = remove_docs(&runtime);
    let committing = begun(&runtime, LoginSubject::Account("other".to_string())).await;
    let mut ended = runtime.logins().ended(committing);
    let past = ACCOUNT_LOGIN_LIFETIME + Duration::from_secs(60);
    assert!(
        tokio::time::timeout(past, &mut ended).await.is_err(),
        "ended past its lifetime while committing"
    );
    drop(hold);
    within(removal).await.expect("removed");
    assert!(
        matches!(within(ended).await, Ok(LoginEnd::Committed)),
        "{:?}",
        runtime.logins().status(committing)
    );
}

/// A login whose address and what completes it are not out within a minute ends, and `begin` is
/// answered with it.
#[tokio::test(start_paused = true)]
async fn a_login_with_no_address_within_a_minute_ends() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::GivesNoAddress);
    let login = begun(&runtime, spare()).await;
    assert!(matches!(end_of(&runtime, login).await, LoginEnd::NoAddress));
}

/// An ended login stays readable until its lifetime passes, and is gone at the next `begin`
/// after: its end is no longer answered, and its status is none.
#[tokio::test(start_paused = true)]
async fn an_ended_login_past_its_lifetime_is_gone_at_the_next_begin() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::Fails);
    let failed = begun(&runtime, spare()).await;
    assert!(matches!(
        end_of(&runtime, failed).await,
        LoginEnd::Failed(_)
    ));
    tokio::time::advance(ACCOUNT_LOGIN_LIFETIME).await;
    assert!(matches!(
        end_of(&runtime, failed).await,
        LoginEnd::Failed(_)
    ));
    begun(&runtime, LoginSubject::Account("other".to_string())).await;
    let gone = within(runtime.logins().ended(failed))
        .await
        .expect_err("swept");
    assert!(
        matches!(gone, MekaError::LoginNotFound { login } if login == failed.0),
        "{gone:?}"
    );
    assert!(runtime.logins().status(failed).is_none());

    // `status` sweeps on its own, with no `begin` between.
    flows.then(Act::Fails);
    let failed = begun(&runtime, spare()).await;
    assert!(matches!(
        runtime.logins().status(failed),
        Some(LoginState::Ended(LoginEnd::Failed(_)))
    ));
    tokio::time::advance(ACCOUNT_LOGIN_LIFETIME).await;
    assert!(runtime.logins().status(failed).is_none());
}

/// A login begun on a subject whose earlier login has lapsed, its lifetime passed while its flow
/// still holds its listener in the grace, waits for that login's task: it is not swept.
#[tokio::test(start_paused = true)]
async fn a_begin_on_a_subject_whose_login_lapsed_waits_for_its_task() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::IgnoresItsEnd).then(Act::Rebinds);
    let lapsed = begun(&runtime, spare()).await;
    assert!(matches!(end_of(&runtime, lapsed).await, LoginEnd::Lapsed));
    let second = begun(&runtime, spare()).await;
    assert!(
        matches!(
            runtime.logins().status(second),
            Some(LoginState::Waiting { .. })
        ),
        "{:?}",
        runtime.logins().status(second)
    );
}

/// A flow still running once its login has ended tells the host nothing more: no address, no
/// word of what completes the login, no paste refused.
#[tokio::test(start_paused = true)]
async fn a_flow_whose_login_has_ended_tells_the_host_nothing() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::TellsAgain);
    let desk = Arc::new(Desk::default());
    within(runtime.logins().begin(spare(), Arc::clone(&desk) as _))
        .await
        .expect("begun");
    within(flows.paused.notified()).await;
    let told = desk.told();
    let second = runtime.logins().begin(spare(), Arc::new(Desk::default()));
    flows.resume.notify_one();
    within(flows.done_again.notified()).await;
    assert_eq!(desk.told(), told);
    within(second).await.expect("begun");
}

/// A line the host holds as its login ends is left to the host: the ended flow reads none of it.
#[tokio::test(start_paused = true)]
async fn a_line_the_host_holds_is_not_read_by_a_flow_whose_login_has_ended() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::ReadsAgain);
    let desk = Arc::new(Desk::default());
    within(runtime.logins().begin(spare(), Arc::clone(&desk) as _))
        .await
        .expect("begun");
    within(flows.paused.notified()).await;
    for _ in 0..PASTES {
        desk.paste("SECRET-CODE");
    }
    let second = runtime.logins().begin(spare(), Arc::new(Desk::default()));
    flows.resume.notify_one();
    within(flows.done_again.notified()).await;
    assert_eq!(flows.read_again.load(Ordering::SeqCst), 0);
    assert_eq!(desk.held(), PASTES);
    within(second).await.expect("begun");
}

/// A login that ends as its flow returns commits nothing of what it returned: nothing is stored,
/// and it keeps the end it was given.
#[tokio::test(start_paused = true)]
async fn a_login_ended_as_its_flow_returns_commits_nothing() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::CommitsWhenLetGo);
    let first = begun(&runtime, spare()).await;
    within(flows.paused.notified()).await;
    // Let go and replaced at once: the flow's answer and the login's end meet in one poll.
    flows.resume.notify_one();
    let second = runtime.logins().begin(spare(), Arc::new(Desk::default()));
    within(second).await.expect("begun");
    assert!(matches!(end_of(&runtime, first).await, LoginEnd::Replaced));
    assert_eq!(stored_token(&runtime, "spare").await, None);
}

/// A write that leaves a file which does not parse ends no login: the check reads nothing of it.
#[tokio::test(start_paused = true)]
async fn a_file_that_does_not_parse_ends_no_login() {
    let install = Install::with(LOGINS);
    let (runtime, _flows) = scripted(&install).await;
    let login = begun(&runtime, spare()).await;
    std::fs::write(install.config_file(), "[accounts.\n").expect("broken");
    within(runtime.apply(InstallationEdit::Reload))
        .await
        .expect_err("refused");
    assert!(
        matches!(
            runtime.logins().status(login),
            Some(LoginState::Waiting { .. })
        ),
        "{:?}",
        runtime.logins().status(login)
    );
}

/// Any number of callers wait on a login's end and each is answered; one that asks after it is
/// answered at once; an id never begun is a typed not-found, and has no status.
#[tokio::test(start_paused = true)]
async fn every_caller_of_a_login_s_end_is_answered_and_an_unknown_one_is_not_found() {
    let install = Install::with(LOGINS);
    let (runtime, _flows) = scripted(&install).await;
    let login = begun(&runtime, spare()).await;
    let first = runtime.logins().ended(login);
    let second = runtime.logins().ended(login);
    begun(&runtime, spare()).await;
    for waited in [first, second] {
        assert!(matches!(within(waited).await, Ok(LoginEnd::Replaced)));
    }
    assert!(matches!(
        runtime.logins().ended(login).now_or_never(),
        Some(Ok(LoginEnd::Replaced))
    ));
    let unknown = LoginId(Uuid::new_v4());
    let refusal = within(runtime.logins().ended(unknown))
        .await
        .expect_err("not found");
    assert!(
        matches!(refusal, MekaError::LoginNotFound { login } if login == unknown.0),
        "{refusal:?}"
    );
    assert!(runtime.logins().status(unknown).is_none());
}

/// A flow that panics ends its login as one whose task ended first.
#[tokio::test(start_paused = true)]
async fn a_flow_that_panics_ends_its_login_failed() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::Panics);
    let login = begun(&runtime, spare()).await;
    assert!(
        matches!(end_of(&runtime, login).await, LoginEnd::Failed(MekaError::Internal(message)) if message.contains("ended before")),
        "{:?}",
        runtime.logins().status(login)
    );
}

// The commit.

/// A login's commit waits behind an edit asked before it, which decides it: the account removed
/// first, the commit is refused, and nothing is stored.
#[tokio::test(start_paused = true)]
async fn a_commit_waits_behind_an_edit_asked_before_it() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::Commits);
    let entry = docs_entry(&runtime);
    let hold = entry.state.read().await;
    let removal = remove_docs(&runtime);
    let removed = runtime.apply(InstallationEdit::RemoveAccount {
        name: "spare".to_string(),
    });
    let login = begun(&runtime, spare()).await;
    drop(hold);
    within(removal).await.expect("server removed");
    within(removed).await.expect("account removed");
    assert!(
        matches!(end_of(&runtime, login).await, LoginEnd::Failed(MekaError::Usage(message)) if message.contains("changed while its login ran")),
        "{:?}",
        runtime.logins().status(login)
    );
    assert_eq!(stored_token(&runtime, "spare").await, None);
}

/// A commit queued as leaving begins is refused, and its login ends shut down with nothing
/// stored.
#[tokio::test(start_paused = true)]
async fn a_commit_queued_as_leaving_begins_ends_its_login_shut_down() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::Commits);
    let entry = docs_entry(&runtime);
    let hold = entry.state.read().await;
    let removal = remove_docs(&runtime);
    let login = begun(&runtime, spare()).await;
    let mut ended = runtime.logins().ended(login);
    assert!(still_waits(&mut ended).await, "the commit waits");
    runtime.begin_leaving();
    drop(hold);
    within(removal).await.expect("removed");
    assert!(
        matches!(within(ended).await, Ok(LoginEnd::ShutDown)),
        "{:?}",
        runtime.logins().status(login)
    );
    assert_eq!(stored_token(&runtime, "spare").await, None);
}

/// Beginning to leave ends each login waiting as shut down, no shutdown called, and from then on
/// none begins.
#[tokio::test(start_paused = true)]
async fn leaving_ends_every_waiting_login_as_shut_down_and_begins_none() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::IgnoresItsEnd);
    let login = begun(&runtime, spare()).await;
    assert!(
        matches!(
            runtime.logins().status(login),
            Some(LoginState::Waiting { .. })
        ),
        "{:?}",
        runtime.logins().status(login)
    );

    runtime.begin_leaving();
    assert!(
        matches!(
            runtime.logins().status(login),
            Some(LoginState::Ended(LoginEnd::ShutDown))
        ),
        "{:?}",
        runtime.logins().status(login)
    );
    assert!(matches!(end_of(&runtime, login).await, LoginEnd::ShutDown));
    let refused = within(runtime.logins().begin(spare(), Arc::new(Desk::default())))
        .await
        .expect_err("refused");
    assert!(matches!(refused, MekaError::Leaving), "{refused:?}");
}

/// Leaving leaves a login whose commit has begun to its commit: it still waits on it, committing,
/// and ends with the commit's answer, which leaving gives it.
#[tokio::test(start_paused = true)]
async fn leaving_leaves_a_login_whose_commit_has_begun_to_its_commit() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::Commits);
    let entry = docs_entry(&runtime);
    let hold = entry.state.read().await;
    let removal = remove_docs(&runtime);
    let login = begun(&runtime, spare()).await;
    let mut ended = runtime.logins().ended(login);
    assert!(still_waits(&mut ended).await, "the commit waits");

    runtime.begin_leaving();
    assert!(
        matches!(
            runtime.logins().status(login),
            Some(LoginState::Waiting { .. })
        ),
        "{:?}",
        runtime.logins().status(login)
    );
    drop(hold);
    within(removal).await.expect("removed");
    assert!(matches!(within(ended).await, Ok(LoginEnd::ShutDown)));
}

/// An MCP server's login commits its grant through the queue, stored as a secret of the OAuth
/// kind.
#[tokio::test(start_paused = true)]
async fn a_server_s_login_commits_its_grant_as_its_oauth_secret() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::Commits);
    let login = begun(&runtime, docs()).await;
    assert!(
        matches!(end_of(&runtime, login).await, LoginEnd::Committed),
        "committed: {:?}",
        runtime.logins().status(login)
    );
    let stored = runtime
        .store_for_test()
        .token_store()
        .load_mcp_credentials("docs", McpCredentialKind::OAuth)
        .await
        .expect("reads")
        .expect("the grant");
    assert!(stored.secret.contains("SECRET-ACCESS"));
}

// What an edit does to a login.

/// An edit whose write leaves the file without a login's subject ends that login, a rename and a
/// removal by hand served by a reload included; one that leaves the subject named leaves it.
#[tokio::test(start_paused = true)]
async fn an_edit_that_drops_a_login_s_subject_ends_it_and_others_leave_it() {
    let install = Install::with(LOGINS);
    let (runtime, _flows) = scripted(&install).await;
    let on_spare = begun(&runtime, spare()).await;
    let on_other = begun(&runtime, LoginSubject::Account("other".to_string())).await;
    let began = runtime.store_for_test().clock().now();
    let on_docs = begun(&runtime, docs()).await;
    let lapses = began + chrono::Duration::from_std(SERVER_LOGIN_LIFETIME).expect("a lifetime");
    assert!(
        matches!(runtime.logins().status(on_docs), Some(LoginState::Waiting { expires_at, .. }) if expires_at == lapses),
        "{:?}",
        runtime.logins().status(on_docs)
    );
    let waits = |login| {
        matches!(
            runtime.logins().status(login),
            Some(LoginState::Waiting { .. })
        )
    };

    within(runtime.apply(InstallationEdit::StoreAccountCredential {
        name: "spare".to_string(),
        credential: account::GivenCredential::Login(AuthCredential::OAuthToken {
            access_token: "at".to_string(),
            refresh_token: Some("rt".to_string()),
            expires_at: None,
            account_id: None,
            scopes: None,
        }),
    }))
    .await
    .expect("stored");
    within(runtime.apply(InstallationEdit::EditServer {
        name: "docs".to_string(),
        changes: crate::installation::mcp::ServerChanges {
            url: crate::installation::Patch::Set("https://example.invalid/other".to_string()),
            ..Default::default()
        },
    }))
    .await
    .expect("edited");
    assert!(waits(on_spare) && waits(on_other) && waits(on_docs));

    within(runtime.apply(InstallationEdit::RemoveServer {
        name: "docs".to_string(),
    }))
    .await
    .expect("removed");
    assert!(matches!(
        end_of(&runtime, on_docs).await,
        LoginEnd::SubjectRemoved
    ));
    within(runtime.apply(InstallationEdit::RenameAccount {
        name: "spare".to_string(),
        to: "moved".to_string(),
    }))
    .await
    .expect("renamed");
    assert!(matches!(
        end_of(&runtime, on_spare).await,
        LoginEnd::SubjectRemoved
    ));
    assert!(waits(on_other));
    let without = file_of(&install).replace("[accounts.other]", "[accounts.elsewhere]");
    std::fs::write(install.config_file(), without).expect("edited by hand");
    within(runtime.apply(InstallationEdit::Reload))
        .await
        .expect("reloaded");
    assert!(matches!(
        end_of(&runtime, on_other).await,
        LoginEnd::SubjectRemoved
    ));
}

/// A host's part of serving that refuses, once told to, every file it is asked to hold.
struct RefusesOnceTold(Arc<AtomicBool>);

impl HostServing for RefusesOnceTold {
    fn check(&self, _resolved: &ResolvedConfig) -> std::result::Result<(), Unservable> {
        if self.0.load(Ordering::SeqCst) {
            return Err(Unservable::Startup(MekaError::Config(
                "the host's own section is broken".to_string(),
            )));
        }
        Ok(())
    }

    fn serve(&self, _file: &ConfigFile) {}
}

/// A host's part of serving that, once told to, lets the next file it is asked to hold pass and
/// refuses every one after: the next is the read a door decides on, and the one after it the
/// serving's, as an edit from outside landing between a write and its serving leaves the file.
struct RefusesAfterTheDoor {
    told: Arc<AtomicBool>,
    passed: AtomicBool,
}

impl HostServing for RefusesAfterTheDoor {
    fn check(&self, _resolved: &ResolvedConfig) -> std::result::Result<(), Unservable> {
        if !self.told.load(Ordering::SeqCst) || !self.passed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        Err(Unservable::Startup(MekaError::Config(
            "the host's own section is broken".to_string(),
        )))
    }

    fn serve(&self, _file: &ConfigFile) {}
}

/// A write that removes a login's subject and is then not served ends the login all the same.
#[tokio::test(start_paused = true)]
async fn a_write_not_served_ends_a_login_whose_subject_it_removed() {
    let install = Install::with(LOGINS);
    let broken = Arc::new(AtomicBool::new(false));
    let runtime = install
        .runtime_started(
            &Scripts::new(),
            CliOverrides::default(),
            Some(Box::new(RefusesAfterTheDoor {
                told: Arc::clone(&broken),
                passed: AtomicBool::new(false),
            })),
        )
        .await;
    let _flows = Flows::on(&runtime);
    let login = begun(&runtime, docs()).await;
    broken.store(true, Ordering::SeqCst);
    let refusal = within(runtime.apply(InstallationEdit::RemoveServer {
        name: "docs".to_string(),
    }))
    .await
    .expect_err("written and not served");
    assert!(
        refusal
            .to_string()
            .starts_with("the change is written, but"),
        "{refusal}"
    );
    assert!(matches!(
        end_of(&runtime, login).await,
        LoginEnd::SubjectRemoved
    ));
}

/// A login begun on a file that cannot be served is refused with what startup refuses the file
/// for, in the process's words, though `config.toml` has not moved since it was last read whole.
#[tokio::test(start_paused = true)]
async fn a_login_begun_on_an_unservable_file_is_refused_in_the_process_s_words() {
    let install = Install::with(LOGINS);
    let broken = Arc::new(AtomicBool::new(false));
    let runtime = install
        .runtime_started_wording(
            &Scripts::new(),
            Box::new(RefusesOnceTold(Arc::clone(&broken))),
            Arc::new(|_: &MekaError| "the host's own words".to_string()),
        )
        .await;
    let _flows = Flows::on(&runtime);
    broken.store(true, Ordering::SeqCst);
    let refusal = within(runtime.logins().begin(docs(), Arc::new(Desk::default())))
        .await
        .expect_err("refused");
    assert!(
        refusal
            .to_string()
            .ends_with("repair it first: the host's own words"),
        "{refusal}"
    );
}

/// An edit that ends a login is answered while the login's flow still ignores its end and holds
/// its listener: nothing waits on a login but who asked for its end.
#[tokio::test(start_paused = true)]
async fn an_edit_that_ends_a_login_is_answered_while_its_flow_ignores_the_end() {
    let install = Install::with(LOGINS);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::IgnoresItsEnd);
    let login = begun(&runtime, spare()).await;
    within(runtime.apply(InstallationEdit::RemoveAccount {
        name: "spare".to_string(),
    }))
    .await
    .expect("removed");
    assert_eq!(flows.listening(), 1, "the flow's listener is let go first");
    assert!(matches!(
        end_of(&runtime, login).await,
        LoginEnd::SubjectRemoved
    ));
}

// Shutdown.

/// A shutdown ends every login and waits its task out, a flow that ignores its end dropped at the
/// grace, before the stream closes: its listener is let go by then.
#[tokio::test(start_paused = true)]
async fn a_shutdown_ends_every_login_and_lets_its_listener_go() {
    let install = Install::with(SPARE);
    let (runtime, flows) = scripted(&install).await;
    flows.then(Act::IgnoresItsEnd);
    let login = begun(&runtime, spare()).await;
    let logins = runtime.logins();
    let mut process = runtime.subscribe(ReadFrom::Now);
    let shutdown = tokio::spawn(runtime.shutdown());
    while within(process.next()).await.is_some() {}
    assert_eq!(
        flows.listening(),
        0,
        "the listener outlives the stream's close"
    );
    assert!(
        matches!(
            logins.status(login),
            Some(LoginState::Ended(LoginEnd::ShutDown))
        ),
        "{:?}",
        logins.status(login)
    );
    within(shutdown).await.expect("the shutdown ends");
}

/// Once the shutdown has ended the logins, none begins, whatever it read of leaving before.
#[tokio::test(start_paused = true)]
async fn no_login_begins_once_the_shutdown_has_ended_the_logins() {
    let install = Install::with(LOGINS);
    let (runtime, _flows) = scripted(&install).await;
    runtime.end_logins_at_shutdown().await;
    let refusal = within(runtime.logins().begin(spare(), Arc::new(Desk::default())))
        .await
        .expect_err("refused");
    assert!(matches!(refusal, MekaError::Leaving), "{refusal:?}");
}

// The account flow itself.

/// A token endpoint on loopback: rejects the first exchange, answers the second with what is not a
/// token, and every other with a token; and keeps what each exchange posted.
struct TokenEndpoint {
    url: String,
    posted: Arc<Mutex<Vec<String>>>,
}

impl TokenEndpoint {
    async fn start() -> Self {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("a port for the endpoint");
        let url = format!(
            "http://{}/token",
            listener.local_addr().expect("its address")
        );
        let posted = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn({
            let posted = Arc::clone(&posted);
            async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let request = read_request(&mut stream).await;
                    let exchange = {
                        let mut posted = meka_base::sync::lock(&posted);
                        posted.push(request);
                        posted.len()
                    };
                    let (status, body) = match exchange {
                        1 => ("400 Bad Request", r#"{"error":"invalid_grant"}"#),
                        2 => ("200 OK", r#"{"unexpected":"SECRET-REPLY"}"#),
                        _ => (
                            "200 OK",
                            r#"{"access_token":"SECRET-ACCESS","refresh_token":"SECRET-REFRESH","expires_in":3600}"#,
                        ),
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: \
                         {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream
                        .write_all(response.as_bytes())
                        .await
                        .expect("the response writes");
                    stream.shutdown().await.expect("the connection closes");
                }
            }
        });
        Self { url, posted }
    }
}

/// One request's head and body.
async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut read = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let count = stream.read(&mut buffer).await.expect("the request reads");
        if count == 0 {
            break;
        }
        read.extend_from_slice(buffer.get(..count).expect("what was read"));
        let text = String::from_utf8_lossy(&read).to_string();
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if read.len() >= end + 4 + length {
                return text;
            }
        }
    }
    String::from_utf8_lossy(&read).to_string()
}

/// Paste the code for the login `desk` was shown as Anthropic's page hands it back: the code, then
/// a state of the page's own, since the short sign-in link carries none of the login's.
fn paste_the_code(desk: &Desk) {
    desk.paste("SECRET-CODE#SECRET-PAGE-STATE");
}

/// Each value an exchange posted under `member`, in the order the endpoint took them.
fn posted_values(posted: &str, member: &str) -> Vec<String> {
    posted
        .split(&format!("\"{member}\":\""))
        .skip(1)
        .filter_map(|rest| rest.split('"').next().map(str::to_string))
        .collect()
}

/// An account's browser login runs its own flow against a token endpoint on loopback: one the
/// endpoint rejects ends failed in the endpoint's words, one it answers with what is not a token
/// ends failed as unanswered, each logged once, and the next commits through the queue; nothing
/// secret is in what the door answers or what is logged: not the state or the verifier, the code
/// pasted, the endpoint's reply, or the tokens; and nothing of the three is told on the process
/// stream.
#[tokio::test]
async fn an_account_s_browser_login_commits_and_nothing_secret_is_answered_or_logged() {
    let endpoint = soon(TokenEndpoint::start()).await;
    let install = Install::with(&format!(
        "\n[accounts.claude]\nbackend = \"claude-subscription\"\noauth_token_url = \"{}\"\n",
        endpoint.url
    ));
    let runtime = soon(install.runtime(&Scripts::new())).await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::INFO);
    let subject = LoginSubject::Account("claude".to_string());
    let mut said = Vec::new();
    let mut ends = Vec::new();
    for _ in 0..3 {
        let desk = Arc::new(Desk::default());
        let login = soon(
            runtime
                .logins()
                .begin(subject.clone(), Arc::clone(&desk) as _),
        )
        .await
        .expect("begun");
        said.push(format!("{login:?} {:?}", runtime.logins().status(login)));
        paste_the_code(&desk);
        let end = soon(runtime.logins().ended(login)).await.expect("ended");
        said.push(format!("{end:?} {:?}", runtime.logins().status(login)));
        ends.push(end);
    }
    assert!(
        matches!(&ends[..], [
            LoginEnd::Failed(MekaError::AccountLoginRejected { account, message }),
            LoginEnd::Failed(MekaError::AccountLoginUnanswered { account: unanswered }),
            LoginEnd::Committed,
        ] if account == "claude" && message.contains("invalid_grant") && unanswered == "claude"),
        "{ends:?}"
    );
    let told = process.next().now_or_never();
    assert!(told.is_none(), "a login tells nothing: {told:?}");
    assert_eq!(
        soon(stored_token(&runtime, "claude")).await.as_deref(),
        Some("SECRET-ACCESS")
    );
    let logged = logs.logged();
    for failed in [
        "the browser login for 'claude' failed",
        "a request of the browser login for 'claude' got no answer Meka can use: token exchange \
         answered with no token Meka can read",
    ] {
        assert_eq!(logged.matches(failed).count(), 1, "{failed}: {logged}");
    }
    let posted = meka_base::sync::lock(&endpoint.posted).join("\n");
    let verifiers = posted_values(&posted, "code_verifier");
    let states = posted_values(&posted, "state");
    assert_eq!((verifiers.len(), states.len()), (3, 3), "{posted}");
    assert!(!states.iter().any(|state| state == "SECRET-PAGE-STATE"));
    let said = format!("{} {logged}", said.join(" "));
    for secret in states.iter().chain(&verifiers).map(String::as_str).chain([
        "SECRET-CODE",
        "SECRET-PAGE-STATE",
        "SECRET-REPLY",
        "SECRET-ACCESS",
        "SECRET-REFRESH",
    ]) {
        assert!(!said.contains(secret), "{secret} in {said}");
    }
}

/// Google's endpoints on loopback at one origin, as a `google-ai-subscription` login reaches them:
/// the token endpoint, which answers an exchange with a token and a refresh with another, and Cloud
/// Code, which answers the project read with a project; each request's first line is kept.
struct GoogleEndpoints {
    origin: String,
    asked: Arc<Mutex<Vec<String>>>,
}

impl GoogleEndpoints {
    async fn start() -> Self {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("a port for the endpoints");
        let origin = format!("http://{}", listener.local_addr().expect("its address"));
        let asked = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn({
            let asked = Arc::clone(&asked);
            async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let request = read_request(&mut stream).await;
                    let line = request.lines().next().unwrap_or_default().to_string();
                    let body = if request.contains("grant_type=refresh_token") {
                        r#"{"access_token":"SECRET-ACCESS","expires_in":3599}"#
                    } else if line.starts_with("POST /token ") {
                        r#"{"access_token":"SECRET-EXCHANGED","refresh_token":"SECRET-REFRESH","expires_in":3599}"#
                    } else {
                        r#"{"cloudaicompanionProject":"test-project"}"#
                    };
                    meka_base::sync::lock(&asked).push(line);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                         {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream
                        .write_all(response.as_bytes())
                        .await
                        .expect("the response writes");
                    stream.shutdown().await.expect("the connection closes");
                }
            }
        });
        Self { origin, asked }
    }
}

/// A `google-ai-subscription` login runs against what its account states: the code Google's page
/// shows is exchanged at the account's `oauth_token_url` and the token refreshed there, the
/// account's project is then asked of its `base_url`, and the refreshed credential is committed
/// once the account answers one.
#[tokio::test]
async fn a_google_ai_subscription_login_asks_the_account_s_own_endpoints() {
    let google = soon(GoogleEndpoints::start()).await;
    let install = Install::with(&format!(
        "\n[accounts.google]\nbackend = \"google-ai-subscription\"\nbase_url = \
         \"{0}\"\noauth_token_url = \"{0}/token\"\n",
        google.origin
    ));
    let runtime = soon(install.runtime(&Scripts::new())).await;
    let desk = Arc::new(Desk::default());
    let login = soon(runtime.logins().begin(
        LoginSubject::Account("google".to_string()),
        Arc::clone(&desk) as _,
    ))
    .await
    .expect("begun");
    assert!(
        desk.shown()
            .starts_with("https://accounts.google.com/o/oauth2/auth?access_type=offline&"),
        "{}",
        desk.shown()
    );

    desk.paste("4/0AbC-dEf_g");
    let end = soon(runtime.logins().ended(login)).await.expect("ended");

    assert!(matches!(end, LoginEnd::Committed), "{end:?}");
    assert_eq!(
        soon(stored_token(&runtime, "google")).await.as_deref(),
        Some("SECRET-ACCESS")
    );
    assert_eq!(*meka_base::sync::lock(&google.asked), [
        "POST /token HTTP/1.1",
        "POST /token HTTP/1.1",
        "POST /v1internal:loadCodeAssist HTTP/1.1",
    ]);
}

/// A token endpoint that answers the code's exchange and goes silent on the refresh after it ends
/// the login as one whose requests were not answered: their bound is one, so its sentence names
/// none of them, and neither does the error the login ends with. The clock is paused once the
/// endpoint holds the refresh, so the bound passes at once.
#[tokio::test]
async fn a_login_whose_refresh_is_never_answered_ends_as_its_requests_unanswered() {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("a port for the endpoint");
    let origin = format!("http://{}", listener.local_addr().expect("its address"));
    let (held, holding) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut exchange, _) = listener.accept().await.expect("the exchange connects");
        read_request(&mut exchange).await;
        let body = r#"{"access_token":"SECRET-EXCHANGED","refresh_token":"SECRET-REFRESH","expires_in":3599}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        exchange
            .write_all(response.as_bytes())
            .await
            .expect("the response writes");
        exchange.shutdown().await.expect("the connection closes");
        let (mut refresh, _) = listener.accept().await.expect("the refresh connects");
        read_request(&mut refresh).await;
        held.send(()).expect("the test waits for it");
        // Held open and never answered.
        std::future::pending::<()>().await;
    });
    let install = Install::with(&format!(
        "\n[accounts.google]\nbackend = \"google-ai-subscription\"\nbase_url = \
         \"{origin}\"\noauth_token_url = \"{origin}/token\"\n"
    ));
    let runtime = soon(install.runtime(&Scripts::new())).await;
    let logs = meka_base::streams::capture::capture_logs(tracing::Level::INFO);
    let desk = Arc::new(Desk::default());
    let login = soon(runtime.logins().begin(
        LoginSubject::Account("google".to_string()),
        Arc::clone(&desk) as _,
    ))
    .await
    .expect("begun");

    desk.paste("4/0AbC-dEf_g");
    soon(holding).await.expect("the refresh is held");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();
    let end = soon(runtime.logins().ended(login)).await.expect("ended");

    let LoginEnd::Failed(error) = end else {
        panic!("the login failed: {end:?}");
    };
    assert!(
        matches!(&error, MekaError::AccountLoginUnanswered { account } if account == "google"),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "a request of the login for account 'google' got no answer Meka can use; the reason is in \
         the Meka log"
    );
    let logged = logs.logged();
    assert!(
        logged.contains(
            "a request of the browser login for 'google' got no answer Meka can use: the login's \
             requests were not answered within 60s"
        ),
        "{logged}"
    );
    assert!(!logged.contains("SECRET"), "{logged}");
}
