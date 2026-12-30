//! The installation's edits through the runtime: runtimes over an installation in a temporary
//! directory, a scripted provider per session. Every test paces itself on an answer or on a point
//! in the code under test: the doors' lock, the serving's hook, an authorization server's request.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures::FutureExt;
use meka_base::config::{CliOverrides, ResolvedConfig};
use meka_provider::mock::text_round;
use meka_store::AuthCredential;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{
    assembly::{HostServing, Unservable},
    event::{Event, ReadFrom},
    handle::Undelivered,
    observer::{Observer, Subscription},
    process::{
        NewSession, WriteRow,
        tests::{Install, Scripts, holding, next_end, says, showing, stored, within},
    },
    stream::ProcessSubscription,
};

// Fixtures.

/// An account a Claude subscription bills, whose credential refreshes, and a profile on it.
const SUBSCRIBED: &str = "\n[accounts.subscribed]\nbackend = \"claude-subscription\"\n\n\
                          [profiles.on-it]\naccount = \"subscribed\"\nmodel = \"claude-model\"\n";

/// An MCP server entry that is never connected: disabled, over HTTP.
const DOCS: &str = "\n[[mcp.servers]]\nname = \"docs\"\ntransport = \"http\"\nurl = \
                    \"https://example.invalid/mcp\"\ndisabled = true\n";

/// The installation's `config.toml` as it stands.
fn file_of(install: &Install) -> String {
    std::fs::read_to_string(install.config_file()).expect("config.toml")
}

/// `future`, which must end within thirty seconds of the real clock: the bound of a test that runs
/// unpaused on a loopback server, which `within`'s hour would make a hang.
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

async fn applied(runtime: &Runtime, edit: InstallationEdit) -> Applied {
    within(runtime.apply(edit)).await.expect("applied")
}

async fn refused(runtime: &Runtime, edit: InstallationEdit) -> MekaError {
    within(runtime.apply(edit)).await.expect_err("refused")
}

/// What `subscription` holds now, without waiting.
fn held(subscription: &mut ProcessSubscription) -> Vec<Arc<ProcessEvent>> {
    let mut held = Vec::new();
    while let Some(Some(published)) = subscription.next().now_or_never() {
        held.push(published.event);
    }
    held
}

fn an_api_key_account(name: &str, key: &str) -> InstallationEdit {
    InstallationEdit::AddAccount {
        account: AccountToAdd {
            name: name.to_string(),
            backend: Backend::OpenAiChatCompletions,
            base_url: Some("http://127.0.0.1:9/".to_string()),
            settings: OAuthSettings::default(),
            endpoint: EndpointSettings::default(),
        },
        credential: Some(GivenCredential::ApiKey(key.to_string())),
    }
}

fn a_profile(name: &str, default: bool) -> InstallationEdit {
    InstallationEdit::AddProfile {
        name: name.to_string(),
        account: "test".to_string(),
        model: "added-model".to_string(),
        tuning: ProfileTuning::default(),
        default,
    }
}

fn its_model(name: &str, model: &str) -> InstallationEdit {
    InstallationEdit::EditProfile {
        name: name.to_string(),
        changes: ProfileChanges {
            model: installation::Patch::Set(model.to_string()),
            ..ProfileChanges::default()
        },
        default: false,
    }
}

fn renamed(name: &str, to: &str) -> InstallationEdit {
    InstallationEdit::RenameProfile {
        name: name.to_string(),
        to: to.to_string(),
    }
}

/// An MCP server entry that is never connected: disabled, over HTTP.
fn a_disabled_server(name: &str) -> McpServerConfig {
    let mut server = McpServerConfig::for_test(name);
    server.url = Some("https://example.invalid/mcp".to_string());
    server.disabled = Some(true);
    server
}

/// A session on `profile`, its row written now or at its first turn, resident in `runtime`.
async fn resident_on(
    install: &Install,
    runtime: &Runtime,
    profile: &str,
    write_row: WriteRow,
) -> SessionHandle {
    within(runtime.create(NewSession {
        profile: Some(profile.to_string()),
        write_row,
        ..install.session()
    }))
    .await
    .expect("created")
}

/// The profile session `handle` holds, as its task answers it.
async fn profile_held(handle: &SessionHandle) -> String {
    within(handle.status())
        .await
        .expect("status")
        .record
        .settings
        .profile
}

/// A credential that refreshes: an OAuth grant with its refresh token.
fn a_grant() -> AuthCredential {
    AuthCredential::OAuthToken {
        access_token: "at".to_string(),
        refresh_token: Some("rt".to_string()),
        expires_at: None,
        account_id: None,
        scopes: None,
    }
}

/// The refusal of an edit as not found: what it names, and the name.
fn not_found(refusal: &MekaError) -> Option<(&'static str, &str)> {
    match refusal {
        MekaError::UnknownAccount { name, .. } => Some(("account", name)),
        MekaError::ProfileNotConfigured { name, .. } => Some(("profile", name)),
        MekaError::UnknownMcpServer { name, .. } => Some(("server", name)),
        _ => None,
    }
}

/// A host's part of serving that refuses, once told to, every file it is asked to hold: an edit
/// from outside that broke the file between a write and its serving, as the serving finds it.
#[derive(Default)]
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

impl RefusesAfterTheDoor {
    fn told_by(told: &Arc<AtomicBool>) -> Box<Self> {
        Box::new(Self {
            told: Arc::clone(told),
            passed: AtomicBool::new(false),
        })
    }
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

/// An authorization server that names its revocation endpoint and holds each revocation it is
/// sent until it is let go: where the revocation an edit owes goes.
struct Issuer {
    url: String,
    /// Told as a revocation reaches it.
    reached: Arc<Notify>,
    /// Lets one revocation be answered.
    release: Arc<Notify>,
    revoked: Arc<AtomicUsize>,
}

impl Issuer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port for the issuer");
        let url = format!("http://{}", listener.local_addr().expect("its address"));
        let issuer = Self {
            url: url.clone(),
            reached: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            revoked: Arc::new(AtomicUsize::new(0)),
        };
        let (reached, release, revoked) = (
            Arc::clone(&issuer.reached),
            Arc::clone(&issuer.release),
            Arc::clone(&issuer.revoked),
        );
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let request = read_request(&mut stream).await;
                if request.starts_with("GET ") {
                    let metadata =
                        format!(r#"{{"issuer":"{url}","revocation_endpoint":"{url}/revoke"}}"#);
                    respond(&mut stream, &metadata).await;
                } else {
                    reached.notify_one();
                    release.notified().await;
                    revoked.fetch_add(1, Ordering::SeqCst);
                    respond(&mut stream, "").await;
                }
            }
        });
        issuer
    }

    /// A grant stored for server `name`, minted by this issuer.
    async fn grant(&self, runtime: &Runtime, name: &str) {
        runtime
            .store_for_test()
            .token_store()
            .save_mcp_credentials(
                name,
                McpCredentialKind::OAuth,
                &format!(
                    r#"{{"client_id":"stub-client","token_response":{{"access_token":"at","token_type":"bearer","refresh_token":"rt"}},"issuer":"{}"}}"#,
                    self.url
                ),
                "https://docs.example/mcp",
            )
            .await
            .expect("a grant");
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

async fn respond(stream: &mut tokio::net::TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: \
         close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(response.as_bytes())
        .await
        .expect("the response writes");
    stream.shutdown().await.expect("the connection closes");
}

// Each edit runs its door.

/// Each account edit runs its door: added with its key, a key stored, renamed with its
/// credential, removed with it.
#[tokio::test(start_paused = true)]
async fn each_account_edit_runs_its_door() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let tokens = runtime.store_for_test().token_store();
    let key = async |account: &str| match tokens
        .load_account_credential(account)
        .await
        .expect("reads")
    {
        Some(AuthCredential::ApiKey(key)) => Some(key),
        _ => None,
    };

    let added = applied(&runtime, an_api_key_account("added", "sk-first")).await;
    assert_eq!(added.edit, Edited::AccountAdded {
        name: "added".to_string()
    });
    assert!(added.read_at.is_some());
    assert!(file_of(&install).contains("[accounts.added]"));
    assert_eq!(key("added").await.as_deref(), Some("sk-first"));

    applied(&runtime, InstallationEdit::StoreAccountCredential {
        name: "added".to_string(),
        credential: GivenCredential::ApiKey("sk-second".to_string()),
    })
    .await;
    assert_eq!(key("added").await.as_deref(), Some("sk-second"));

    applied(&runtime, InstallationEdit::RenameAccount {
        name: "added".to_string(),
        to: "moved".to_string(),
    })
    .await;
    let file = file_of(&install);
    assert!(
        file.contains("[accounts.moved]") && !file.contains("[accounts.added]"),
        "{file}"
    );
    assert_eq!(key("moved").await.as_deref(), Some("sk-second"));

    applied(&runtime, InstallationEdit::RemoveAccount {
        name: "moved".to_string(),
    })
    .await;
    assert!(!file_of(&install).contains("[accounts.moved]"));
    assert_eq!(key("moved").await, None);
}

