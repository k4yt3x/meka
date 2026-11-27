use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::http::StatusCode;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;
use crate::{
    host::http::errors::{ErrorKind, ProblemDetail},
    runtime::login::{LoginId, LoginSubject},
};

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
