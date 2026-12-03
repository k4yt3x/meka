use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::http::StatusCode;
use meka_runtime::login::{LoginId, LoginSubject};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;
use crate::errors::{ErrorKind, ProblemDetail};

/// A held login's failure is worded at its first read and answered as kept at every read after,
/// so what its wording logs is logged once, however often a client polls the login.
#[test]
fn a_held_login_s_failure_is_worded_once() {
    let logins = HttpLogins::default();
    let login = LoginId(Uuid::new_v4());
    logins.hold(
        login,
        LoginSubject::Server("remote".to_string()),
        Arc::new(HttpLoginPrompt::new(CancellationToken::new())),
        |_| true,
    );
    let worded = AtomicUsize::new(0);
    let word = || {
        let count = worded.fetch_add(1, Ordering::SeqCst) + 1;
        ProblemDetail::new(
            ErrorKind::Provider,
            StatusCode::BAD_GATEWAY,
            format!("worded {count} time(s)"),
        )
    };
    let first = logins.failure(login, word);
    let second = logins.failure(login, word);
    assert_eq!(worded.load(Ordering::SeqCst), 1, "worded once");
    assert_eq!(first.detail.as_deref(), Some("worded 1 time(s)"));
    assert_eq!(
        second.detail, first.detail,
        "the second read answers the first"
    );
}

/// A key left out keeps, `null` removes, a value sets: the three readings a form can send,
/// told apart on the way to the door, which reads the values.
#[test]
fn a_profile_patch_tells_keep_remove_and_set_apart() {
    let body: PatchProfileRequest = serde_json::from_str(
        r#"{"context_window": null, "effort": "", "model": "m", "vision": false}"#,
    )
    .expect("parse");
    let changes = body.into_changes().expect("changes");
    assert_eq!(changes.model, Patch::Set("m".to_string()));
    assert_eq!(changes.fallbacks, Patch::Keep);
    assert_eq!(changes.context_window, Patch::Remove);
    assert_eq!(changes.effort, Patch::Set(String::new()));
    assert_eq!(changes.vision, Patch::Set(false));
    assert_eq!(changes.keys(), [
        "model",
        "context_window",
        "effort",
        "vision"
    ]);

    let rename: PatchProfileRequest =
        serde_json::from_str(r#"{"name": "primary"}"#).expect("parse");
    assert_eq!(rename.name.as_deref(), Some("primary"));
    assert_eq!(rename.default, None);
    assert!(rename.into_changes().expect("changes").is_empty());
}

/// A blank `name` on a profile patch is a rename, which the door refuses as it refuses an
/// account's, never a rename left out that answers as a change of nothing.
#[test]
fn a_blank_name_on_a_profile_patch_is_a_rename_the_door_refuses() {
    for blank in ["", "  "] {
        let body = serde_json::json!({ "name": blank }).to_string();
        let rename: PatchProfileRequest = serde_json::from_str(&body).expect("parse");
        let to = rename.name.expect("a rename");
        assert!(
            meka_runtime::installation::refuse_an_unusable_name("profile", &to).is_err(),
            "{to:?}"
        );
    }
}

/// The secrets ride beside the entry and are taken out of it: the entry keeps refusing a key
/// it does not model, and a secret given is a secret the door is handed.
#[test]
fn an_mcp_server_request_keeps_its_secrets_beside_the_entry() {
    let body = McpServerRequest::parse(
        br#"{"name":"odd","transport":"stdio","command":"x","auth_token":"t"}"#,
    )
    .expect("parse");
    assert_eq!(body.auth_token.as_deref(), Some("t"));
    assert_eq!(body.server.command.as_deref(), Some("x"));
    let refused = McpServerRequest::parse(
        br#"{"name":"odd","transport":"stdio","command":"x","frobnicate":1}"#,
    );
    assert!(refused.is_err(), "an unknown key is refused");
}

/// A write of the installation is refused with nothing written while `[serve]` cannot be started
/// on, even when `config.toml` has not moved since it was last read whole: the `token_file` a
/// `[[serve.tokens]]` entry names, gone since the server started.
#[tokio::test]
async fn a_write_is_refused_unwritten_while_a_token_file_serve_reads_is_gone() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let config = root.path().join("config");
    std::fs::create_dir_all(&config).expect("the config directory");
    std::fs::create_dir_all(root.path().join("data")).expect("the data directory");
    let token = root.path().join("token");
    std::fs::write(&token, "not-a-secret").expect("the token file");
    let file = config.join("config.toml");
    std::fs::write(
        &file,
        format!(
            "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
             \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
             [profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n\n[serve]\nbind = \
             \"127.0.0.1:0\"\n\n[[serve.tokens]]\ntoken_file = {:?}\nscopes = \
             [\"config:w\"]\n",
            token.to_string_lossy()
        ),
    )
    .expect("config.toml");
    let directories =
        meka_base::paths::Directories::new(Some(config), Some(root.path().join("data")));
    let resolved = meka_base::config::ResolvedConfig::resolve(
        meka_base::config::CliOverrides::default(),
        &meka_base::config::Environment::default(),
        &directories,
    );
    let (setup, _serving) = crate::setup(resolved).expect("`[serve]` starts");
    let runtime = meka_runtime::process::Runtime::open(setup)
        .await
        .expect("the runtime opens")
        .runtime;
    std::fs::remove_file(&token).expect("the token file goes");
    let before = std::fs::read_to_string(&file).expect("config.toml");

    let answer = runtime
        .apply(InstallationEdit::AddProfile {
            name: "second".to_string(),
            account: "mock".to_string(),
            model: "second-model".to_string(),
            tuning: profile::ProfileTuning::default(),
            default: false,
        })
        .await;
    let after = std::fs::read_to_string(&file).expect("config.toml");
    runtime.shutdown().await;
    let refusal = answer.expect_err("refused");
    assert_eq!(after, before, "the write landed: {refusal}");
}