/// Each profile edit runs its door, and the catalog serves what the file holds after it.
#[tokio::test(start_paused = true)]
async fn each_profile_edit_runs_its_door() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let served = |name: &str| {
        runtime
            .assembly()
            .providers
            .catalog()
            .profiles
            .get(name)
            .and_then(|profile| profile.model.clone())
    };

    applied(&runtime, a_profile("third", false)).await;
    assert_eq!(served("third"), Some("added-model".to_string()));
    applied(&runtime, its_model("third", "edited-model")).await;
    assert_eq!(served("third"), Some("edited-model".to_string()));
    applied(&runtime, renamed("third", "fourth")).await;
    assert_eq!(
        (served("third"), served("fourth")),
        (None, Some("edited-model".to_string()))
    );
    applied(&runtime, InstallationEdit::RemoveProfile {
        name: "fourth".to_string(),
    })
    .await;
    assert_eq!(served("fourth"), None);
    assert!(!file_of(&install).contains("fourth"));
}

/// Each MCP server edit runs its door, and the client runs what the file holds after it.
#[tokio::test(start_paused = true)]
async fn each_server_edit_runs_its_door() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let tokens = runtime.store_for_test().token_store();
    let manager = runtime.assembly().mcp_manager.clone().expect("a client");

    let added = applied(&runtime, InstallationEdit::AddServer {
        server: a_disabled_server("docs"),
        secrets: ServerSecrets::default(),
    })
    .await;
    assert_eq!(added.servers.added, ["docs"]);
    assert!(manager.server_names().contains(&"docs".to_string()));

    applied(&runtime, InstallationEdit::EditServer {
        name: "docs".to_string(),
        changes: ServerChanges {
            url: installation::Patch::Set("https://example.invalid/other".to_string()),
            ..ServerChanges::default()
        },
    })
    .await;
    assert!(file_of(&install).contains("https://example.invalid/other"));

    applied(&runtime, InstallationEdit::StoreServerSecret {
        name: "docs".to_string(),
        kind: McpCredentialKind::Bearer,
        secret: "a-bearer".to_string(),
    })
    .await;
    assert!(tokens.has_mcp_credentials("docs").await.expect("reads"));

    applied(&runtime, InstallationEdit::LogoutServer {
        name: "docs".to_string(),
    })
    .await;
    assert!(!tokens.has_mcp_credentials("docs").await.expect("reads"));

    let removed = applied(&runtime, InstallationEdit::RemoveServer {
        name: "docs".to_string(),
    })
    .await;
    assert_eq!(removed.servers.removed, ["docs"]);
    assert!(!file_of(&install).contains("docs"));
}

/// The instructions, the projects and a reload each run their own: the instructions written and
/// removed, a project added, renamed and removed, the file served as it stands.
#[tokio::test(start_paused = true)]
async fn the_instructions_the_projects_and_a_reload_each_run_their_own() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let instructions = install.config_file().with_file_name("instructions.md");

    applied(&runtime, InstallationEdit::WriteInstructions {
        content: "Be brief.".to_string(),
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(&instructions).ok().as_deref(),
        Some("Be brief.")
    );
    let written = applied(&runtime, InstallationEdit::WriteInstructions {
        content: " ".to_string(),
    })
    .await;
    assert!(!instructions.exists());
    assert_eq!(written.read_at, None, "no file served");

    applied(&runtime, InstallationEdit::AddProject {
        name: "alpha".to_string(),
    })
    .await;
    applied(&runtime, InstallationEdit::RenameProject {
        name: "alpha".to_string(),
        to: "beta".to_string(),
    })
    .await;
    assert_eq!(store.project_names().await.expect("reads"), ["beta"]);
    applied(&runtime, InstallationEdit::RemoveProject {
        name: "beta".to_string(),
    })
    .await;
    assert!(store.project_names().await.expect("reads").is_empty());

    let reloaded = applied(&runtime, InstallationEdit::Reload).await;
    assert_eq!(reloaded.edit, Edited::Reload);
    assert!(reloaded.read_at.is_some());
}

// What an edit is refused for.

/// Each edit naming what the file lacks is refused by its typed not-found, and nothing of it is
/// written to the file or the store. A removal, which takes the name of a credential no account
/// claims, names those too.
#[tokio::test(start_paused = true)]
async fn each_edit_naming_what_the_file_lacks_is_refused_as_not_found_and_changes_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let tokens = runtime.store_for_test().token_store();
    tokens
        .save_account_credential("left", &AuthCredential::ApiKey("sk-left".to_string()))
        .await
        .expect("a credential no account claims");
    let stands = async || {
        let credentials = tokens.list_credential_accounts().await.expect("reads");
        let secrets = tokens.has_mcp_credentials("missing").await.expect("reads");
        (file_of(&install), credentials, secrets)
    };
    let before = stands().await;
    let missing = || "missing".to_string();
    for (edit, noun) in [
        (
            InstallationEdit::RenameAccount {
                name: missing(),
                to: "found".to_string(),
            },
            "account",
        ),
        (
            InstallationEdit::RemoveAccount { name: missing() },
            "account",
        ),
        (
            InstallationEdit::StoreAccountCredential {
                name: missing(),
                credential: GivenCredential::ApiKey("sk-missing".to_string()),
            },
            "account",
        ),
        (its_model("missing", "edited-model"), "profile"),
        (renamed("missing", "found"), "profile"),
        (
            InstallationEdit::RemoveProfile { name: missing() },
            "profile",
        ),
        (
            InstallationEdit::EditServer {
                name: missing(),
                changes: ServerChanges::default(),
            },
            "server",
        ),
        (InstallationEdit::RemoveServer { name: missing() }, "server"),
        (
            InstallationEdit::StoreServerSecret {
                name: missing(),
                kind: McpCredentialKind::Bearer,
                secret: "a-bearer".to_string(),
            },
            "server",
        ),
        (InstallationEdit::LogoutServer { name: missing() }, "server"),
    ] {
        let edited = edit.edited();
        let refusal = refused(&runtime, edit).await;
        assert_eq!(
            not_found(&refusal),
            Some((noun, "missing")),
            "{edited:?}: {refusal:?}"
        );
        let sentence = refusal.to_string();
        assert_eq!(
            sentence.ends_with("; stored credentials with no account: left"),
            matches!(edited, Edited::AccountRemoved { .. }),
            "{edited:?}: {sentence}"
        );
    }
    assert_eq!(stands().await, before);
}

