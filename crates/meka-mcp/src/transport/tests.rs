use std::ffi::OsStr;

use super::*;

fn http_server(name: &str) -> McpServerConfig {
    // Parsed rather than constructed field-by-field, so a field added to `McpServerConfig`
    // does not silently make this fixture unrepresentative of what a user actually writes.
    let toml =
        format!("name = \"{name}\"\ntransport = \"http\"\nurl = \"https://api.example.com/mcp\"\n");
    toml::from_str(&toml).expect("the fixture parses")
}

/// The one place a stored bearer becomes a request header. Everything upstream of here can be
/// right and the server still sees no `Authorization` if this drops it.
#[tokio::test]
async fn a_stored_bearer_becomes_the_authorization_header() {
    let config = build_http_transport_config(
        "api",
        &http_server("api"),
        Some("bearer-not-a-real-token"),
        None,
    )
    .await
    .expect("builds");

    assert_eq!(&*config.uri, "https://api.example.com/mcp");
    assert_eq!(
        config.auth_header.as_deref(),
        Some("bearer-not-a-real-token")
    );
}

/// A server that authenticates through a flow has no stored bearer, and must send no
/// `Authorization` of its own: rmcp's auth layer sets that header itself.
#[tokio::test]
async fn no_bearer_means_no_authorization_header() {
    let config = build_http_transport_config("api", &http_server("api"), None, None)
        .await
        .expect("builds");
    assert!(config.auth_header.is_none());
}

/// The bearer and `headers` are separate inputs and both have to survive.
#[tokio::test]
async fn a_bearer_and_custom_headers_coexist() {
    let mut server = http_server("api");
    server.headers = Some(
        [("X-Tenant-Id".to_string(), "acme".to_string())]
            .into_iter()
            .collect(),
    );

    let config = build_http_transport_config("api", &server, Some("bearer-not-a-real-token"), None)
        .await
        .expect("builds");

    assert_eq!(
        config.auth_header.as_deref(),
        Some("bearer-not-a-real-token")
    );
    assert_eq!(
        config
            .custom_headers
            .get(&reqwest::header::HeaderName::from_static("x-tenant-id"))
            .and_then(|value| value.to_str().ok()),
        Some("acme")
    );
}

#[test]
fn parse_header_lines_basic() {
    let map = parse_header_lines("X-Token: abc\nX-Env: prod\n").expect("parses");
    assert_eq!(map.get("X-Token").map(String::as_str), Some("abc"));
    assert_eq!(map.get("X-Env").map(String::as_str), Some("prod"));
}

#[test]
fn parse_header_lines_skips_blank_and_comment_lines() {
    let map = parse_header_lines("# a comment\n\n  \nX-Real: yes\n").expect("parses");
    assert_eq!(map.len(), 1);
    assert_eq!(map.get("X-Real").map(String::as_str), Some("yes"));
}

#[test]
fn parse_header_lines_trims_surrounding_whitespace() {
    let map = parse_header_lines("  Name  :   value with spaces  \n").expect("parses");
    assert_eq!(
        map.get("Name").map(String::as_str),
        Some("value with spaces")
    );
}

#[test]
fn parse_header_lines_value_may_contain_colons() {
    // Only the first ':' separates; URL values must survive intact.
    let map = parse_header_lines("Location: https://example.com/x\n").expect("parses");
    assert_eq!(
        map.get("Location").map(String::as_str),
        Some("https://example.com/x")
    );
}

