use super::*;

fn principal(scopes: &[&str]) -> Principal {
    Principal {
        token_id: "token".to_string(),
        scopes: scopes.iter().map(ToString::to_string).collect(),
    }
}

/// The directory is stated when its name is text, and left out when the server cannot determine
/// it or JSON cannot carry it, so neither fails the answer.
#[test]
fn a_directory_is_stated_only_as_text() {
    let work = std::path::PathBuf::from("/work");
    assert_eq!(stated_directory(Ok(work)).as_deref(), Some("/work"));
    assert_eq!(stated_directory(Err(std::io::Error::other("gone"))), None);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let not_text = std::ffi::OsString::from_vec(b"/work-\xff".to_vec());
        assert_eq!(stated_directory(Ok(not_text.into())), None);
    }
}

/// Either `sessions` scope shows where sessions work, and no other scope does.
#[test]
fn only_a_sessions_scope_shows_where_sessions_work() {
    assert!(sees_session_directories(&principal(&["sessions:r"])));
    assert!(sees_session_directories(&principal(&[
        "mcp:r",
        "sessions:w"
    ])));
    assert!(!sees_session_directories(&principal(&[
        "config:r",
        "mcp:r",
        "memory:r",
        "schedule:r",
        "skills:r",
    ])));
}