/// A name only a stored credential holds is removed or logged out all the same: an account's key
/// with no account, a server's secrets with no entry.
#[tokio::test(start_paused = true)]
async fn a_name_only_a_stored_credential_holds_is_removed_or_logged_out() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let tokens = runtime.store_for_test().token_store();
    tokens
        .save_account_credential("left", &AuthCredential::ApiKey("sk-left".to_string()))
        .await
        .expect("a key");
    for server in ["removed", "logged-out"] {
        tokens
            .save_mcp_credentials(
                server,
                McpCredentialKind::Bearer,
                "a-bearer",
                "https://docs.example/mcp",
            )
            .await
            .expect("a secret");
    }

    applied(&runtime, InstallationEdit::RemoveAccount {
        name: "left".to_string(),
    })
    .await;
    applied(&runtime, InstallationEdit::RemoveServer {
        name: "removed".to_string(),
    })
    .await;
    applied(&runtime, InstallationEdit::LogoutServer {
        name: "logged-out".to_string(),
    })
    .await;
    let credentials = tokens.list_credential_accounts().await.expect("reads");
    assert!(
        !credentials.contains(&"left".to_string()),
        "{credentials:?}"
    );
    for server in ["removed", "logged-out"] {
        assert!(
            !tokens.has_mcp_credentials(server).await.expect("reads"),
            "{server}"
        );
    }
}

/// An account a session running here may bill through a credential it refreshes is not renamed:
/// a resident session counts by the profile it holds, its row written or not, and nothing is
/// written. Once it is let go, the rename goes through.
#[tokio::test(start_paused = true)]
async fn an_account_a_resident_session_may_bill_is_not_renamed_until_it_is_let_go() {
    let install = Install::with(SUBSCRIBED);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    runtime
        .store_for_test()
        .token_store()
        .save_account_credential("subscribed", &a_grant())
        .await
        .expect("a credential");
    let session = resident_on(&install, &runtime, "on-it", WriteRow::AtFirstTurn).await;
    let before = file_of(&install);
    let rename = || InstallationEdit::RenameAccount {
        name: "subscribed".to_string(),
        to: "moved".to_string(),
    };

    let in_use = refused(&runtime, rename()).await;
    assert!(
        matches!(&in_use, MekaError::AccountInUse { account, sessions: 1 } if account == "subscribed"),
        "{in_use:?}"
    );
    assert_eq!(file_of(&install), before);

    within(session.release(Undelivered::Stay))
        .await
        .expect("released");
    within(session.closed()).await;
    applied(&runtime, rename()).await;
    assert!(file_of(&install).contains("[accounts.moved]"));
}

/// Only a credential that refreshes holds an account in use, and a fallback bills it too: an
/// account held by a key is renamed while a session runs on it, and so is one with no credential
/// stored; once one is, a session on a profile that falls back to the account holds it.
#[tokio::test(start_paused = true)]
async fn an_account_is_in_use_through_a_credential_that_refreshes_alone_a_fallback_s_included() {
    let install = Install::with(&format!(
        "{SUBSCRIBED}\n[accounts.another]\nbackend = \"claude-subscription\"\n\n\
         [profiles.falls-back]\naccount = \"another\"\nmodel = \"claude-model\"\nfallbacks = \
         [\"on-it\"]\n"
    ));
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let tokens = runtime.store_for_test().token_store();
    let rename = |name: &str, to: &str| InstallationEdit::RenameAccount {
        name: name.to_string(),
        to: to.to_string(),
    };

    tokens
        .save_account_credential("test", &AuthCredential::ApiKey("sk-test".to_string()))
        .await
        .expect("a key");
    let _on_the_key = resident_on(&install, &runtime, "test-profile", WriteRow::AtFirstTurn).await;
    applied(&runtime, rename("test", "keyed")).await;

    let unstored = resident_on(&install, &runtime, "on-it", WriteRow::AtFirstTurn).await;
    applied(&runtime, rename("subscribed", "unstored")).await;

    tokens
        .save_account_credential("unstored", &a_grant())
        .await
        .expect("a credential");
    within(unstored.release(Undelivered::Stay))
        .await
        .expect("released");
    within(unstored.closed()).await;
    let _falling_back = resident_on(&install, &runtime, "falls-back", WriteRow::AtFirstTurn).await;
    let in_use = refused(&runtime, rename("unstored", "moved")).await;
    assert!(
        matches!(&in_use, MekaError::AccountInUse { sessions: 1, .. }),
        "{in_use:?}"
    );
}

/// A sub-agent at work here counts once toward the sessions that may bill an account, as the
/// session it is, beside the root whose call runs it.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_at_work_counts_once_toward_an_account_in_use() {
    let install = Install::with(SUBSCRIBED);
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    runtime
        .store_for_test()
        .token_store()
        .save_account_credential("subscribed", &AuthCredential::ApiKey("rt".to_string()))
        .await
        .expect("a credential");
    let (root, gate, child) = with_a_sub_agent_at_work(&install, &scripts, &runtime, "on-it").await;

    let in_use = refused(&runtime, InstallationEdit::RenameAccount {
        name: "subscribed".to_string(),
        to: "moved".to_string(),
    })
    .await;
    assert!(
        matches!(&in_use, MekaError::AccountInUse { sessions: 2, .. }),
        "{in_use:?}"
    );
    gate.cancel();
    within(child.closed()).await;
    drop(root);
}

/// A root on `profile` whose turn runs a sub-agent inside its call, the sub-agent at work until
/// the gate opens: the root's handle, the gate and the sub-agent's handle, read as the process
/// reads it.
async fn with_a_sub_agent_at_work(
    install: &Install,
    scripts: &Arc<Scripts>,
    runtime: &Runtime,
    profile: &str,
) -> (SessionHandle, CancellationToken, SessionHandle) {
    scripts.give_unwritten(vec![
        meka_agent::testing::tool_round(vec![meka_agent::testing::call(
            "s1",
            "agent_spawn",
            serde_json::json!({"prompt": "look around"}),
        )]),
        text_round("done"),
    ]);
    let root = resident_on(install, runtime, profile, WriteRow::Now).await;
    let gate = CancellationToken::new();
    let child_script = scripts.give_child(vec![holding(&gate)]);
    within(root.start(says("delegate")))
        .await
        .expect("admitted");
    within(child_script.streams_reach(1)).await;
    let root_id = root.id().expect("its row");
    let child = runtime
        .store_for_test()
        .load_session_tree(root_id)
        .await
        .expect("the tree")
        .into_iter()
        .find(|row| row.id != root_id)
        .expect("the sub-agent's row")
        .id;
    let (child, _) = runtime
        .lookup_in(child, crate::process::Tree::WithChildren)
        .expect("at work here");
    (root, gate, child)
}