/// `headers_helper` is found beside `config.toml` or where an absolute path says, and a bare
/// name is not searched on `PATH`: a helper that runs whatever the launch directory or the
/// path holds under that name is a persistence primitive.
#[cfg(unix)]
#[tokio::test]
async fn the_headers_helper_is_found_beside_the_config_and_nowhere_else() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("helper.sh");
    std::fs::write(&script, "#!/bin/sh\nprintf 'X-Test: found\\n'\n").expect("write");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let config_dir = Some(dir.path());
    let beside = run_headers_helper("s", "http://example.test", "helper.sh", config_dir).await;
    let absolute = run_headers_helper(
        "s",
        "http://example.test",
        &script.to_string_lossy(),
        config_dir,
    )
    .await;
    let bare = run_headers_helper("s", "http://example.test", "sh", config_dir).await;

    for (how, headers) in [("beside the config", beside), ("absolute", absolute)] {
        assert_eq!(
            headers.expect(how).get("X-Test").map(String::as_str),
            Some("found"),
            "{how}"
        );
    }
    let error = bare
        .expect_err("a bare name is not searched on PATH")
        .to_string();
    assert!(error.contains("is not a file"), "{error}");
}

/// A helper that writes more than a pipe holds, to stderr here, is read while it runs rather
/// than left blocked on the write until the timeout kills it.
#[cfg(unix)]
#[tokio::test]
async fn a_chatty_headers_helper_still_finishes() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("helper.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nhead -c 262144 /dev/zero | tr '\\0' x >&2\nprintf 'X-Test: found\\n'\n",
    )
    .expect("write");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let started = std::time::Instant::now();
    let headers = run_headers_helper("s", "http://example.test", &script.to_string_lossy(), None)
        .await
        .expect("the helper's headers");
    assert_eq!(headers.get("X-Test").map(String::as_str), Some("found"));
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

/// A helper that exits having started something that keeps its stdout open still answers
/// within its budget, with what it printed: the connect is not held until whatever it left
/// behind lets go of the pipe.
#[cfg(unix)]
#[tokio::test]
async fn a_helper_that_leaves_its_stdout_held_still_answers() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("helper.sh");
    let held_by = dir.path().join("held-by");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf 'X-Test: found\\n'\nsleep 30 &\necho $! > '{}'\n",
            held_by.display()
        ),
    )
    .expect("write");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).expect("chmod");

    let answered = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        run_headers_helper("s", "http://example.test", &script.to_string_lossy(), None),
    )
    .await;
    // The `sleep` outlives a helper that exited on its own, so it is ended here, by the pid it
    // wrote, rather than left for its 30 seconds.
    let pid: libc::pid_t = std::fs::read_to_string(&held_by)
        .expect("the helper wrote the pid")
        .trim()
        .parse()
        .expect("a pid");
    // SAFETY: `kill(2)` has no preconditions.
    unsafe { libc::kill(pid, libc::SIGKILL) };

    let headers = answered
        .expect("the helper answers within its budget")
        .expect("the helper's headers");
    assert_eq!(headers.get("X-Test").map(String::as_str), Some("found"));
}

#[test]
fn parse_header_lines_rejects_missing_separator() {
    let err = parse_header_lines("Valid: ok\nbroken line\n").expect_err("must fail");
    assert!(err.contains("line 2"), "error should cite line 2: {err}");
}

#[test]
fn build_stdio_command_passes_through_program_and_args() {
    let args = vec!["--flag".to_string(), "value".to_string()];
    let cmd = build_stdio_command("my-server", &args);
    let std_cmd = cmd.as_std();
    assert_eq!(std_cmd.get_program(), OsStr::new("my-server"));
    let collected: Vec<_> = std_cmd.get_args().collect();
    assert_eq!(collected, vec![OsStr::new("--flag"), OsStr::new("value")]);
}

#[cfg(windows)]
#[test]
fn build_stdio_command_wraps_npx_in_cmd_shim() {
    let args = vec!["my-pkg".to_string()];
    let cmd = build_stdio_command("npx", &args);
    let std_cmd = cmd.as_std();
    assert_eq!(std_cmd.get_program(), OsStr::new("cmd"));
    let collected: Vec<_> = std_cmd.get_args().collect();
    assert_eq!(collected, vec![
        OsStr::new("/c"),
        OsStr::new("npx"),
        OsStr::new("my-pkg")
    ]);
}
