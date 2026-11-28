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

use meka_mcp::ServerState;

/// A server's state once it failed to connect.
fn failed_state() -> ServerState {
    ServerState::Failed {
        error: "boom".to_string(),
        at: std::time::Instant::now(),
        needs: None,
    }
}

/// The point of `required`: a container without an optional server's binary still serves. If
/// this regressed, a readiness probe would pull the deployment for a capability it was told it
/// could run without.
#[test]
fn an_optional_server_that_failed_leaves_the_instance_ready() {
    assert!(!blocks_turns(false, &failed_state()));
}

#[test]
fn a_required_server_that_failed_makes_the_instance_unready() {
    assert!(blocks_turns(true, &failed_state()));
}

/// Pending resolves on its own; treating it as unready makes the probe flap during startup.
#[test]
fn a_required_server_still_pending_leaves_the_instance_ready() {
    assert!(!blocks_turns(true, &ServerState::Pending));
}

/// The instance is unready when any server that gates turns has failed, whatever the others are:
/// an optional server that failed beside a required one that failed is unready, and beside a
/// required one still connecting it is ready.
#[test]
fn any_required_server_that_failed_among_others_makes_the_instance_unready() {
    let server = |name: &str, required: bool| meka_runtime::view::McpServerView {
        name: name.to_string(),
        transport: "stdio",
        required,
        disabled: false,
        permission: None,
        command: None,
        args: None,
        url: None,
    };
    let connection = |name: &str, state: ServerState| meka_runtime::doors::McpServer {
        name: name.to_string(),
        state: Some(state),
        protocol_version: None,
    };
    let servers = [server("ida", false), server("bridge", true)];
    assert!(
        any_server_blocks_turns(&servers, &[
            connection("ida", failed_state()),
            connection("bridge", failed_state()),
        ]),
        "a required server that failed beside an optional one that failed blocks turns"
    );
    assert!(
        !any_server_blocks_turns(&servers, &[
            connection("ida", failed_state()),
            connection("bridge", ServerState::Pending),
        ]),
        "an optional server that failed beside a required one still connecting blocks nothing"
    );
}