/// The profile the process started on with `--profile` is neither renamed nor removed, and no
/// profile is made the default under it; nothing is written.
#[tokio::test(start_paused = true)]
async fn the_profile_the_process_started_on_is_not_renamed_removed_or_defaulted_under() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_started(
            &scripts,
            CliOverrides {
                profile: Some("test-profile".to_string()),
                ..CliOverrides::default()
            },
            None,
        )
        .await;
    let before = file_of(&install);
    for edit in [
        renamed("test-profile", "other"),
        InstallationEdit::RemoveProfile {
            name: "test-profile".to_string(),
        },
        a_profile("third", true),
        InstallationEdit::EditProfile {
            name: "other-profile".to_string(),
            changes: ProfileChanges::default(),
            default: true,
        },
    ] {
        let edited = edit.edited();
        let refusal = refused(&runtime, edit).await;
        assert!(
            matches!(&refusal, MekaError::ProfileSelectedAtStart { profile } if profile == "test-profile"),
            "{edited:?}: {refusal:?}"
        );
    }
    assert_eq!(file_of(&install), before);
}

/// An edit of a file that cannot be served as it stands writes nothing.
#[tokio::test(start_paused = true)]
async fn an_edit_of_a_file_that_cannot_be_served_writes_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let broken = format!("{}\n[profiles.\n", file_of(&install));
    std::fs::write(install.config_file(), &broken).expect("broken");
    let refusal = refused(&runtime, a_profile("third", false)).await;
    assert!(refusal.to_string().contains("fails to parse"), "{refusal}");
    assert_eq!(file_of(&install), broken);
}

/// An edit is refused with nothing written while what startup refuses holds of the file, though
/// `config.toml` has not moved since it was last read whole: what the host's startup reads beside
/// it, a token file `[serve]` names, has gone.
#[tokio::test(start_paused = true)]
async fn an_edit_is_refused_unwritten_while_startup_would_refuse_the_file_unchanged_since_its_read()
{
    let install = Install::new();
    let scripts = Scripts::new();
    let broken = Arc::new(AtomicBool::new(false));
    let runtime = install
        .runtime_started(
            &scripts,
            CliOverrides::default(),
            Some(Box::new(RefusesOnceTold(Arc::clone(&broken)))),
        )
        .await;
    let before = file_of(&install);
    broken.store(true, Ordering::SeqCst);
    let refusal = refused(&runtime, a_profile("third", false)).await;
    assert!(
        refusal
            .to_string()
            .starts_with("config.toml holds a setting Meka refuses at startup; repair it first"),
        "{refusal}"
    );
    assert_eq!(file_of(&install), before, "nothing of the edit is written");
}

/// A `config.toml` that fails to parse is refused by where it fails, never by a value the file
/// holds: a header's value written where a table belongs stays out of the refusal a caller of the
/// API reads.
#[tokio::test(start_paused = true)]
async fn a_file_that_fails_to_parse_is_refused_without_a_value_it_holds() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let broken = format!(
        "{}\n[[mcp.servers]]\nname = \"docs\"\ntransport = \"http\"\nurl = \
         \"https://docs.example/mcp\"\nheaders = \"Bearer sk-hand-written-secret\"\n",
        file_of(&install)
    );
    std::fs::write(install.config_file(), &broken).expect("broken");
    let refusal = refused(&runtime, InstallationEdit::Reload)
        .await
        .to_string();
    assert!(refusal.contains("fails to parse"), "{refusal}");
    assert!(refusal.contains("`mcp.servers.headers`"), "{refusal}");
    assert!(!refusal.contains("sk-hand-written-secret"), "{refusal}");
}

/// An edit whose file turns unservable between its write and its serving, as an edit from outside
/// leaves it, is answered as written and not served, and the file holds it.
#[tokio::test(start_paused = true)]
async fn an_edit_whose_file_turns_unservable_before_its_serving_is_answered_written_and_unserved() {
    let install = Install::new();
    let scripts = Scripts::new();
    let broken = Arc::new(AtomicBool::new(false));
    let runtime = install
        .runtime_started(
            &scripts,
            CliOverrides::default(),
            Some(RefusesAfterTheDoor::told_by(&broken)),
        )
        .await;
    broken.store(true, Ordering::SeqCst);
    let refusal = refused(&runtime, a_profile("third", false)).await;
    assert!(
        refusal
            .to_string()
            .starts_with("the change is written, but config.toml as it now stands"),
        "{refusal}"
    );
    assert!(file_of(&install).contains("[profiles.third]"));
}

/// What startup refuses a file for reads in the process's words inside an edit's refusal, whether
/// the file is found unservable after the write or ahead of it.
#[tokio::test(start_paused = true)]
async fn what_startup_refuses_an_unservable_file_for_reads_in_the_process_s_words() {
    let install = Install::new();
    let scripts = Scripts::new();
    let broken = Arc::new(AtomicBool::new(false));
    let runtime = install
        .runtime_started_wording(
            &scripts,
            RefusesAfterTheDoor::told_by(&broken),
            Arc::new(|_: &MekaError| "the host's own words".to_string()),
        )
        .await;
    broken.store(true, Ordering::SeqCst);
    let after_the_write = refused(&runtime, a_profile("third", false)).await;
    assert!(
        after_the_write
            .to_string()
            .ends_with("repair it: the host's own words"),
        "{after_the_write}"
    );
    let ahead_of_it = refused(&runtime, a_profile("fourth", false)).await;
    assert!(
        ahead_of_it
            .to_string()
            .ends_with("repair it first: the host's own words"),
        "{ahead_of_it}"
    );
    assert!(!file_of(&install).contains("[profiles.fourth]"));
}

/// A profile rename written and then not served, the file turned unservable between the two, is
/// answered so and nothing of it is told, and it reaches the resident sessions all the same, an
/// unwritten one included: the rows and the file hold the new name. The stream is read from once
/// both sessions have answered, which each does only once it is open: the one with a row is told
/// resident then, after `create` is answered.
#[tokio::test(start_paused = true)]
async fn a_rename_written_and_not_served_reaches_the_resident_sessions_all_the_same() {
    let install = Install::new();
    let scripts = Scripts::new();
    let broken = Arc::new(AtomicBool::new(false));
    let runtime = install
        .runtime_started(
            &scripts,
            CliOverrides::default(),
            Some(RefusesAfterTheDoor::told_by(&broken)),
        )
        .await;
    let written = resident_on(&install, &runtime, "other-profile", WriteRow::Now).await;
    let unwritten = resident_on(&install, &runtime, "other-profile", WriteRow::AtFirstTurn).await;
    for handle in [&written, &unwritten] {
        within(handle.status()).await.expect("open");
    }
    let mut process = runtime.subscribe(ReadFrom::Now);
    broken.store(true, Ordering::SeqCst);

    let refusal = refused(&runtime, renamed("other-profile", "renamed")).await;
    assert!(
        refusal
            .to_string()
            .starts_with("the change is written, but"),
        "{refusal}"
    );
    assert_eq!(profile_held(&written).await, "renamed");
    assert_eq!(profile_held(&unwritten).await, "renamed");
    let told = held(&mut process);
    assert!(told.is_empty(), "nothing of it is told: {told:?}");
}

// The queue.

/// An edit runs to its end whoever stops waiting for it, and the edits run in the order asked:
/// the second needs what the first wrote.
#[tokio::test(start_paused = true)]
async fn an_edit_runs_to_its_end_unwaited_and_the_edits_run_in_the_order_asked() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    drop(runtime.apply(a_profile("third", false)));
    let second = runtime.apply(its_model("third", "edited-model"));
    within(second).await.expect("the profile the first added");
    assert!(file_of(&install).contains("edited-model"));
}

