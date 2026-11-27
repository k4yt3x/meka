use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::http::StatusCode;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::HttpLogins;
use crate::{
    host::http::{
        errors::{ErrorKind, ProblemDetail},
        handlers::installation::HttpLoginPrompt,
    },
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