/// The revocation an edit owes is sent once the edit is written and served, and the edit is
/// answered after it: a logout's, held at the authorization server.
#[tokio::test]
async fn a_revocation_is_sent_once_the_edit_is_served_and_the_edit_answered_after_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let served = Arc::new(AtomicUsize::new(0));
    let runtime = soon(install.runtime_started(
        &scripts,
        CliOverrides::default(),
        Some(Box::new(CountsServings(Arc::clone(&served)))),
    ))
    .await;
    let issuer = soon(Issuer::start()).await;
    soon(issuer.grant(&runtime, "docs")).await;
    let before = served.load(Ordering::SeqCst);
    let mut logout = runtime.apply(InstallationEdit::LogoutServer {
        name: "docs".to_string(),
    });

    soon(issuer.reached.notified()).await;
    assert!(
        served.load(Ordering::SeqCst) > before,
        "the logout is served before its revocation is sent"
    );
    assert!(
        !soon(
            runtime
                .store_for_test()
                .token_store()
                .has_mcp_credentials("docs")
        )
        .await
        .expect("reads"),
        "the grant is gone before the revocation is sent"
    );
    assert!(
        (&mut logout).now_or_never().is_none(),
        "answered after the revocation"
    );
    issuer.release.notify_one();
    soon(logout).await.expect("logged out");
    assert_eq!(issuer.revoked.load(Ordering::SeqCst), 1);
}

/// A grant a logout clears is revoked at the provider even when the file is not served after the
/// clear: the clear has committed, and the grant is stored nowhere a later logout could find it.
#[tokio::test]
async fn a_grant_a_logout_clears_is_revoked_even_when_its_serving_is_refused() {
    let install = Install::new();
    let scripts = Scripts::new();
    let broken = Arc::new(AtomicBool::new(false));
    let runtime = soon(install.runtime_started(
        &scripts,
        CliOverrides::default(),
        Some(RefusesAfterTheDoor::told_by(&broken)),
    ))
    .await;
    let issuer = soon(Issuer::start()).await;
    soon(issuer.grant(&runtime, "docs")).await;
    // Answered as it arrives: the edit is answered once its revocation is.
    issuer.release.notify_one();
    broken.store(true, Ordering::SeqCst);
    let refusal = soon(runtime.apply(InstallationEdit::LogoutServer {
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
    assert!(
        !soon(
            runtime
                .store_for_test()
                .token_store()
                .has_mcp_credentials("docs")
        )
        .await
        .expect("reads"),
        "the grant is cleared from the store"
    );
    assert_eq!(
        issuer.revoked.load(Ordering::SeqCst),
        1,
        "the cleared grant is revoked at the provider"
    );
}

/// A grant a removal clears is revoked at the provider even when the write of `config.toml` that
/// follows the clear fails: the entry stays, with nothing stored to present or to revoke later.
#[cfg(unix)]
#[tokio::test]
async fn a_grant_a_removal_clears_is_revoked_even_when_its_config_write_fails() {
    use std::os::unix::fs::PermissionsExt as _;

    // Root writes through a read-only directory, so there is nothing to observe there.
    // SAFETY: `geteuid` reads a process attribute and has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let install = Install::with(DOCS);
    let scripts = Scripts::new();
    let runtime = soon(install.runtime(&scripts)).await;
    let issuer = soon(Issuer::start()).await;
    soon(issuer.grant(&runtime, "docs")).await;
    issuer.release.notify_one();
    // The file is a link into a read-only directory: the atomic write follows the link and
    // creates its temporary file beside the target, which is where it fails.
    let file = install.config_file();
    let managed = file.parent().expect("the config directory").join("managed");
    std::fs::create_dir(&managed).expect("managed directory");
    std::fs::rename(&file, managed.join("config.toml")).expect("moved");
    std::os::unix::fs::symlink(managed.join("config.toml"), &file).expect("linked");
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o555))
        .expect("read-only directory");

    let removal = soon(runtime.apply(InstallationEdit::RemoveServer {
        name: "docs".to_string(),
    }))
    .await;
    std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o755))
        .expect("writable again");
    removal.expect_err("the config write fails");
    assert!(
        file_of(&install).contains("name = \"docs\""),
        "the entry stays"
    );
    assert!(
        !soon(
            runtime
                .store_for_test()
                .token_store()
                .has_mcp_credentials("docs")
        )
        .await
        .expect("reads"),
        "the grant is cleared from the store"
    );
    assert_eq!(
        issuer.revoked.load(Ordering::SeqCst),
        1,
        "the cleared grant is revoked at the provider"
    );
}

/// No edit starts once leaving has begun: one that waited behind the edit running is answered
/// as leaving and writes nothing, and the one running ends.
#[tokio::test]
async fn no_edit_starts_once_leaving_has_begun() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = soon(install.runtime(&scripts)).await;
    let issuer = soon(Issuer::start()).await;
    soon(issuer.grant(&runtime, "docs")).await;
    let running = runtime.apply(InstallationEdit::LogoutServer {
        name: "docs".to_string(),
    });
    soon(issuer.reached.notified()).await;
    let waiting = runtime.apply(a_profile("third", false));
    runtime.begin_leaving();
    issuer.release.notify_one();
    soon(running).await.expect("the edit running ends");
    let refusal = soon(waiting).await.expect_err("refused");
    assert!(matches!(refusal, MekaError::Leaving), "{refusal:?}");
    assert!(!file_of(&install).contains("third"));
    let after = soon(runtime.apply(a_profile("fourth", false))).await;
    assert!(matches!(after, Err(MekaError::Leaving)), "{after:?}");
}

/// A host's part of serving that panics the first time it is handed a file to serve: a bug in
/// serving.
#[derive(Default)]
struct PanicsOnce(AtomicBool);

impl HostServing for PanicsOnce {
    fn check(&self, _resolved: &ResolvedConfig) -> std::result::Result<(), Unservable> {
        Ok(())
    }

    fn serve(&self, _file: &ConfigFile) {
        if !self.0.swap(true, Ordering::SeqCst) {
            panic!("a bug in serving");
        }
    }
}

/// An edit that panics is answered as failed, and the queue goes on: the edit asked behind it is
/// applied, and so is one asked after.
#[tokio::test(start_paused = true)]
async fn an_edit_that_panics_is_answered_failed_and_the_edits_behind_it_are_applied() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install
        .runtime_started(
            &scripts,
            CliOverrides::default(),
            Some(Box::new(PanicsOnce::default())),
        )
        .await;
    let panicked = runtime.apply(a_profile("third", false));
    let behind = runtime.apply(a_profile("fourth", false));
    let failure = within(panicked).await.expect_err("failed");
    assert!(
        matches!(&failure, MekaError::Internal(message) if message.contains("ended before")),
        "{failure:?}"
    );
    within(behind).await.expect("the edit behind it");
    applied(&runtime, a_profile("fifth", false)).await;
    assert!(file_of(&install).contains("[profiles.fifth]"));
}

/// A host's part of serving that counts the files it serves.
struct CountsServings(Arc<AtomicUsize>);

impl HostServing for CountsServings {
    fn check(&self, _resolved: &ResolvedConfig) -> std::result::Result<(), Unservable> {
        Ok(())
    }

    fn serve(&self, _file: &ConfigFile) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A host's part of serving that, once told to, appends `text` to `config.toml` as it is handed
/// the next file to serve: an edit from outside landing after the serving's read.
struct EditsOnceTold {
    told: Arc<AtomicBool>,
    file: std::path::PathBuf,
    text: &'static str,
}

impl HostServing for EditsOnceTold {
    fn check(&self, _resolved: &ResolvedConfig) -> std::result::Result<(), Unservable> {
        Ok(())
    }

    fn serve(&self, _file: &ConfigFile) {
        if self.told.swap(false, Ordering::SeqCst) {
            let mut written = std::fs::read_to_string(&self.file).expect("config.toml");
            written.push_str(self.text);
            std::fs::write(&self.file, written).expect("the edit from outside");
        }
    }
}

/// A device id a serving writes into the file is Meka's own write and reads as served; an edit
/// from outside that the write carried along, landed after the serving's read, reads as unread.
#[tokio::test(start_paused = true)]
async fn an_edit_from_outside_carried_by_a_device_id_s_write_reads_as_unread() {
    let install = Install::new();
    let scripts = Scripts::new();
    let outside = Arc::new(AtomicBool::new(false));
    let runtime = install
        .runtime_started(
            &scripts,
            CliOverrides::default(),
            Some(Box::new(EditsOnceTold {
                told: Arc::clone(&outside),
                file: install.config_file(),
                text: "\n[profiles.from-outside]\naccount = \"test\"\nmodel = \"m\"\n",
            })),
        )
        .await;
    let subscription = |name: &str| InstallationEdit::AddAccount {
        account: AccountToAdd {
            name: name.to_string(),
            backend: Backend::ClaudeSubscription,
            base_url: None,
            settings: OAuthSettings::default(),
            endpoint: EndpointSettings::default(),
        },
        credential: None,
    };

    applied(&runtime, subscription("first")).await;
    assert!(
        file_of(&install).contains("device_id"),
        "{}",
        file_of(&install)
    );
    assert!(!runtime.installation().file().changed, "Meka's own write");

    outside.store(true, Ordering::SeqCst);
    applied(&runtime, subscription("second")).await;
    assert!(file_of(&install).contains("[profiles.from-outside]"));
    assert!(
        runtime.installation().file().changed,
        "the edit from outside is not served"
    );
}

/// A host's part of serving that says each time it is asked to hold the file.
struct Says(Arc<Notify>);

impl HostServing for Says {
    fn check(&self, _resolved: &ResolvedConfig) -> std::result::Result<(), Unservable> {
        self.0.notify_one();
        Ok(())
    }

    fn serve(&self, _file: &ConfigFile) {}
}

/// A runtime over `install`, which configures [`DOCS`], whose next edit's reading of the file
/// `checked` says, and the server's entry: a removal of the server is held where the client waits
/// for the entry's state while the test holds it.
async fn a_server_to_hold(
    install: &Install,
    scripts: &Arc<Scripts>,
) -> (Runtime, Arc<meka_mcp::ServerEntry>, Arc<Notify>) {
    let checked = Arc::new(Notify::new());
    let runtime = install
        .runtime_started(
            scripts,
            CliOverrides::default(),
            Some(Box::new(Says(Arc::clone(&checked)))),
        )
        .await;
    let entry = runtime
        .assembly()
        .mcp_manager
        .as_ref()
        .and_then(|manager| manager.server_entry("docs"))
        .expect("the server's entry");
    // Changed since it was read whole, the file is held to everything as the edit reads it: the
    // hook says the edit is running.
    std::fs::write(install.config_file(), file_of(install)).expect("touched");
    (runtime, entry, checked)
}

/// One edit at a time, in the order asked: a project asked behind a server's removal, held where
/// the client waits for the entry's state, is neither answered nor stored until the removal is
/// let go, though nothing the removal holds is in its way.
#[tokio::test(start_paused = true)]
async fn an_edit_asked_behind_another_is_neither_answered_nor_stored_until_that_one_ends() {
    let install = Install::with(DOCS);
    let scripts = Scripts::new();
    let (runtime, entry, checked) = a_server_to_hold(&install, &scripts).await;
    let store = runtime.store_for_test();
    let held = entry.state.read().await;
    let removal = runtime.apply(InstallationEdit::RemoveServer {
        name: "docs".to_string(),
    });
    within(checked.notified()).await;
    let mut project = runtime.apply(InstallationEdit::AddProject {
        name: "alpha".to_string(),
    });
    assert!(
        still_waits(&mut project).await,
        "answered while the removal runs"
    );
    assert!(
        store.project_names().await.expect("reads").is_empty(),
        "stored while the removal runs"
    );
    drop(held);
    within(removal).await.expect("removed");
    within(project).await.expect("added");
    assert_eq!(store.project_names().await.expect("reads"), ["alpha"]);
}

/// A shutdown waits for the edit running to end, and goes on only once the edit is answered: a
/// server's removal, held where the client waits for the entry's state.
#[tokio::test(start_paused = true)]
async fn a_shutdown_waits_for_the_edit_running() {
    let install = Install::with(DOCS);
    let scripts = Scripts::new();
    let (runtime, entry, checked) = a_server_to_hold(&install, &scripts).await;
    let mut process = runtime.subscribe(ReadFrom::Now);
    let held = entry.state.read().await;
    let running = runtime.apply(InstallationEdit::RemoveServer {
        name: "docs".to_string(),
    });
    within(checked.notified()).await;
    let shutdown = tokio::spawn({
        let runtime = runtime.clone();
        async move { runtime.shutdown().await }
    });
    // Let go once the shutdown waits for the edit: the queue's drain is where it does.
    within(async {
        let (_, edits) = runtime.installation_edits();
        edits.draining.notified().await;
    })
    .await;
    // The edit is held by the entry's lock, no socket, so on the paused clock this sleep returns
    // only once nothing else can run: the shutdown has gone as far as it goes, and, waiting for
    // the edit, has not closed the stream it closes after the drain.
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(
        process.next().now_or_never().is_none(),
        "the stream is open while the edit runs"
    );
    drop(held);
    within(shutdown).await.expect("the shutdown ends");
    assert!(
        matches!(running.now_or_never(), Some(Ok(_))),
        "the edit was answered before the shutdown ended"
    );
    assert!(
        !file_of(&install).contains("name = \"docs\""),
        "and its write landed"
    );
    assert!(
        process
            .next()
            .now_or_never()
            .is_some_and(|told| told.is_none()),
        "the stream is closed"
    );
}

// Renames.

/// A renamed profile reaches every session resident here, its row written or not, through its own
/// task, and the rows of the ones that are not; each row nobody here holds is told by its record,
/// and a resident session runs its next turn on the new name.
#[tokio::test(start_paused = true)]
async fn a_renamed_profile_reaches_the_resident_sessions_and_the_rows_and_dormant_rows_are_told() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let store = runtime.store_for_test();
    let written = resident_on(&install, &runtime, "other-profile", WriteRow::Now).await;
    let unwritten = resident_on(&install, &runtime, "other-profile", WriteRow::AtFirstTurn).await;
    let dormant = {
        let handle = resident_on(&install, &runtime, "other-profile", WriteRow::Now).await;
        let id = handle.id().expect("its row");
        within(handle.release(Undelivered::Stay))
            .await
            .expect("released");
        within(handle.closed()).await;
        id
    };
    let mut process = runtime.subscribe(ReadFrom::Now);

    applied(&runtime, renamed("other-profile", "renamed")).await;
    let told = held(&mut process);
    assert!(told_on(&told, dormant, "renamed"), "{told:?}");
    assert_eq!(profile_held(&written).await, "renamed");
    assert_eq!(profile_held(&unwritten).await, "renamed");
    let id = written.id().expect("its row");
    for row in [id, dormant] {
        assert_eq!(
            store.recorded_profile(row).await.expect("reads").as_deref(),
            Some("renamed")
        );
    }
    scripts.give(id, vec![text_round("hello")]);
    within(written.start(says("hi"))).await.expect("admitted");
}

/// A host's part of serving that, as each file is served, reads what the process stream holds by
/// then: where a rename's moved rows stand against the serving.
#[derive(Default)]
struct ReadsAtTheServing {
    stream: Mutex<Option<ProcessSubscription>>,
    /// What the stream held as each file was served, oldest first.
    seen: Mutex<Vec<Vec<Arc<ProcessEvent>>>>,
    /// Once set, lets the next file it is asked to hold pass, the read a door decides on, and
    /// refuses every one after, the serving's.
    broken: AtomicBool,
    /// The file the door read was let pass.
    passed: AtomicBool,
}

impl HostServing for Arc<ReadsAtTheServing> {
    fn check(&self, _resolved: &ResolvedConfig) -> std::result::Result<(), Unservable> {
        if !self.broken.load(Ordering::SeqCst) || !self.passed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        Err(Unservable::Startup(MekaError::Config(
            "the host's own section is broken".to_string(),
        )))
    }

    fn serve(&self, _file: &ConfigFile) {
        let seen = meka_base::sync::lock(&self.stream)
            .as_mut()
            .map(held)
            .unwrap_or_default();
        meka_base::sync::lock(&self.seen).push(seen);
    }
}

/// Whether `told` holds the record of session `id` on the profile `profile`.
fn told_on(told: &[Arc<ProcessEvent>], id: Uuid, profile: &str) -> bool {
    told.iter().any(|event| {
        matches!(&**event, ProcessEvent::Session(record)
            if record.id() == Some(id) && record.settings.profile == profile)
    })
}

/// The rows a profile's rename moved that no session here holds are told by their records once
/// the file is served, never before; and not at all when the file is written and not served.
#[tokio::test(start_paused = true)]
async fn a_rename_tells_the_rows_it_moved_once_the_file_is_served_and_not_when_it_is_not() {
    let install = Install::new();
    let scripts = Scripts::new();
    let host = Arc::new(ReadsAtTheServing::default());
    let runtime = install
        .runtime_started(
            &scripts,
            CliOverrides::default(),
            Some(Box::new(Arc::clone(&host))),
        )
        .await;
    let dormant = {
        let handle = resident_on(&install, &runtime, "other-profile", WriteRow::Now).await;
        let id = handle.id().expect("its row");
        within(handle.release(Undelivered::Stay))
            .await
            .expect("released");
        within(handle.closed()).await;
        id
    };
    *meka_base::sync::lock(&host.stream) = Some(runtime.subscribe(ReadFrom::Now));

    applied(&runtime, renamed("other-profile", "renamed")).await;
    let seen = std::mem::take(&mut *meka_base::sync::lock(&host.seen));
    let [at_the_serving] = seen.as_slice() else {
        panic!("one serving: {seen:?}");
    };
    assert!(
        !told_on(at_the_serving, dormant, "renamed"),
        "told before the file was served: {at_the_serving:?}"
    );
    let after = meka_base::sync::lock(&host.stream)
        .as_mut()
        .map(held)
        .unwrap_or_default();
    assert!(
        told_on(&after, dormant, "renamed"),
        "told once served: {after:?}"
    );

    host.broken.store(true, Ordering::SeqCst);
    let refusal = refused(&runtime, renamed("renamed", "again")).await;
    assert!(
        refusal
            .to_string()
            .starts_with("the change is written, but"),
        "{refusal}"
    );
    assert_eq!(
        runtime
            .store_for_test()
            .recorded_profile(dormant)
            .await
            .expect("reads")
            .as_deref(),
        Some("again"),
        "the row moved"
    );
    let after = meka_base::sync::lock(&host.stream)
        .as_mut()
        .map(held)
        .unwrap_or_default();
    assert!(!told_on(&after, dormant, "again"), "{after:?}");
}

/// The records `feed` holds now, read without waiting: each one's profile.
fn records_held(feed: &mut Subscription) -> Vec<String> {
    std::iter::from_fn(|| feed.next().now_or_never().flatten())
        .filter_map(|published| match &*published.event {
            Event::Session(record) => Some(record.settings.profile.clone()),
            _ => None,
        })
        .collect()
}

/// A resident session takes a profile's rename as it is written, and tells its record once the
/// file is served; with the serving refused, it tells none, and holds the new name all the same.
#[tokio::test(start_paused = true)]
async fn a_resident_session_tells_its_rename_once_the_file_is_served_and_not_when_it_is_not() {
    let install = Install::new();
    let scripts = Scripts::new();
    let host = Arc::new(ReadsAtTheServing::default());
    let runtime = install
        .runtime_started(
            &scripts,
            CliOverrides::default(),
            Some(Box::new(Arc::clone(&host))),
        )
        .await;
    let resident = resident_on(&install, &runtime, "other-profile", WriteRow::Now).await;
    let id = resident.id().expect("its row");
    let mut feed = within(resident.attach(Observer::default()))
        .await
        .expect("attached");
    records_held(&mut feed);
    *meka_base::sync::lock(&host.stream) = Some(runtime.subscribe(ReadFrom::Now));

    applied(&runtime, renamed("other-profile", "renamed")).await;
    let seen = std::mem::take(&mut *meka_base::sync::lock(&host.seen));
    let [at_the_serving] = seen.as_slice() else {
        panic!("one serving: {seen:?}");
    };
    assert!(
        !told_on(at_the_serving, id, "renamed"),
        "told before the file was served: {at_the_serving:?}"
    );
    assert_eq!(profile_held(&resident).await, "renamed");
    assert_eq!(records_held(&mut feed), ["renamed"]);
    let after = meka_base::sync::lock(&host.stream)
        .as_mut()
        .map(held)
        .unwrap_or_default();
    assert!(told_on(&after, id, "renamed"), "{after:?}");

    host.broken.store(true, Ordering::SeqCst);
    let refusal = refused(&runtime, renamed("renamed", "again")).await;
    assert!(
        refusal
            .to_string()
            .starts_with("the change is written, but"),
        "{refusal}"
    );
    assert_eq!(profile_held(&resident).await, "again", "taken all the same");
    assert!(records_held(&mut feed).is_empty(), "told nothing");
    let after = meka_base::sync::lock(&host.stream)
        .as_mut()
        .map(held)
        .unwrap_or_default();
    assert!(!told_on(&after, id, "again"), "{after:?}");
}

/// A renamed project reaches a session resident here through its own task.
#[tokio::test(start_paused = true)]
async fn a_renamed_project_reaches_a_resident_session() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    applied(&runtime, InstallationEdit::AddProject {
        name: "alpha".to_string(),
    })
    .await;
    let session = within(runtime.create(NewSession {
        project: Some("alpha".to_string()),
        ..install.session()
    }))
    .await
    .expect("created");
    applied(&runtime, InstallationEdit::RenameProject {
        name: "alpha".to_string(),
        to: "beta".to_string(),
    })
    .await;
    let record = within(session.status()).await.expect("status").record;
    assert_eq!(record.settings.project.as_deref(), Some("beta"));
}

/// An edit is answered while a session resident here serves nothing: it waits for no session,
/// which takes the rename once it serves again.
#[tokio::test(start_paused = true)]
async fn an_edit_is_answered_while_a_resident_session_serves_nothing() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let session = resident_on(&install, &runtime, "other-profile", WriteRow::Now).await;
    let stalled = session.stall_for_test();
    applied(&runtime, renamed("other-profile", "renamed")).await;
    drop(stalled);
    assert_eq!(profile_held(&session).await, "renamed");
}

/// A sub-agent at work here takes a renamed profile on its own task, as the session it is.
#[tokio::test(start_paused = true)]
async fn a_sub_agent_at_work_takes_a_renamed_profile_on_its_own_task() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let (_root, gate, child) =
        with_a_sub_agent_at_work(&install, &scripts, &runtime, "other-profile").await;
    let mut live = child.watch_live();

    applied(&runtime, renamed("other-profile", "renamed")).await;
    within(live.wait_for(|live| {
        live.settings
            .as_ref()
            .is_some_and(|settings| settings.profile == "renamed")
    }))
    .await
    .expect("renamed");
    gate.cancel();
    within(child.closed()).await;
}

/// A session that takes a renamed profile mid-turn renames its engine's cell, which names the
/// profile the turn's reply records, and tells its record.
#[tokio::test(start_paused = true)]
async fn a_session_that_takes_a_rename_mid_turn_records_its_reply_on_the_new_name_and_tells_it() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    let gate = CancellationToken::new();
    let provider = scripts.give(id, vec![holding(&gate)]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(says("hi"))).await.expect("admitted");
    within(provider.streams_reach(1)).await;
    let mut process = runtime.subscribe(ReadFrom::Now);

    applied(&runtime, renamed("test-profile", "renamed")).await;
    // Told on the session's own task, in no order against the edit.
    while !within(process.next()).await.is_some_and(|published| {
        matches!(&*published.event, ProcessEvent::Session(record) if record.id() == Some(id) && record.settings.profile == "renamed")
    }) {}
    gate.cancel();
    next_end(&mut events).await;
    let recorded = runtime
        .store_for_test()
        .last_context_reply_profile(id)
        .await
        .expect("reads");
    assert_eq!(recorded.as_deref(), Some("renamed"));
}

/// A row a session resident here took the rename for is told once, by the session's own record,
/// and not by the process's too.
#[tokio::test(start_paused = true)]
async fn a_moved_row_a_resident_session_took_is_told_by_its_own_record_alone() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let session = resident_on(&install, &runtime, "other-profile", WriteRow::Now).await;
    let id = session.id().expect("its row");
    let mut process = runtime.subscribe(ReadFrom::Now);
    applied(&runtime, renamed("other-profile", "renamed")).await;
    // Taken by now, as the session serves its commands in the order they were sent.
    assert_eq!(profile_held(&session).await, "renamed");
    let told = held(&mut process)
        .iter()
        .filter(
            |event| matches!(&***event, ProcessEvent::Session(record) if record.id() == Some(id)),
        )
        .count();
    assert_eq!(told, 1);
}

// What is told.

/// What an edit that served the file applied says: when the file served was read, and the
/// sections read at startup alone that it states otherwise than the file the process started on.
#[tokio::test(start_paused = true)]
async fn what_an_edit_applied_says_of_the_file_it_served() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let edited = file_of(&install).replace("default = \"read\"", "default = \"workspace\"");
    std::fs::write(install.config_file(), edited).expect("[permissions] edited by hand");
    let before = Utc::now();
    let reload = applied(&runtime, InstallationEdit::Reload).await;
    let after = Utc::now();
    assert!(
        reload
            .read_at
            .is_some_and(|read| before <= read && read <= after),
        "{reload:?}"
    );
    assert_eq!(reload.restart_required, ["permissions"]);
}

/// Nothing secret is in what an edit applied: not the key an account was added with, not a
/// server's secret, as the answer carries it.
#[tokio::test(start_paused = true)]
async fn nothing_secret_is_in_what_an_edit_applied_tells() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let mut answers = vec![applied(&runtime, an_api_key_account("added", "sk-secret-key")).await];
    applied(&runtime, InstallationEdit::AddServer {
        server: a_disabled_server("docs"),
        secrets: ServerSecrets::default(),
    })
    .await;
    answers.push(
        applied(&runtime, InstallationEdit::StoreServerSecret {
            name: "docs".to_string(),
            kind: McpCredentialKind::Bearer,
            secret: "bearer-secret-value".to_string(),
        })
        .await,
    );
    let said = format!("{answers:?}");
    for secret in ["sk-secret-key", "bearer-secret-value"] {
        assert!(!said.contains(secret), "{secret} in {said}");
    }
}

/// An edited profile reaches a session resident here at its next turn: a profile edited to read
/// no images refuses the next prompt with one.
#[tokio::test(start_paused = true)]
async fn an_edited_profile_reaches_a_resident_session_at_its_next_turn() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let id = stored(&install, &runtime).await;
    scripts.give(id, vec![text_round("seen")]);
    let handle = runtime.session(id);
    let mut events = within(handle.attach(Observer::default()))
        .await
        .expect("attached");
    within(handle.start(showing("look")))
        .await
        .expect("the profile reads images");
    next_end(&mut events).await;
    applied(&runtime, InstallationEdit::EditProfile {
        name: "test-profile".to_string(),
        changes: ProfileChanges {
            vision: installation::Patch::Set(false),
            ..ProfileChanges::default()
        },
        default: false,
    })
    .await;
    let refusal = within(handle.start(showing("again"))).await;
    assert!(
        matches!(&refusal, Err(MekaError::Config(message)) if message.contains("does not read images")),
        "{refusal:?}"
    );
}

/// What each record `feed` holds now says its profile reads, read without waiting.
fn fits_held(feed: &mut Subscription) -> Vec<Option<bool>> {
    std::iter::from_fn(|| feed.next().now_or_never().flatten())
        .filter_map(|published| match &*published.event {
            Event::Session(record) => Some(record.profile.reads_images),
            _ => None,
        })
        .collect()
}

/// An edit that changes what a resident session's profile serves has the session tell its record
/// again, so a host that holds the record refuses a picture by what is served now; an edit that
/// changes nothing of it tells none.
#[tokio::test(start_paused = true)]
async fn an_edit_that_changes_what_a_resident_session_s_profile_reads_tells_its_record() {
    let install = Install::new();
    let scripts = Scripts::new();
    let runtime = install.runtime(&scripts).await;
    let session = resident_on(&install, &runtime, "test-profile", WriteRow::Now).await;
    let mut feed = within(session.attach(Observer::default()))
        .await
        .expect("attached");
    let attached = within(feed.next()).await.expect("its snapshot");
    let Event::Attached(snapshot) = &*attached.event else {
        panic!("the snapshot first: {attached:?}");
    };
    assert_eq!(snapshot.session.profile.reads_images, Some(true));
    fits_held(&mut feed);

    applied(&runtime, InstallationEdit::EditProfile {
        name: "test-profile".to_string(),
        changes: ProfileChanges {
            vision: installation::Patch::Set(false),
            ..ProfileChanges::default()
        },
        default: false,
    })
    .await;
    // Served behind the refit, which the edit sent before it was answered.
    within(session.status()).await.expect("status");
    assert_eq!(fits_held(&mut feed), [Some(false)]);

    applied(&runtime, InstallationEdit::Reload).await;
    within(session.status()).await.expect("status");
    assert!(fits_held(&mut feed).is_empty(), "nothing it serves changed");
}
