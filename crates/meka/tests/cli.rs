// Most of these run a turn against the scripted provider, which a release build has only with
// `mock-provider`; without it there is nothing to run.
#![cfg(any(debug_assertions, feature = "mock-provider"))]
// See the matching allow in `tests/acp.rs` for the rationale: integration tests panic on failure
// by design.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "tests panic on failure by design, and indexing a JSON document is the readable form"
)]

//! End-to-end CLI smoke tests. These shell out to the built `meka` binary
//! (`env!("CARGO_BIN_EXE_meka")`) so they exercise the same entry point users hit on the command
//! line. They cover surface-level invariants that unit tests can't reach: argument-parser wiring,
//! `--help` output, and the exit status of trivial subcommands.

use std::process::Command;

#[path = "harness/support.rs"]
mod support;

use support::{Install, meka};

/// What an MCP endpoint that wants OAuth answers to an unauthenticated request: the shape
/// `crates/meka-mcp/src/auth.rs` classifies as `AuthRequired`.
const AUTH_CHALLENGE: &str = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"mcp\"\r\nContent-Length: \
     0\r\n\r\n";

/// A local stand-in for a server that wants OAuth. The MCP endpoint itself answers the probe with
/// a challenge; every other path (the OAuth discovery documents) is held open, so a login that
/// starts against it parks in discovery instead of failing, which is what lets a test interrupt it.
fn spawn_auth_required_mcp() -> String {
    let port = support::spawn_http_listener(|request| {
        if request.path.starts_with("/mcp") {
            AUTH_CHALLENGE.to_string()
        } else {
            std::thread::sleep(std::time::Duration::from_secs(60));
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string()
        }
    });
    format!("http://127.0.0.1:{port}/mcp")
}

#[test]
fn version_flag_prints_version_and_exits_zero() {
    let output = meka()
        .arg("--version")
        .output()
        .expect("failed to spawn Meka");
    assert!(
        output.status.success(),
        "meka --version exited non-zero: {:?}",
        output.status
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("Meka "),
        "expected version output to start with 'Meka ', got: {stdout}"
    );
}

#[test]
fn help_flag_lists_subcommands() {
    let output = meka().arg("--help").output().expect("failed to spawn Meka");
    assert!(output.status.success(), "meka --help exited non-zero");
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in ["account", "profile", "session", "recall", "mcp", "acp"] {
        assert!(
            stdout.contains(expected),
            "--help output missing subcommand '{expected}':\n{stdout}"
        );
    }
}

#[test]
fn session_subcommand_help_lists_actions() {
    let output = meka()
        .args(["session", "--help"])
        .output()
        .expect("failed to spawn Meka");
    assert!(
        output.status.success(),
        "meka session --help exited non-zero"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in ["list", "export", "remove"] {
        assert!(
            stdout.contains(expected),
            "session --help missing action '{expected}':\n{stdout}"
        );
    }
}

#[test]
fn recall_subcommand_help_lists_actions() {
    let output = meka()
        .args(["recall", "--help"])
        .output()
        .expect("failed to spawn Meka");
    assert!(
        output.status.success(),
        "meka recall --help exited non-zero"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in ["list", "clear"] {
        assert!(
            stdout.contains(expected),
            "recall --help missing action '{expected}':\n{stdout}"
        );
    }
}

#[test]
fn acp_subcommand_help_describes_protocol() {
    // Verifies the `acp` subcommand is wired up. Full JSON-RPC handshake coverage lives in
    // `tests/acp.rs` against the mock-provider build; this smoke test stops at `--help`.
    let output = meka()
        .args(["acp", "--help"])
        .output()
        .expect("failed to spawn meka acp --help");
    assert!(
        output.status.success(),
        "meka acp --help exited non-zero: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("ACP")
            || stdout.contains("Agent Client Protocol")
            || stdout.contains("stdio"),
        "meka acp --help should mention the protocol or transport:\n{stdout}",
    );
}

#[test]
fn unknown_subcommand_exits_nonzero() {
    let output = meka()
        .arg("--definitely-not-a-flag")
        .output()
        .expect("failed to spawn Meka");
    assert!(
        !output.status.success(),
        "Meka accepted an unknown flag without erroring"
    );
}

/// Run `meka` against `install` to completion, with the mock provider off. The callers here that
/// reach a provider at all are reading how a real one fails to build (no credential, no profile),
/// which a scripted answer would hide.
fn run_isolated(install: &Install, args: &[&str]) -> std::process::Output {
    install
        .meka(args)
        .env("MEKA_MOCK_PROVIDER", "0")
        .output()
        .unwrap_or_else(|err| panic!("failed to spawn meka {args:?}: {err}"))
}

/// `Conversation::rewind(0)` returns `None` unconditionally, so without an explicit guard the
/// caller reports it as the session having "fewer than 0 turn(s)". Rejected before the session is
/// even looked up, which is why a nonexistent id still produces the argument error. The HTTP
/// surface already answers 422 here (`rewind_rejects_zero_turns` in `tests/serve.rs`); this keeps
/// the CLI in step.
#[test]
fn session_rewind_rejects_zero_turns_without_describing_the_conversation() {
    let install = Install::new();
    let id = "00000000-0000-4000-8000-000000000000";
    let output = run_isolated(&install, &["session", "rewind", id, "-n", "0"]);
    assert!(
        !output.status.success(),
        "-n 0 must fail, got: {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("`-n` must be 1 or more"),
        "expected the argument to be blamed, got: {stderr}"
    );
    assert!(
        !stderr.contains("fewer than 0"),
        "must not describe the conversation as having fewer than 0 turns: {stderr}"
    );
}

/// A full id that names no session is refused by every `meka session` door in the one sentence
/// `MekaError::SessionNotFound` renders, and the refusal reaches the exit code.
#[test]
fn a_session_id_that_names_nothing_is_refused_by_name_on_every_door() {
    let install = Install::new();
    let id = "00000000-0000-4000-8000-000000000000";
    for arguments in [
        vec!["session", "show", id],
        vec!["session", "export", id, "-o", "-"],
        vec!["session", "rewind", id, "-n", "1"],
        vec!["session", "fork", id],
        vec!["session", "remove", id],
    ] {
        let output = run_isolated(&install, &arguments);
        assert!(
            !output.status.success(),
            "{arguments:?} must fail on an id that is not there, got: {:?}",
            output.status
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!("session '{id}' not found")),
            "{arguments:?} must name the missing session, got: {stderr}"
        );
    }
}

#[test]
fn mcp_list_with_empty_config_prints_no_servers_and_exits_zero() {
    let install = Install::new();
    let output = run_isolated(&install, &["mcp", "list"]);
    assert!(
        output.status.success(),
        "meka mcp list exited non-zero: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    // The empty case is a status note, not the data a script asked for, so it goes to stderr and
    // stdout stays clean enough to pipe.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("No MCP servers."),
        "expected 'No MCP servers.' on stderr, got: {stderr}"
    );
    assert!(
        stdout.trim().is_empty(),
        "stdout must carry no placeholder row, got: {stdout}"
    );
}

/// The `agent_*` family is four rows on stdout like everything else, read from
/// `agent_tool_catalog`: the listing builds a real registry, and those tools carry an `Arc<dyn
/// Provider>` it has no credential for, so without that catalog they would be a sentence on stderr.
/// This is the wiring the unit tests in `crates/meka-tools/src/subagent.rs` cannot see.
#[test]
fn tool_list_puts_the_agent_family_in_the_table() {
    let install = Install::new();
    let output = run_isolated(&install, &["tool", "list"]);
    assert!(
        output.status.success(),
        "meka tool list exited non-zero: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for name in [
        "agent_spawn",
        "agent_list",
        "agent_followup",
        "agent_delete",
    ] {
        let row = stdout
            .lines()
            .find(|line| line.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("'{name}' must have a row, got:\n{stdout}"));
        assert!(
            row.contains("enabled"),
            "'{name}' must read as enabled by default, got: {row}"
        );
    }
    // Sorted with the rest rather than appended, so the family arrives as one block at the top.
    let names: Vec<&str> = stdout
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "the table must stay sorted by name");
}

/// Denying `agent_spawn` takes the three lifecycle tools with it, so all four have to read as
/// disabled. Listing `agent_list` as enabled here would describe a session nobody can have.
#[test]
fn tool_list_reports_the_whole_agent_family_as_denied_with_agent_spawn() {
    let install = Install::new();
    let config_dir = install.config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "[tools]\ndisabled_tools = [\"agent_spawn\"]\n",
    )
    .expect("write config.toml");
    let output = run_isolated(&install, &["tool", "list"]);
    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    for name in [
        "agent_spawn",
        "agent_list",
        "agent_followup",
        "agent_delete",
    ] {
        let row = stdout
            .lines()
            .find(|line| line.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("'{name}' must have a row, got:\n{stdout}"));
        assert!(
            row.contains("disabled"),
            "'{name}' goes with agent_spawn, got: {row}"
        );
    }
}

/// `[subagents].max_depth = 0` is the documented way to turn delegation off, and the listing
/// says so on each of the family's rows.
#[test]
fn tool_list_reports_the_agent_family_as_denied_at_depth_zero() {
    let install = Install::new();
    let config_dir = install.config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "[subagents]\nmax_depth = 0\n",
    )
    .expect("write config.toml");
    let output = run_isolated(&install, &["tool", "list"]);
    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    for name in [
        "agent_spawn",
        "agent_list",
        "agent_followup",
        "agent_delete",
    ] {
        let row = stdout
            .lines()
            .find(|line| line.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("'{name}' must have a row, got:\n{stdout}"));
        assert!(
            row.contains("disabled"),
            "'{name}' needs a depth budget, got: {row}"
        );
    }
}

/// `[permissions].network = "none"` withholds `web_fetch` from every session, and the listing says
/// so the way it does for the agent family: the row stays, marked disabled.
#[test]
fn tool_list_reports_web_fetch_as_disabled_under_network_none() {
    let install = Install::new();
    let config_dir = install.config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "[permissions]\nnetwork = \"none\"\n",
    )
    .expect("write config.toml");
    let output = run_isolated(&install, &["tool", "list"]);
    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let row = |name: &str| {
        stdout
            .lines()
            .find(|line| line.starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("'{name}' must have a row, got:\n{stdout}"))
            .to_string()
    };
    assert!(
        row("web_fetch").contains("disabled"),
        "{}",
        row("web_fetch")
    );
    assert!(row("file_read").contains("enabled"), "{}", row("file_read"));
}

#[test]
fn mcp_add_http_positional_url_persists_server() {
    // Notion-style happy path: positional URL, transport auto-detected from the URL scheme, no
    // --url flag required. `--no-login` keeps the test hermetic; we just want to confirm `add`
    // wrote the entry, not that we can drive an end-to-end OAuth flow.
    let install = Install::new();
    let output = run_isolated(&install, &[
        "mcp",
        "add",
        "notion",
        "https://mcp.notion.com/mcp",
        "--no-login",
    ]);
    assert!(
        output.status.success(),
        "meka mcp add failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let list = run_isolated(&install, &["mcp", "list"]);
    assert!(list.status.success());
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(
        stdout.contains("notion") && stdout.contains("https://mcp.notion.com/mcp"),
        "mcp list should show the added server: {stdout}"
    );
}

#[test]
fn mcp_add_stdio_positional_command_and_args() {
    let install = Install::new();
    let output = run_isolated(&install, &[
        "mcp",
        "add",
        "pg",
        "npx",
        "-y",
        "@modelcontextprotocol/server-postgres",
    ]);
    assert!(
        output.status.success(),
        "stdio add should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let get = run_isolated(&install, &["mcp", "get", "pg"]);
    let stdout = String::from_utf8_lossy(&get.stdout);
    assert!(stdout.contains("transport:   stdio"), "{}", stdout);
    assert!(stdout.contains("npx"), "{}", stdout);
    assert!(
        stdout.contains("@modelcontextprotocol/server-postgres"),
        "{}",
        stdout
    );
}

#[test]
fn mcp_disable_sets_disabled_flag() {
    let install = Install::new();
    let add = run_isolated(&install, &["mcp", "add", "flaky", "npx", "-y", "mcp-flaky"]);
    assert!(
        add.status.success(),
        "add: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    let disable = run_isolated(&install, &["mcp", "disable", "flaky"]);
    assert!(
        disable.status.success(),
        "disable: {}",
        String::from_utf8_lossy(&disable.stderr)
    );

    let config_path = install.config_dir().join("config.toml");
    let toml_text = std::fs::read_to_string(&config_path).expect("read config");
    assert!(
        toml_text.contains("disabled = true"),
        "expected disabled = true in config, got:\n{toml_text}"
    );

    let enable = run_isolated(&install, &["mcp", "enable", "flaky"]);
    assert!(
        enable.status.success(),
        "enable: {}",
        String::from_utf8_lossy(&enable.stderr)
    );
    let toml_text = std::fs::read_to_string(&config_path).expect("read config");
    assert!(
        !toml_text.contains("disabled = true"),
        "disabled flag should be cleared, got:\n{toml_text}"
    );
}

#[test]
fn mcp_add_with_disabled_flag_persists() {
    let install = Install::new();
    let output = run_isolated(&install, &[
        "mcp",
        "add",
        "staging",
        "https://mcp.example.com/mcp",
        "--no-login",
        "--disabled",
    ]);
    assert!(
        output.status.success(),
        "add --disabled: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config_path = install.config_dir().join("config.toml");
    let toml_text = std::fs::read_to_string(&config_path).expect("read config");
    assert!(
        toml_text.contains("disabled = true"),
        "expected disabled = true from --disabled flag, got:\n{toml_text}"
    );
}

#[test]
fn mcp_add_http_without_url_fails() {
    let install = Install::new();
    let output = run_isolated(&install, &["mcp", "add", "broken", "--transport", "http"]);
    assert!(
        !output.status.success(),
        "http without URL must be rejected, stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("http transport needs a URL") || stderr.contains("URL"),
        "error should mention URL: {stderr}"
    );
}

#[test]
fn mcp_add_no_login_prints_skip_hint_when_probe_says_auth_required() {
    // The probe classifies a 401 with a bearer challenge as AuthRequired; `--no-login` must surface
    // the "run `meka mcp login` later" hint rather than entering the OAuth flow. The hint goes to
    // tracing at info level; default filter is `warn`, so we pass `-v` to lift the floor and read
    // the message from stderr. A local listener rather than a real endpoint, so the suite passes
    // with the network unplugged.
    let install = Install::new();
    let url = spawn_auth_required_mcp();
    let output = run_isolated(&install, &[
        "-v",
        "mcp",
        "add",
        "notion",
        &url,
        "--no-login",
    ]);
    assert!(
        output.status.success(),
        "mcp add should succeed even when probe says auth required: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("skipping auto-login"),
        "expected skip hint in stderr, got: {stderr}"
    );
    assert!(
        stderr.contains("meka mcp login notion"),
        "expected follow-up command in stderr, got: {stderr}"
    );
}

/// `meka mcp add --disabled` adds a server that wants authorization without logging in to it:
/// no login connects a disabled server, so one run here could only fail and take the entry back
/// out.
#[test]
fn mcp_add_disabled_runs_no_login() {
    let install = Install::new();
    let url = spawn_auth_required_mcp();
    let output = run_isolated(&install, &["mcp", "add", "later", &url, "--disabled"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let written = std::fs::read_to_string(install.config_dir().join("config.toml")).expect("read");
    assert!(
        written.contains("name = \"later\"") && written.contains("disabled = true"),
        "{written}"
    );
}

/// A key an MCP server's `url` takes from the environment, which `config.toml` expands there so
/// the file never holds it, stays out of the log when `meka mcp add`'s probe cannot reach the
/// server: what the probe says of its failure names the server and no URL's query.
#[test]
fn an_unreachable_probe_of_mcp_add_does_not_log_the_key_its_url_expands() {
    let install = Install::new();
    let output = install
        .meka(&[
            "mcp",
            "add",
            "keyed",
            "http://127.0.0.1:1/mcp?api_key=${PROBE_KEY}",
        ])
        .env("PROBE_KEY", "the-probe-key-value")
        .output()
        .expect("run Meka");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("127.0.0.1:1/mcp"),
        "the probe's failure is said: {stderr}"
    );
    assert!(
        !stderr.contains("the-probe-key-value"),
        "the expanded key reached stderr: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn mcp_add_rollback_on_sigint_during_auto_login() {
    // Reproduces the "user hits Ctrl-C while the OAuth flow is waiting for the browser callback"
    // scenario: start `meka mcp add` without --no-login against a server that requires auth, wait
    // until the auto-login is clearly in progress, send SIGINT, then confirm nothing remains in
    // config.toml.
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
    };

    let install = Install::new();
    let url = spawn_auth_required_mcp();
    // `-v` so the `running OAuth authorization` info log is visible; we use it as the
    // "auto-login has started" signal before sending SIGINT.
    let mut child = install
        .meka(&["-v", "mcp", "add", "notion", &url])
        // Decouple stdin from the test harness so the paste-mode read doesn't hang waiting on a
        // terminal that isn't there.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn meka mcp add");

    // Wait until we've seen the "running OAuth authorization" line so we know the child is past the
    // write + probe and is inside the SIGINT-covered post-persist section. The signpost is on
    // stderr (via tracing), not stdout. We drain into `captured` so the subsequent rollback log
    // lines are preserved across the SIGINT for the final assertion.
    let stderr = child.stderr.take().expect("child stderr");
    let mut reader = BufReader::new(stderr);
    let mut captured = String::new();
    let mut saw_running_line = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                captured.push_str(&line);
                if line.contains("running OAuth authorization") {
                    saw_running_line = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    assert!(
        saw_running_line,
        "child never reached the auto-login stage within 15s; stderr so far:\n{captured}"
    );

    // Send SIGINT to the child, same signal a user gets from Ctrl-C.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }

    // Drain the rest of stderr until the child exits so we can assert on the rollback log lines.
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => captured.push_str(&line),
            Err(_) => break,
        }
    }

    let status = child.wait().expect("wait on Meka");
    assert!(
        !status.success(),
        "Meka should exit non-zero after SIGINT during auto-login"
    );
    assert!(
        captured.contains("interrupted") && captured.contains("rolling back"),
        "expected interrupted/rollback message in stderr, got:\n{captured}"
    );

    // Verify the entry was rolled out of config.toml.
    let config_path = install.config_dir().join("config.toml");
    let config_contents = std::fs::read_to_string(&config_path).unwrap_or_default();
    assert!(
        !config_contents.contains("notion"),
        "rolled-back entry must not remain in config.toml; got:\n{config_contents}"
    );
}

#[test]
fn mcp_add_tool_filter_and_permission_flags_round_trip() {
    // --allow-tool, --disable-tool, and --tool-permission should land as allowed_tools,
    // disabled_tools, and a [tool_permissions] sub- table on the server entry in config.toml. We
    // also validate one parse error so the flag is actually enforced at add time.
    let install = Install::new();

    // Rejection path: missing '=' in --tool-permission.
    let bad = run_isolated(&install, &[
        "mcp",
        "add",
        "broken",
        "https://mcp.example.com/mcp",
        "--no-login",
        "--tool-permission",
        "just-a-name",
    ]);
    assert!(
        !bad.status.success(),
        "bad --tool-permission should reject: {}",
        String::from_utf8_lossy(&bad.stdout)
    );

    // Happy path: all three fields populate correctly.
    let output = run_isolated(&install, &[
        "mcp",
        "add",
        "notion",
        "https://mcp.notion.com/mcp",
        "--no-login",
        "--allow-tool",
        "notion-search",
        "--allow-tool",
        "notion-fetch",
        "--disable-tool",
        "notion-delete-pages",
        "--tool-permission",
        "notion-create-pages=unrestricted",
        "--tool-permission",
        "notion-update-page=unrestricted",
        "--eager-load-tool",
        "notion-search",
        "--deferral",
        "eager",
    ]);
    assert!(
        output.status.success(),
        "mcp add should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config_path = install.config_dir().join("config.toml");
    let contents = std::fs::read_to_string(&config_path).expect("read config");
    // Check the allow/block arrays and the nested permissions table.
    assert!(
        contents.contains("allowed_tools"),
        "config missing allowed_tools:\n{contents}"
    );
    assert!(
        contents.contains("notion-search") && contents.contains("notion-fetch"),
        "allowed_tools entries missing:\n{contents}"
    );
    assert!(
        contents.contains("disabled_tools") && contents.contains("notion-delete-pages"),
        "disabled_tools missing:\n{contents}"
    );
    // A flag that reached the parser and not the file would be accepted, reported as a success,
    // and dropped, so every session would pay the `tool_load` round trip it is meant to skip.
    assert!(
        contents.contains("eager_load_tools"),
        "eager_load_tools missing:\n{contents}"
    );
    assert!(
        contents.contains("deferral = \"eager\""),
        "deferral missing:\n{contents}"
    );
    assert!(
        contents.contains("tool_permissions"),
        "config missing [tool_permissions]:\n{contents}"
    );
    assert!(
        contents.contains("notion-create-pages")
            && contents.contains("notion-update-page")
            && contents.contains("unrestricted"),
        "tool_permissions entries missing:\n{contents}"
    );
}

#[test]
fn mcp_add_oauth_writes_auth_block() {
    let install = Install::new();
    let output = run_isolated(&install, &[
        "mcp",
        "add",
        "notion",
        "https://mcp.notion.com/mcp",
        "--auth",
        "oauth",
        "--scope",
        "read",
        "--scope",
        "write",
        "--no-login",
    ]);
    assert!(
        output.status.success(),
        "oauth add should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Read back the config.toml we wrote.
    let config_path = install.config_dir().join("config.toml");
    let contents = std::fs::read_to_string(&config_path).expect("read config");
    assert!(contents.contains("type = \"oauth\""), "{}", contents);
    assert!(contents.contains("read"), "{}", contents);
    assert!(contents.contains("write"), "{}", contents);
}

/// Meka run with `secret` piped to it and the pipe closed after, as a `--…-stdin` flag reads one.
fn run_with_piped_secret(install: &Install, args: &[&str], secret: &str) -> std::process::Output {
    use std::io::Write as _;

    let mut child = install
        .meka(args)
        .env("MEKA_MOCK_PROVIDER", "0")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(format!("{secret}\n").as_bytes())
        .expect("write the secret");
    child.wait_with_output().expect("Meka")
}

/// A secret piped to `meka mcp add` under its `--…-stdin` flag is stored for the server it adds,
/// under the kind the flag names. A bearer token needs no login; a client secret is the input of
/// one, which `--no-login` leaves for later.
#[test]
fn mcp_add_stores_the_secret_piped_to_it_under_its_own_kind() {
    let install = Install::new();
    for (name, flags, kind) in [
        ("bear", &["--auth-token-stdin"][..], "bearer token"),
        (
            "conf",
            &["--auth", "oauth", "--client-secret-stdin", "--no-login"],
            "client secret",
        ),
    ] {
        let args = [&["mcp", "add", name, "http://127.0.0.1:9/mcp"], flags].concat();
        let added = run_with_piped_secret(&install, &args, "piped-secret");
        let stderr = String::from_utf8_lossy(&added.stderr);
        assert!(added.status.success(), "{args:?}: {stderr}");
        assert_eq!(support::mcp_credentials(&install, name), [kind], "{args:?}");
    }
    let written = std::fs::read_to_string(install.config_dir().join("config.toml")).expect("read");
    assert!(!written.contains("piped-secret"), "{written}");
}

/// A secret `meka mcp login` or `meka mcp add` would refuse is refused ahead of the read: the
/// command ends with its stdin still open and nothing written to it, where one that read first
/// would wait on the pipe for a secret it has no use for.
#[test]
fn an_mcp_secret_is_refused_before_stdin_is_read() {
    let install = Install::new();
    install.write_config(
        "[[mcp.servers]]\nname = \"flow\"\ntransport = \"http\"\nurl = \
         \"http://127.0.0.1:9/mcp\"\n\n[mcp.servers.auth]\ntype = \"oauth\"\n",
    );
    for (args, refusal) in [
        (
            &["mcp", "login", "flow", "--auth-token-stdin"][..],
            "authenticates through its `[auth]` block",
        ),
        (
            &["mcp", "login", "absent", "--auth-token-stdin"],
            "no MCP server named 'absent'",
        ),
        (
            &[
                "mcp",
                "add",
                "flow",
                "http://127.0.0.1:9/mcp",
                "--auth-token-stdin",
            ],
            "server 'flow' already exists",
        ),
    ] {
        let mut child = install
            .meka(args)
            .env("MEKA_MOCK_PROVIDER", "0")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn Meka");
        // Held open and never written to, until the child has ended on its own.
        let held = child.stdin.take().expect("stdin");
        let mut status = None;
        support::wait_until(
            "the refusal, with stdin still open",
            std::time::Duration::from_secs(60),
            || {
                status = child.try_wait().expect("poll the child");
                status.is_some()
            },
        );
        drop(held);
        let output = child.wait_with_output().expect("Meka");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!status.expect("ended").success(), "{args:?}: {stderr}");
        assert!(stderr.contains(refusal), "{args:?}: {stderr}");
    }
    assert!(support::mcp_credentials(&install, "flow").is_empty());
}

/// With no flag and nobody at a terminal, `meka mcp login` asks nothing: a server with a stored
/// bearer is refused with the command that drops it, and one that states no way to log in is
/// taken through OAuth.
#[test]
fn mcp_login_with_no_flag_asks_nobody_where_stdin_is_not_a_terminal() {
    let install = Install::new();
    install.write_config(
        "[[mcp.servers]]\nname = \"held\"\ntransport = \"http\"\nurl = \
         \"http://127.0.0.1:9/mcp\"\n\n[[mcp.servers]]\nname = \"bare\"\ntransport = \
         \"http\"\nurl = \"http://127.0.0.1:9/mcp\"\n",
    );
    let stored = run_with_piped_secret(
        &install,
        &["mcp", "login", "held", "--auth-token-stdin"],
        "piped-secret",
    );
    assert!(
        stored.status.success(),
        "{}",
        String::from_utf8_lossy(&stored.stderr)
    );

    let refused = run_isolated(&install, &["mcp", "login", "held"]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{stderr}");
    assert!(stderr.contains("`meka mcp logout held`"), "{stderr}");
    assert!(!stderr.contains("Enter your"), "{stderr}");

    let flow = run_isolated(&install, &["-v", "mcp", "login", "bare"]);
    let stderr = String::from_utf8_lossy(&flow.stderr);
    assert!(!flow.status.success(), "{stderr}");
    assert!(stderr.contains("assuming OAuth"), "{stderr}");
    assert!(!stderr.contains("Log in with:"), "{stderr}");
    assert!(support::mcp_credentials(&install, "bare").is_empty());
}

/// `meka skill remove` must wait on the store lock, like every other skill door.
///
/// Going around `delete_skill` with its own `remove_dir_all` would complete in 70 ms against a lock
/// every other door waits on, able to delete a skill directory while a `skill_write` or `PUT
/// /v1/skills` is composing and renaming `SKILL.md` inside it.
#[test]
fn skill_remove_waits_for_a_store_lock_another_process_holds() {
    let install = Install::new();
    let skills = install.config_dir().join("skills");
    std::fs::create_dir_all(skills.join("victim")).expect("skill dir");
    std::fs::write(
        skills.join("victim").join("SKILL.md"),
        "---\nname: victim\ndescription: a skill\n---\nbody\n",
    )
    .expect("seed");

    // Hold the lock the way another Meka would: the store root itself, or on Windows the sidecar
    // that `LockFileEx` needs because it refuses a directory handle.
    #[cfg(unix)]
    let lock_file = std::fs::File::open(&skills).expect("open the store root");
    #[cfg(windows)]
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(skills.join(".meka-store.lock"))
        .expect("open the store lock");
    lock_file.lock().expect("hold the store lock");

    let mut blocked = install
        .meka(&["skill", "remove", "victim"])
        .env("RUST_LOG", "meka_base::skills=debug")
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn meka skill remove");
    // The remove says it is taking the store's lock as it asks for it, and from then on waits on
    // this test's hold.
    let mut said = support::TimedLines::spawn(blocked.stderr.take().expect("stderr"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut transcript = String::new();
    while !transcript.contains("taking the skill store's lock") {
        let line = said.next_line(deadline).unwrap_or_else(|| {
            panic!("the remove ended or went quiet before it asked for the lock: {transcript}")
        });
        transcript.push_str(&line);
    }
    assert!(
        blocked.try_wait().expect("try_wait").is_none(),
        "the delete must wait for the lock this test is holding"
    );
    assert!(
        skills.join("victim").join("SKILL.md").exists(),
        "and must not have removed anything yet"
    );

    drop(lock_file);
    assert!(blocked.wait().expect("wait").success(), "then it completes");
    assert!(!skills.join("victim").exists(), "and the skill is gone");
}

/// Run `meka` isolated, with a config file, and a prompt that will fail on the missing provider.
///
/// The prompt is what forces full config resolution: `session list` and friends short-circuit
/// before `ResolvedConfig::resolve` runs, so a flag that only affects the resolved config is
/// unobservable through them. Failing on "no provider profiles configured" is the expected end of
/// every call here; what the tests read is what was warned on the way there.
fn resolve_config(install: &Install, config: &str, args: &[&str]) -> std::process::Output {
    if !config.is_empty() {
        install.write_config(config);
    }
    // The mock would answer the prompt; the failure to build a real provider is where these runs
    // are meant to end.
    install
        .meka(args)
        .args(["-p", "hi"])
        .env("MEKA_MOCK_PROVIDER", "0")
        .output()
        .unwrap_or_else(|err| panic!("failed to spawn meka {args:?}: {err}"))
}

/// A level Meka does not have fails at every door it can be spelled at, and never resolves quietly.
///
/// `Permission` is read as a grant *and* as a requirement, so a surface that quietly mapped an
/// unknown string onto some level would admit tools at authority nobody chose. The value of
/// refusing depends entirely on every surface doing it, rather than one of them keeping a private
/// table.
#[test]
fn a_level_meka_does_not_have_is_refused_at_the_flag_and_in_the_config_file() {
    let install = Install::new();

    let flag = run_isolated(&install, &["--permission", "elevated", "session", "list"]);
    assert!(!flag.status.success(), "an unknown level must not start");
    let stderr = String::from_utf8_lossy(&flag.stderr);
    assert!(
        stderr.contains("workspace") && stderr.contains("unrestricted"),
        "the refusal has to list the levels Meka does have: {stderr}"
    );

    // The file is refused where it is parsed, the way an unknown key is, rather than warned about
    // and run at a level the user did not write.
    let file = resolve_config(
        &install,
        "[permissions]\ndefault = \"elevated\"\nenabled = [\"read\", \"elevated\"]\n",
        &[],
    );
    assert!(
        !file.status.success(),
        "a config naming a level Meka does not have must not start"
    );
    let stderr = String::from_utf8_lossy(&file.stderr);
    assert!(
        stderr.contains("elevated") && stderr.contains("unrestricted"),
        "the refusal names the value and the levels Meka does have: {stderr}"
    );
}

/// `workspace` is spellable everywhere the other levels are, and reaches config resolution.
#[test]
fn the_workspace_level_is_accepted_at_the_flag_and_in_the_config_file() {
    let install = Install::new();

    let flag = resolve_config(&install, "", &["--permission", "workspace"]);
    let stderr = String::from_utf8_lossy(&flag.stderr);
    assert!(
        stderr.contains("no profile configured"),
        "resolution must get past the permission flag to the profile: {stderr}"
    );
    assert!(
        !stderr.contains("invalid value"),
        "`workspace` must not be rejected by the parser: {stderr}"
    );

    let file = resolve_config(
        &install,
        "[permissions]\ndefault = \"workspace\"\nenabled = [\"read\", \"workspace\"]\n",
        &[],
    );
    let stderr = String::from_utf8_lossy(&file.stderr);
    assert!(
        !stderr.contains("ignoring invalid"),
        "neither [permissions] key may treat `workspace` as unknown: {stderr}"
    );
}

/// A `MEKA_PERMISSION` that names no level stops the run before it starts, naming the variable and
/// the word, rather than running at the level the file names.
#[test]
fn a_misspelled_meka_permission_refuses_the_run_and_records_no_session() {
    let install = Install::new();
    write_provider_config(&install, "default", &["default"]);
    let refused = scripted_command(&install, &["--oneshot", "-p", "hello"])
        .env("MEKA_PERMISSION", "raed")
        .output()
        .expect("spawn meka");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success(),
        "the run must not start: {stderr}"
    );
    assert!(
        stderr.contains("MEKA_PERMISSION") && stderr.contains("raed"),
        "the refusal names the variable and the word: {stderr}"
    );
    let sessions: i64 = if install.database().exists() {
        store(&install)
            .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
            .expect("count sessions")
    } else {
        0
    };
    assert_eq!(sessions, 0, "a refused run records no session");
}

/// A relative `MEKA_DATA_DIR` or `MEKA_CONFIG_DIR` stops the process before it reads or opens
/// anything, naming the variable: no store is opened at the directory the other variable or the
/// platform names, and none is created under the directory the command was run in.
///
/// Unix only: there the harness's `HOME` and `XDG_*` keep the platform's directories inside the
/// install, so a process that failed to refuse would still touch nothing of the developer's.
#[cfg(unix)]
#[test]
fn a_relative_directory_override_stops_the_process_before_it_opens_a_store() {
    let install = Install::new();
    for variable in ["MEKA_DATA_DIR", "MEKA_CONFIG_DIR"] {
        let output = install
            .meka(&["session", "list"])
            .env(variable, "relative/meka")
            .current_dir(install.work_dir())
            .output()
            .expect("spawn meka");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "{variable}: the command must not run: {stderr}"
        );
        assert!(
            stderr.contains(&format!("`{variable}` must be an absolute path")),
            "{variable}: the refusal names the variable: {stderr}"
        );
    }
    assert!(
        !install.database().exists(),
        "no store was opened in the install's own data directory"
    );
    assert!(
        std::fs::read_dir(install.work_dir())
            .expect("read the work directory")
            .next()
            .is_none(),
        "and nothing was created under the working directory"
    );
}

/// `--additional-workspace-directory` naming a path that does not exist warns, and does not fail
/// the run.
///
/// Both halves matter. A root that cannot be canonicalized is dropped from the boundary by
/// `writable_roots`, so without the warning the user learns about it from a refused write naming a
/// boundary they believed included the path. And a build directory that does not exist *yet* is a
/// legitimate root, so this cannot be an error: the boundary is recomputed on every write.
#[test]
fn an_unresolvable_workspace_directory_warns_without_failing_the_run() {
    let install = Install::new();
    let missing = install.root().join("not-created-yet");
    let output = resolve_config(&install, "", &[
        "--additional-workspace-directory",
        missing.to_str().expect("path"),
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--additional-workspace-directory") && stderr.contains("does not resolve"),
        "an unresolvable root must say so: {stderr}"
    );
    assert!(
        stderr.contains("no profile configured"),
        "and must not be what stops the run: {stderr}"
    );

    // The existing case stays quiet, so the warning means something when it appears.
    std::fs::create_dir_all(&missing).expect("create the root");
    let output = resolve_config(&install, "", &[
        "--additional-workspace-directory",
        missing.to_str().expect("path"),
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("does not resolve"),
        "a root that exists must not warn: {stderr}"
    );
}

/// A prompt and a skill are a run's first turn, which neither long-lived host has: their turns
/// come from the editor or the API. And `meka serve` refuses the directory flags, which no HTTP
/// session reads. Taken silently, `meka acp -p -` would read the whole JSON-RPC stream as the
/// prompt.
#[test]
fn the_long_lived_hosts_refuse_the_flags_that_belong_to_a_run() {
    let install = Install::new();
    let directory = install.root().to_string_lossy().into_owned();
    for (host, flag) in [
        ("acp", vec!["-p", "hello"]),
        ("serve", vec!["-p", "hello"]),
        ("acp", vec!["--skill", "demo"]),
        ("serve", vec![
            "--additional-workspace-directory",
            directory.as_str(),
        ]),
        ("serve", vec![
            "--additional-readable-directory",
            directory.as_str(),
        ]),
    ] {
        let mut args = flag.clone();
        args.push(host);
        let output = run_isolated(&install, &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains("does not take"),
            "meka {} {host} should be refused, got: {stderr}",
            flag.join(" ")
        );
    }
}

/// `--resume` names *this run's session*, and neither long-lived host has one: each creates a
/// session per `session/new` or `POST /v1/sessions`. Parsing and doing nothing would be worse than
/// it sounds: `-r` sets `session_resume`, which switches off the default-profile check a host with
/// no configured default needs most, so `meka -r 0e5f acp` would write a session row naming the
/// empty profile and fail its first turn complaining about a session it had created moments
/// earlier.
#[test]
fn the_long_lived_hosts_refuse_the_flags_that_name_one_session() {
    let install = Install::new();
    for host in ["acp", "serve"] {
        for flag in [vec!["--resume", "0e5f"], vec!["--project", "webdev"]] {
            // Isolated, like every other CLI test. A regression in the guard would otherwise reach
            // the host's real startup, and `meka serve` would bind the port in the *developer's*
            // `config.toml` and run until the harness gave up -- a hang rather than a failure.
            let mut args = flag.clone();
            args.push(host);
            let output = run_isolated(&install, &args);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !output.status.success(),
                "meka {} {host} should be refused, got: {stderr}",
                flag.join(" ")
            );
            assert!(
                stderr.contains(flag[0]) && stderr.contains("does not take"),
                "meka {} {host} must say why: {stderr}",
                flag.join(" ")
            );
            // One remedy per flag given: a session flag gets the host's resume door, `--project`
            // the host's project door, and neither is told the other's.
            let (session_remedy, project_remedy) = if host == "acp" {
                ("session/load", "`project` config option")
            } else {
                ("/v1/sessions/{id}", "`POST /v1/sessions`")
            };
            let names_project = flag[0] == "--project";
            assert_eq!(
                stderr.contains(project_remedy),
                names_project,
                "meka {} {host}: {stderr}",
                flag.join(" ")
            );
            assert_eq!(
                stderr.contains(session_remedy),
                !names_project,
                "meka {} {host}: {stderr}",
                flag.join(" ")
            );
        }
    }
}

/// A `config.toml` Meka cannot parse must not stop the commands that exist to repair one.
///
/// `meka mcp remove` and `meka profile remove` edit the raw document through `toml_edit` and never
/// parse it into a `ConfigFile`, which is exactly what makes them the way out of a config an
/// unknown key or a bad value has made unloadable. Gating the whole subcommand path on a readable
/// config would close that door: the rule that the ledger must not adopt a profile it inferred from
/// a parse error belongs at the ledger, not one level higher where every subcommand would refuse.
///
/// The ledger's own protection is asserted where it lives, among the store's migration tests, by
/// `an_unreadable_config_refuses_to_stamp_carried_sessions_but_not_an_empty_store`: a store with
/// sessions to stamp is refused and left at its old version, and one with nothing to stamp opens
/// normally. That split is what lets both properties hold at once.
#[test]
fn an_unparseable_config_still_lets_the_commands_that_repair_it_run() {
    let install = Install::new();
    let config_dir = install.config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    // Valid TOML that `serde` rejects, which is the shape the repair path is for:
    // `deny_unknown_fields` refuses the whole file over one stray key, while `toml_edit` still
    // parses it, so the document can be edited even though the config cannot be loaded. A
    // *syntax* error defeats `toml_edit` too and is not repairable from the CLI; that is not
    // what this guards.
    let config = "default_profile = \"work\"\n\n[accounts.work]\nbackend = \
                  \"anthropic-messages\"\n\n[profiles.work]\naccount = \"work\"\nmodel = \
                  \"some-model\"\nstray_unknown_key = 1\n";
    std::fs::write(config_dir.join("config.toml"), config).expect("write config.toml");

    let output = run_isolated(&install, &["profile", "remove", "work"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "`meka profile remove` must run on the very config it exists to repair: {stderr}"
    );
    let after = std::fs::read_to_string(config_dir.join("config.toml")).expect("read config back");
    assert!(
        !after.contains("[profiles.work]"),
        "the profile was not actually removed, so the repair did not happen:\n{after}"
    );

    // The readers are the other half of the split and must keep refusing: answering "No MCP servers
    // configured" out of a file Meka could not read would state something false.
    // `run_mcp_subcommand` branches on exactly this, and the two halves are what let a broken
    // config be both survivable and repairable.
    //
    // A second directory, because the repair above has by now *fixed* the first one: removing the
    // profile took the stray key with it.
    let unrepaired = Install::new();
    unrepaired.write_config(config);
    let output = run_isolated(&unrepaired, &["mcp", "list"]);
    assert!(
        !output.status.success(),
        "`meka mcp list` must not answer out of a config it could not read"
    );
}

/// A `[permissions]` whose `default` is outside `enabled` stops the commands that resolve a run's
/// settings and no other: a listing reads no level and still answers, with the file's fault
/// said, and a command that reads the settings refuses, naming the key.
#[test]
fn a_default_level_outside_the_enabled_ones_stops_only_what_reads_the_settings() {
    let install = Install::new();
    install.write_config(
        "[permissions]\ndefault = \"unrestricted\"\nenabled = [\"read\", \"workspace\"]\n",
    );

    let listing = run_isolated(&install, &["session", "list"]);
    let stderr = String::from_utf8_lossy(&listing.stderr);
    assert!(
        listing.status.success(),
        "`meka session list` reads no level and must still answer: {stderr}"
    );
    assert!(
        stderr.contains("[permissions].default"),
        "what is wrong with the file is still said: {stderr}"
    );

    let reader = run_isolated(&install, &["mcp", "list"]);
    let stderr = String::from_utf8_lossy(&reader.stderr);
    assert!(
        !reader.status.success(),
        "`meka mcp list` must not answer out of settings Meka refuses: {stderr}"
    );
    assert!(
        stderr.contains("[permissions].default"),
        "the refusal names the key: {stderr}"
    );
}

/// `--profile` is deliberately *not* refused above: it selects which configured profile the host
/// defaults to, which is a property of the host rather than of one session. A guard that lumped it
/// in with the four would take a real capability away.
#[test]
fn a_long_lived_host_still_takes_provider() {
    let install = Install::new();
    // One configured profile, so the refusal is "no profile named X" rather than "no profiles
    // configured". Seeded rather than inherited: run un-isolated, this test would read the
    // developer's own `config.toml` and pass only when it happened to have a profile in it.
    let config_dir = install.config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "default_profile = \"work\"\n\n[accounts.work]\nbackend = \"anthropic-messages\"\n\n\
         [profiles.work]\naccount = \"work\"\nmodel = \"m\"\n",
    )
    .expect("write config");

    let output = run_isolated(&install, &[
        "--profile",
        "definitely-not-configured",
        "serve",
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no profile named"),
        "--profile must reach profile selection rather than the flag guard: {stderr}"
    );
}

/// Write a `config.toml` with `profiles` configured and `default_profile` naming `default`.
///
/// Every endpoint is port 9, which discards, so a turn that got as far as the network could not
/// reach anything. The tests below never get that far: they run with the scripted provider.
fn write_provider_config(install: &Install, default: &str, profiles: &[&str]) {
    let mut config = format!(
        "default_profile = \"{default}\"\n\n[permissions]\ndefault = \"read\"\nenabled = \
         [\"read\"]\n"
    );
    // One account per profile, of the same name, so a test can reason about either by one word.
    for profile in profiles {
        config.push_str(&format!(
            "\n[accounts.{profile}]\nbackend = \"openai-chat-completions\"\nbase_url = \
             \"http://127.0.0.1:9/\"\n\n[profiles.{profile}]\naccount = \"{profile}\"\nmodel = \
             \"{profile}-model\"\n"
        ));
    }
    install.write_config(&config);
}

/// Run one `meka` turn against the scripted mock provider, which is how these tests get a session
/// row without a credential or a network.
///
/// The mock is compiled into debug builds only (`MEKA_MOCK_PROVIDER=1`), which is what `cargo test`
/// builds; `tests/multiprocess.rs` rests on the same thing.
fn run_scripted(install: &Install, args: &[&str]) -> std::process::Output {
    scripted_command(install, args)
        .output()
        .unwrap_or_else(|error| panic!("failed to spawn meka {args:?}: {error}"))
}

/// The command [`run_scripted`] runs, not yet spawned, for a test that has to shape its stdin.
fn scripted_command(install: &Install, args: &[&str]) -> Command {
    install.write_script(
        r#"[[{"type":"text","text":"ok"},{"type":"message_end","stop_reason":"end_turn"}]]"#,
    );
    install.meka(args)
}

/// A one-shot run with a server configured holds a manager for it, so the server is connected,
/// or its failure to connect said, before the turn.
#[test]
fn a_oneshot_run_connects_a_configured_mcp_server() {
    let install = Install::new();
    install.write_config(
        "default_profile = \"mock\"\n\n[permissions]\ndefault = \"read\"\nenabled = [\"read\"]\n\n\
         [accounts.mock]\nbackend = \"openai-chat-completions\"\nbase_url = \
         \"http://127.0.0.1:9/\"\n\n[profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n\n\
         [[mcp.servers]]\nname = \"stray\"\ntransport = \"http\"\nurl = \"http://127.0.0.1:9/mcp\"\n",
    );
    let output = scripted_command(&install, &["-p", "hi", "--oneshot"])
        .output()
        .expect("run Meka");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("failed to connect to MCP server 'stray'"),
        "the configured server was tried: {stderr}"
    );
}

/// A pasted line carrying another login's state is refused at the terminal and the next line
/// read; a closed input then ends a Claude login, which nothing else completes.
#[test]
fn a_terminal_login_refuses_a_stale_paste_and_reads_again() {
    let port = support::spawn_http_listener(|_request| {
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n".to_string()
    });
    let install = Install::new();
    install.write_config(&format!(
        "[accounts.cl]\nbackend = \"claude-subscription\"\nclient_id = \"cid-test\"\noauth_token_url \
         = \"http://127.0.0.1:{port}/token\"\n"
    ));
    let mut command = Command::new(env!("CARGO_BIN_EXE_meka"));
    let mut child = install
        .env(&mut command)
        .args(["account", "login", "cl"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin
            .write_all(b"abc#wrongstate\n")
            .expect("write the paste");
    }
    let output = child.wait_with_output().expect("wait for Meka");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("OAuth state mismatch; refusing the callback"),
        "{stderr}"
    );
    assert!(stderr.contains("nothing was pasted"), "{stderr}");
}

/// A terminal login of a `google-ai-subscription` account asks the account's own endpoints: its
/// `oauth_token_url` for the code's exchange and the refresh after it, and its `base_url` for the
/// account's project. `account login` reads them off the account, and `account add` takes them
/// from the flags it is about to record.
#[test]
fn a_terminal_google_login_asks_the_account_s_own_endpoints() {
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let port = support::spawn_http_listener({
        let asked = std::sync::Arc::clone(&asked);
        move |request| {
            asked
                .lock()
                .expect("the requests")
                .push(format!("{} {}", request.method, request.path));
            let body = match request.path.as_str() {
                "/token" if request.body.contains("grant_type=authorization_code") => {
                    r#"{"access_token":"exchanged","expires_in":3599,"refresh_token":"1//rt"}"#
                }
                "/token" => r#"{"access_token":"refreshed","expires_in":3599}"#,
                "/v1internal:loadCodeAssist" => r#"{"cloudaicompanionProject":"test-project"}"#,
                _ => return "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string(),
            };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: \
                 {}\r\n\r\n{body}",
                body.len()
            )
        }
    });
    let base_url = format!("http://127.0.0.1:{port}");
    let token_url = format!("{base_url}/token");
    let install = Install::new();
    install.write_config(&format!(
        "[accounts.g]\nbackend = \"google-ai-subscription\"\nbase_url = \
         \"{base_url}\"\noauth_token_url = \"{token_url}\"\n"
    ));
    let pasting = |args: &[&str]| {
        let mut child = install
            .meka(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn Meka");
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().expect("piped stdin");
            stdin.write_all(b"4/0AbC-dEf_g\n").expect("write the code");
        }
        child.wait_with_output().expect("wait for Meka")
    };
    let a_login = [
        "POST /token",
        "POST /token",
        "POST /v1internal:loadCodeAssist",
    ];

    let login = pasting(&["account", "login", "g"]);
    assert!(
        login.status.success(),
        "{}",
        String::from_utf8_lossy(&login.stderr)
    );
    assert_eq!(*asked.lock().expect("the requests"), a_login);

    let add = pasting(&[
        "account",
        "add",
        "g2",
        "--backend",
        "google-ai-subscription",
        "--base-url",
        &base_url,
        "--oauth-token-url",
        &token_url,
    ]);
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    assert_eq!(
        *asked.lock().expect("the requests"),
        [a_login, a_login].concat()
    );
}

/// `account add` refuses a `base_url` the backend cannot build requests on ahead of the browser
/// login, whose code would otherwise be spent finding it out: no login is begun and no account
/// written.
#[test]
fn account_add_refuses_an_unusable_base_url_ahead_of_the_login() {
    let install = Install::new();
    install.write_config("");
    let output = run_isolated(&install, &[
        "account",
        "add",
        "g",
        "--backend",
        "google-ai-subscription",
        "--base-url",
        "127.0.0.1:1",
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success()
            && stderr.contains(
                "`base_url` '127.0.0.1:1' is not a URL the google-ai-subscription backend can \
                 build requests on"
            ),
        "{stderr}"
    );
    assert!(
        !stderr.contains("accounts.google.com"),
        "no login was begun: {stderr}"
    );
    let listed = run_isolated(&install, &["account", "list"]);
    assert!(
        String::from_utf8_lossy(&listed.stderr).contains("No accounts."),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
}

/// `account login` refuses it too, on an account whose `base_url` was written by hand and so
/// passed no add: no login is begun, where the code would be spent before the request the login
/// ends on found the endpoint out.
#[test]
fn account_login_refuses_an_unusable_base_url_ahead_of_the_login() {
    for (backend, base_url, refusal, authorizes_at) in [
        (
            "google-ai-subscription",
            "127.0.0.1:1",
            "`base_url` '127.0.0.1:1' is not a URL the google-ai-subscription backend can build \
             requests on",
            "accounts.google.com",
        ),
        (
            "chatgpt-subscription",
            "https://proxy.example/backend-api",
            "is not a shape the chatgpt-subscription backend accepts",
            "auth.openai.com",
        ),
    ] {
        let install = Install::new();
        install.write_config(&format!(
            "[accounts.work]\nbackend = \"{backend}\"\nbase_url = \"{base_url}\"\n"
        ));
        let output = run_isolated(&install, &["account", "login", "work"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains(refusal),
            "{backend}: {stderr}"
        );
        assert!(
            !stderr.contains(authorizes_at),
            "{backend}: no login was begun: {stderr}"
        );
    }
}

/// `-p -` is the prompt on stdin, whole, with the newline a shell appends trimmed off.
#[test]
fn the_prompt_can_be_read_from_stdin() {
    let install = Install::new();
    write_provider_config(&install, "mock", &["mock"]);
    let mut child = scripted_command(&install, &["-p", "-", "--oneshot"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(b"from a pipe\n").expect("write the prompt");
    }
    let output = child.wait_with_output().expect("wait for Meka");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let words: String = store(&install)
        .query_row(
            "SELECT content FROM messages WHERE kind = 'user_blocks' ORDER BY id LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("the turn's user row");
    assert!(
        words.contains("\"from a pipe\""),
        "the words as typed, without the trailing newline: {words}"
    );
}

/// An empty stdin is a mistake, not a turn: nothing is sent and no session is made.
#[test]
fn an_empty_stdin_prompt_is_refused() {
    let install = Install::new();
    write_provider_config(&install, "mock", &["mock"]);
    let output = scripted_command(&install, &["-p", "-", "--oneshot"])
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn Meka");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("read nothing from stdin"), "{stderr}");
    assert!(
        !install
            .root()
            .join("data")
            .join("meka")
            .join("meka.db")
            .exists(),
        "nothing was sent, so no store was opened"
    );
}

/// `--format` shapes a one-shot run's stdout; without `--oneshot` it is refused, not ignored.
#[test]
fn format_without_oneshot_is_refused() {
    let install = Install::new();
    write_provider_config(&install, "mock", &["mock"]);
    let output = run_scripted(&install, &["--format", "json", "-p", "hi"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("`--format` needs `--oneshot`"), "{stderr}");
}

/// The root `--format` is refused ahead of every subcommand too: a script that wrote it ahead of
/// `profile list` meant the subcommand's own flag, and a plain table with exit 0 would hide that.
#[test]
fn format_ahead_of_a_subcommand_is_refused() {
    let install = Install::new();
    write_provider_config(&install, "mock", &["mock"]);
    let output = run_scripted(&install, &["--format", "json", "profile", "list"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("`--format` needs `--oneshot`"), "{stderr}");
    assert!(output.stdout.is_empty(), "nothing was listed");
}

/// Ctrl+C ends a one-shot run with 130, as it ends every other host, not with 0 over a partial
/// answer, and what streamed before the press is kept. The press waits for a notice the script
/// raises right after its first text, which the console prints to stderr as it arrives; the
/// session row is no signal, since it lands as the turn begins, before the first delta, and a
/// press in that gap leaves nothing to keep.
#[cfg(unix)]
#[test]
fn an_interrupted_oneshot_run_exits_130_and_keeps_what_was_written() {
    use std::io::Read;
    let install = Install::new();
    write_provider_config(&install, "mock", &["mock"]);
    write_slow_script(&install);
    let mut child = install
        .meka(&["-v", "--oneshot", "-p", "slow"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut chrome = Vec::new();
    let mut buffer = [0u8; 4096];
    // The notice is an `info!` line under `-v`, written once the text before it has arrived. A
    // closed pipe here means the run ended on its own, which the status assertion reports.
    while !String::from_utf8_lossy(&chrome).contains("text-has-streamed") {
        let read = stderr.read(&mut buffer).expect("read stderr");
        if read == 0 {
            break;
        }
        chrome.extend_from_slice(&buffer[..read]);
    }
    // SAFETY: `child.id()` is a live process this test spawned and still owns.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    stderr.read_to_end(&mut chrome).expect("drain stderr");
    let status = child.wait().expect("wait for Meka");
    let mut answer = String::new();
    child
        .stdout
        .take()
        .expect("piped stdout")
        .read_to_string(&mut answer)
        .expect("read stdout");
    let chrome = String::from_utf8_lossy(&chrome);
    assert_eq!(
        status.code(),
        Some(130),
        "an interrupted run exits like an interrupted screen: {chrome}"
    );
    assert!(chrome.contains("interrupted"), "{chrome}");
    assert!(
        answer.contains("starting") && !answer.contains("never reached"),
        "what the model had written before the press is kept, and nothing after it: {answer:?}"
    );
}

/// Under `--format json` an interrupted run still prints its one report, and it says
/// `interrupted`. Whether the report carries partial text depends on when the press landed, so
/// that claim lives in the raw-mode twin above, where the press waits for the text.
#[cfg(unix)]
#[test]
fn an_interrupted_json_oneshot_run_still_reports() {
    let install = Install::new();
    write_provider_config(&install, "mock", &["mock"]);
    write_slow_script(&install);
    let child = install
        .meka(&["--oneshot", "--format", "json", "-p", "slow"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    // The row is written as the turn begins, after the interrupt handler is installed, so it is
    // the signal that a SIGINT now lands on a live turn rather than on a process still starting.
    support::wait_until(
        "the session row",
        std::time::Duration::from_secs(20),
        || {
            install.database().exists()
                && store(&install)
                    .query_row("SELECT count(*) FROM sessions", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .is_ok_and(|rows| rows > 0)
        },
    );
    // SAFETY: `child.id()` is a live process this test spawned and still owns.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    let output = child.wait_with_output().expect("wait for Meka");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("interrupted"), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("one object on stdout ({error}): {stdout:?}"));
    assert_eq!(report["stop_reason"], "interrupted");
}

/// Ctrl+C while a one-shot run waits for a background task stops the task: the wait keeps the
/// handles registered, the release on the way out cancels them, and the run waits for the cancel
/// to land before leaving. Without them the command runs on untracked, its row saying `running`
/// until a later open sweeps it. The run exits 130, as one interrupted during its turn does.
///
/// The press is sent once the JSON report is on stdout, which the run writes after the turn and
/// ahead of the wait: that is the window a press has to survive, and a press sent while the turn
/// still runs would be answered by the turn's own cancellation instead.
#[cfg(unix)]
#[test]
fn an_interrupted_wait_stops_the_background_task_it_was_waiting_for() {
    fn a_process_lists(needle: &str) -> bool {
        let listing = std::process::Command::new("ps")
            .args(["-eo", "args"])
            .output()
            .expect("ps runs");
        String::from_utf8_lossy(&listing.stdout).contains(needle)
    }
    let install = Install::new();
    let config_dir = install.config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"anthropic-messages\"\n\n\
         [profiles.mock]\naccount = \"mock\"\nmodel = \"claude-sonnet-4-5\"\n\n[permissions]\n\
         default = \"unrestricted\"\nenabled = [\"read\", \"unrestricted\"]\n\n[background]\n\
         enabled = true\n",
    )
    .expect("write config.toml");
    install.write_script(
        r#"[
          [{"type":"tool_use_start","id":"call-1","name":"shell_execute"},
           {"type":"tool_use_end","input":{"command":"sleep 27.1828","background":true}},
           {"type":"message_end","stop_reason":"tool_use"}],
          [{"type":"text","text":"started"},{"type":"message_end","stop_reason":"end_turn"}]
        ]"#,
    );
    let mut child = install
        .meka(&["--oneshot", "--format", "json", "-p", "run it"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    // The command is running by the time the report is out, since the turn that started it is
    // over; checked ahead of the read so the press follows the report with nothing in between.
    support::wait_until(
        "the detached command",
        std::time::Duration::from_secs(20),
        || a_process_lists("sleep 27.1828"),
    );
    let mut report = String::new();
    {
        use std::io::BufRead;
        std::io::BufReader::new(child.stdout.take().expect("stdout is piped"))
            .read_line(&mut report)
            .expect("the report line");
    }
    // SAFETY: `child.id()` is a live process this test spawned and still owns.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    assert!(
        report.contains("\"stop_reason\":\"end_turn\""),
        "the turn ended before the wait: {report}"
    );
    let output = child.wait_with_output().expect("wait for Meka");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("stopping 1 background task"),
        "the release names what it stopped: {stderr}"
    );
    assert_eq!(
        output.status.code(),
        Some(130),
        "the run exits as an interrupted one: {stderr}"
    );
    support::wait_until(
        "the command's end",
        std::time::Duration::from_secs(5),
        || !a_process_lists("sleep 27.1828"),
    );
    let status: String = store(&install)
        .query_row("SELECT status FROM background_tasks", [], |row| row.get(0))
        .expect("the one task row");
    assert_ne!(
        status, "running",
        "the task was stopped before the process left, not abandoned: {stderr}"
    );
}

/// A run launched in a directory whose path is not valid Unicode is refused before a session
/// exists: its row and its prompt would name a directory that is not there.
#[cfg(any(target_os = "linux", windows))]
#[test]
fn a_run_launched_in_a_directory_that_is_not_unicode_is_refused() {
    let install = Install::new();
    install.write_config(
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"anthropic-messages\"\n\n\
         [profiles.mock]\naccount = \"mock\"\nmodel = \"claude-sonnet-4-5\"\n",
    );
    install.write_script(serde_json::json!([
        [
            { "type": "text", "text": "never reached" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]));
    let directory = install.root().join(support::not_unicode_name());
    std::fs::create_dir(&directory).expect("mkdir");
    let output = install
        .meka(&["--oneshot", "-p", "hello"])
        .current_dir(&directory)
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run Meka");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the run is refused: {stderr}");
    assert!(
        stderr.contains("resolves to a path that is not valid Unicode"),
        "{stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "no turn ran: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let sessions: i64 = if install.database().exists() {
        store(&install)
            .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
            .expect("count the sessions")
    } else {
        0
    };
    assert_eq!(sessions, 0, "nothing is recorded under such a directory");
}

/// On Windows a one-shot run sent Ctrl+Break leaves as a terminated one does elsewhere: the turn is
/// stopped and its row closed as stopped by the run leaving, the report is printed, and the process
/// exits 130. The event is sent once the turn's row is open, so it lands on a running turn; the run
/// leads a console process group of its own, so nothing else receives it.
#[cfg(windows)]
#[test]
fn a_oneshot_run_sent_ctrl_break_closes_its_turn() {
    let install = Install::new();
    install.write_config(
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"anthropic-messages\"\n\n\
         [profiles.mock]\naccount = \"mock\"\nmodel = \"claude-sonnet-4-5\"\n\n[permissions]\n\
         default = \"unrestricted\"\nenabled = [\"read\", \"unrestricted\"]\n",
    );
    install.write_script(serde_json::json!([
        [
            { "type": "sleep", "ms": 60000 },
            { "type": "text", "text": "never reached" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]));
    let mut command = install.meka(&["--oneshot", "--format", "json", "-p", "wait"]);
    command
        .current_dir(install.work_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    support::in_own_console_group(&mut command);
    let child = command.spawn().expect("spawn Meka");
    support::wait_until(
        "the turn's open row",
        std::time::Duration::from_secs(20),
        || {
            // Read-only, so a look ahead of the run's own first open cannot create the file.
            rusqlite::Connection::open_with_flags(
                install.database(),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .and_then(|store| {
                store.query_row(
                    "SELECT count(*) FROM turns WHERE ended_at IS NULL",
                    [],
                    |row| row.get::<_, i64>(0),
                )
            })
            .is_ok_and(|open| open == 1)
        },
    );
    support::send_ctrl_break(&child);
    let output = child.wait_with_output().expect("wait for Meka");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(130),
        "the run exits as an interrupted one: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("one object on stdout ({error}): {stdout:?}"));
    assert_eq!(report["stop_reason"], "interrupted");
    let (status, reason, ended): (Option<String>, Option<String>, Option<String>) = store(&install)
        .query_row(
            "SELECT status, cancel_reason, ended_at FROM turns",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the one turn row");
    assert_eq!(status.as_deref(), Some("canceled"), "{stderr}");
    assert_eq!(reason.as_deref(), Some("server_shutdown"));
    assert!(ended.is_some(), "the turn's row is closed");
}

/// A one-shot run told to terminate leaves the way an interrupted one does: the turn stops its
/// command and everything the command started, keeps what it had, closes its row as stopped by
/// the run leaving, prints its report, and the process exits 130. The signal is sent once the
/// command has written its pid, so it lands on a turn inside the call.
#[cfg(unix)]
#[test]
fn a_terminated_oneshot_run_stops_its_command_and_closes_its_turn() {
    let install = Install::new();
    install.write_config(
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"anthropic-messages\"\n\n\
         [profiles.mock]\naccount = \"mock\"\nmodel = \"claude-sonnet-4-5\"\n\n[permissions]\n\
         default = \"unrestricted\"\nenabled = [\"read\", \"unrestricted\"]\n",
    );
    let pid_file = install.root().join("command.pid");
    let command = format!("echo $$ > '{}'; exec sleep 301", pid_file.display());
    install.write_script(serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call-1", "name": "shell_execute" },
            { "type": "tool_use_end", "input": { "command": command } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "never reached" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]));
    let child = install
        .meka(&["--oneshot", "--format", "json", "-p", "run it"])
        .current_dir(install.work_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    let mut command_pid: Option<libc::pid_t> = None;
    support::wait_until(
        "the command's pid",
        std::time::Duration::from_secs(20),
        || {
            command_pid = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok());
            command_pid.is_some()
        },
    );
    let command_pid = command_pid.expect("waited for above");
    // SAFETY: `child.id()` is a live process this test spawned and still owns.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let output = child.wait_with_output().expect("wait for Meka");
    // SAFETY: signal 0 checks that the pid exists and sends nothing.
    let command_alive = || unsafe { libc::kill(command_pid, 0) } == 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while command_alive() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let survived = command_alive();
    if survived {
        // SAFETY: the pid is the command this test's run started.
        unsafe {
            libc::kill(command_pid, libc::SIGKILL);
        }
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!survived, "the command outlived the run: {stderr}");
    assert_eq!(
        output.status.code(),
        Some(130),
        "the run exits as an interrupted one: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("one object on stdout ({error}): {stdout:?}"));
    assert_eq!(report["stop_reason"], "interrupted");
    let (status, reason, ended): (Option<String>, Option<String>, Option<String>) = store(&install)
        .query_row(
            "SELECT status, cancel_reason, ended_at FROM turns",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the one turn row");
    assert_eq!(status.as_deref(), Some("canceled"), "{stderr}");
    assert_eq!(reason.as_deref(), Some("server_shutdown"));
    assert!(ended.is_some(), "the turn's row is closed");
    let calls: i64 = store(&install)
        .query_row(
            "SELECT count(*) FROM messages WHERE kind = 'assistant' \
             AND content LIKE '%shell_execute%'",
            [],
            |row| row.get(0),
        )
        .expect("count the assistant's messages");
    assert_eq!(calls, 1, "the call the turn made is kept: {stderr}");
}

/// A termination that lands after the turn, while the run waits for the background task the turn
/// started, still leaves as an interrupted run: the task is stopped and recorded so, its command
/// goes with it, and the process exits 130 rather than 0 over a turn that ended well. The signal
/// is sent once the report is on stdout, which the run writes after the turn and ahead of the wait.
#[cfg(unix)]
#[test]
fn a_termination_during_the_wait_for_background_work_exits_130() {
    let install = Install::new();
    install.write_config(
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"anthropic-messages\"\n\n\
         [profiles.mock]\naccount = \"mock\"\nmodel = \"claude-sonnet-4-5\"\n\n[permissions]\n\
         default = \"unrestricted\"\nenabled = [\"read\", \"unrestricted\"]\n\n[background]\n\
         enabled = true\n",
    );
    let pid_file = install.root().join("command.pid");
    let command = format!("echo $$ > '{}'; exec sleep 302", pid_file.display());
    install.write_script(serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call-1", "name": "shell_execute" },
            { "type": "tool_use_end", "input": { "command": command, "background": true } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "started" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]));
    let mut child = install
        .meka(&["--oneshot", "--format", "json", "-p", "run it"])
        .current_dir(install.work_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    let mut report = String::new();
    {
        use std::io::BufRead;
        std::io::BufReader::new(child.stdout.take().expect("stdout is piped"))
            .read_line(&mut report)
            .expect("the report line");
    }
    assert!(
        report.contains("\"stop_reason\":\"end_turn\""),
        "the turn ended before the wait: {report}"
    );
    let mut command_pid: Option<libc::pid_t> = None;
    support::wait_until(
        "the command's pid",
        std::time::Duration::from_secs(20),
        || {
            command_pid = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok());
            command_pid.is_some()
        },
    );
    let command_pid = command_pid.expect("waited for above");
    // SAFETY: `child.id()` is a live process this test spawned and still owns.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let output = child.wait_with_output().expect("wait for Meka");
    // SAFETY: signal 0 checks that the pid exists and sends nothing.
    let command_alive = || unsafe { libc::kill(command_pid, 0) } == 0;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while command_alive() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let survived = command_alive();
    if survived {
        // SAFETY: the pid is the command this test's run started.
        unsafe {
            libc::kill(command_pid, libc::SIGKILL);
        }
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!survived, "the command outlived the run: {stderr}");
    assert_eq!(
        output.status.code(),
        Some(130),
        "the run exits as an interrupted one: {stderr}"
    );
    let status: String = store(&install)
        .query_row("SELECT status FROM background_tasks", [], |row| row.get(0))
        .expect("the one task row");
    assert_eq!(status, "interrupted", "{stderr}");
}

/// A script whose answer starts at once, says so on stderr, and then holds for longer than any
/// test waits.
#[cfg(unix)]
fn write_slow_script(install: &Install) {
    install.write_script(
        r#"[[{"type":"text","text":"starting"},
            {"type":"notice","message":"text-has-streamed"},
            {"type":"sleep","ms":30000},
            {"type":"text","text":"never reached"},
            {"type":"message_end","stop_reason":"end_turn"}]]"#,
    );
}

/// `[display].show_session_id_on_create` is the screen's: a one-shot run prints no id line
/// whatever it says, and the report carries the id.
#[test]
fn a_json_oneshot_run_keeps_the_session_id_off_stderr_whatever_the_key_says() {
    let install = Install::new();
    write_provider_config(&install, "mock", &["mock"]);
    let config_path = install.config_dir().join("config.toml");
    let mut config = std::fs::read_to_string(&config_path).expect("read config.toml");
    config.push_str(
        "\n[display]\nshow_session_id_on_create = true\nshow_session_id_on_exit = false\n",
    );
    install.write_config(&config);
    let output = run_scripted(&install, &["--oneshot", "--format", "json", "-p", "hi"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let id = only_session(&install);
    assert!(
        !stderr.contains(&id),
        "the id reaches stderr only through the report: {stderr:?}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "stdout is the report alone: {stdout:?}"
    );
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).expect("one object");
    assert_eq!(report["session_id"], id);
}

/// The store an isolated run left behind, read directly: what is being set up is a row shape no
/// command produces on purpose.
fn store(install: &Install) -> rusqlite::Connection {
    rusqlite::Connection::open(install.database()).expect("open the store")
}

/// The id of the one session a test made.
fn only_session(install: &Install) -> String {
    store(install)
        .query_row("SELECT id FROM sessions", [], |row| row.get::<_, String>(0))
        .expect("exactly one session")
}

/// The working directory the one session recorded.
fn only_session_cwd(install: &Install) -> Option<String> {
    store(install)
        .query_row("SELECT working_directory FROM sessions", [], |row| {
            row.get::<_, Option<String>>(0)
        })
        .expect("exactly one session")
}

/// [`run_scripted`] with the process started somewhere specific and running a script the caller
/// wrote, which is what the working-directory tests below need: the whole question is what the
/// session does when the shell is *not* where the session is.
fn run_scripted_from(
    install: &Install,
    working_directory: &std::path::Path,
    script_json: &str,
    args: &[&str],
) -> std::process::Output {
    install.write_script(script_json);
    install
        .meka(args)
        .current_dir(working_directory)
        .output()
        .unwrap_or_else(|error| panic!("failed to spawn meka {args:?}: {error}"))
}

/// A scripted turn that writes `marker.txt` with a *relative* path, so where the file lands is
/// where the session's working directory actually was. More direct than reading the rendering:
/// `file_write` resolves against the same `SharedCwd` every other tool does.
const WRITE_A_MARKER: &str = r#"[
  [{"type":"tool_use_start","id":"call-1","name":"file_write"},
   {"type":"tool_use_end","input":{"path":"marker.txt","content":"here"}},
   {"type":"message_end","stop_reason":"tool_use"}],
  [{"type":"text","text":"done"},{"type":"message_end","stop_reason":"end_turn"}]
]"#;

/// [`WRITE_A_MARKER`] with a sentence ahead of the call, for the report's `text`: what the model
/// said before calling the tool and after must read as two paragraphs, not one run-on sentence.
const NARRATED_MARKER: &str = r#"[
  [{"type":"text","text":"Writing the marker."},
   {"type":"tool_use_start","id":"call-1","name":"file_write"},
   {"type":"tool_use_end","input":{"path":"marker.txt","content":"here"}},
   {"type":"message_end","stop_reason":"tool_use"}],
  [{"type":"text","text":"done"},{"type":"message_end","stop_reason":"end_turn"}]
]"#;

/// `--format json` prints the turn as one object and nothing else on stdout: the words, every call
/// with its input and outcome, the stop reason, the usage, and which session and profile ran it.
#[test]
fn a_json_one_shot_prints_one_object_and_nothing_else() {
    let install = Install::new();
    write_capable_config(&install);
    let work = install.root().join("work");
    std::fs::create_dir_all(&work).expect("work dir");
    let output = run_scripted_from(&install, &work, NARRATED_MARKER, &[
        "--oneshot",
        "-p",
        "write the marker",
        "--format",
        "json",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!("stdout must be exactly one JSON object ({error}): {stdout:?}")
    });
    assert!(stdout.ends_with('\n'), "newline-terminated: {stdout:?}");
    assert_eq!(report["session_id"], only_session(&install));
    assert_eq!(report["profile"], "mock");
    assert_eq!(report["stop_reason"], "end_turn");
    assert_eq!(report["text"], "Writing the marker.\n\ndone");
    assert_eq!(
        report["tool_calls"],
        serde_json::json!([{
            "name": "file_write",
            "input": {"path": "marker.txt", "content": "here"},
            "is_error": false,
        }])
    );
    for key in [
        "input_tokens",
        "output_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ] {
        assert!(report["usage"][key].is_number(), "usage.{key}: {report}");
    }
    assert!(work.join("marker.txt").exists(), "the call ran");
}

/// A one-shot run has nobody to answer an approval prompt, so a gated call is denied and the run
/// says which tool was refused: a warning on stderr on the plain path, a `notices` entry under
/// `--format json`. Without either, a run whose every gated call was refused reads as a model that
/// chose not to use its tools.
#[test]
fn a_one_shot_with_approvals_on_refuses_each_gated_tool_and_says_so() {
    for json in [false, true] {
        let install = Install::new();
        let config_dir = install.config_dir();
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::write(
            config_dir.join("config.toml"),
            "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"anthropic-messages\"\n\n\
             [profiles.mock]\naccount = \"mock\"\nmodel = \"claude-sonnet-4-5\"\n\n[permissions]\n\
             default = \"read\"\napprovals = true\nenabled = [\"read\"]\n",
        )
        .expect("write config.toml");
        let work = install.root().join("work");
        std::fs::create_dir_all(&work).expect("work dir");
        let mut args = vec!["--oneshot", "-p", "write the marker"];
        if json {
            args.extend(["--format", "json"]);
        }
        let output = run_scripted_from(&install, &work, WRITE_A_MARKER, &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(
            !work.join("marker.txt").exists(),
            "the refused call must not have run"
        );
        if json {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let report: serde_json::Value = serde_json::from_str(stdout.trim())
                .unwrap_or_else(|error| panic!("one JSON object expected ({error}): {stdout:?}"));
            let notices = report["notices"].as_array().expect("notices array");
            assert!(
                notices.iter().any(|notice| {
                    notice["level"] == "warn"
                        && notice["text"].as_str().is_some_and(|text| {
                            text.contains("'file_write'") && text.contains("refused without asking")
                        })
                }),
                "the refusal names the tool in the report: {report}"
            );
            assert_eq!(report["tool_calls"][0]["is_error"], true, "{report}");
        } else {
            assert!(
                stderr.contains("'file_write'") && stderr.contains("refused without asking"),
                "the refusal names the tool on stderr: {stderr}"
            );
        }
    }
}

/// A provider advisory is part of what the turn produced, so the JSON report carries it in the
/// shape the HTTP API's turn response uses; a run that drops it reads as a turn nobody warned.
#[test]
fn a_json_one_shot_reports_the_turn_s_notices() {
    const NOTICED: &str = r#"[
  [{"type":"notice","message":"upstream trimmed the context"},
   {"type":"text","text":"ok"},
   {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = Install::new();
    write_capable_config(&install);
    let output = run_scripted_from(&install, install.root(), NOTICED, &[
        "--oneshot",
        "-p",
        "hi",
        "--format",
        "json",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("one JSON object expected ({error}): {stdout:?}"));
    assert_eq!(
        report["notices"],
        serde_json::json!([{"level": "info", "text": "upstream trimmed the context"}]),
        "{report}"
    );
}

/// A config that lets `file_write` run, since the marker above is the whole measurement.
fn write_capable_config(install: &Install) {
    install.write_config(CAPABLE_CONFIG);
}

/// The lines `write_capable_config` writes, for a test that appends a table of its own.
const CAPABLE_CONFIG: &str = "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                              \"anthropic-messages\"\n\n[profiles.mock]\naccount = \"mock\"\n\
                              model = \"claude-sonnet-4-5\"\n\n[permissions]\ndefault = \
                              \"workspace\"\nenabled = [\"read\", \"workspace\"]\n";

/// A project's `AGENTS.md` reaches the system prompt of a session opened in that project, and only
/// because the config names it: the same launch without the key sends a prompt the file is not
/// in. The scripted provider is what sees the prompt, so it is the one that can say.
#[test]
fn a_session_reads_the_files_its_configuration_names_from_its_own_directory() {
    const EXPECT_THE_PROJECT_FILE: &str = r#"[
  [{"type":"expect_system_prompt","contains":"Answer in haiku, this project insists."},
   {"type":"text","text":"ok"},{"type":"message_end","stop_reason":"end_turn"}]
]"#;
    let install = Install::new();
    let project = install.root().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::write(
        project.join("AGENTS.md"),
        "Answer in haiku, this project insists.\n",
    )
    .expect("write AGENTS.md");

    write_capable_config(&install);
    let output = run_scripted_from(&install, &project, EXPECT_THE_PROJECT_FILE, &[
        "--oneshot",
        "-p",
        "hi",
    ]);
    assert!(
        !output.status.success(),
        "nothing in the directory is read until the config names it: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    install.write_config(&format!(
        "{CAPABLE_CONFIG}\n[instructions]\nfiles = [\"AGENTS.md\"]\n"
    ));
    let output = run_scripted_from(&install, &project, EXPECT_THE_PROJECT_FILE, &[
        "--oneshot",
        "-p",
        "hi",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "ok");
}

/// `meka instructions show` and `path` answer for the directory they run in, so what a session
/// opened there is told is checkable without opening one. A missing entry is listed as absent and
/// otherwise says nothing.
#[test]
fn instructions_show_and_path_read_the_listed_files_from_the_current_directory() {
    let install = Install::new();
    let project = install.root().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    // The child reports its working directory as the OS spells it, which on macOS resolves the
    // temp directory's symlink into `/private`, so the expected paths are built from that spelling,
    // minus the `\\?\` prefix Windows' `canonicalize` adds and Meka never prints.
    let project = std::path::PathBuf::from(
        std::fs::canonicalize(&project)
            .expect("canonical")
            .to_string_lossy()
            .trim_start_matches(r"\\?\"),
    );
    std::fs::write(project.join("AGENTS.md"), "project rules\n").expect("write AGENTS.md");
    std::fs::write(
        install.config_dir().join("instructions.md"),
        "standing rules\n",
    )
    .expect("write instructions.md");
    install.write_config(&format!(
        "{CAPABLE_CONFIG}\n[instructions]\nfiles = [\"AGENTS.md\", \"missing.md\"]\n"
    ));

    let output = install
        .meka(&["instructions", "show"])
        .current_dir(&project)
        .output()
        .expect("run show");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "standing rules\n\nproject rules\n"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let agents = project.join("AGENTS.md").display().to_string();
    assert!(
        stderr.contains(&format!("Files: {agents}")),
        "the listed file is named as a source of its own: {stderr}"
    );
    assert!(
        !stderr.contains("missing.md"),
        "an absent entry is not a source: {stderr}"
    );

    let output = install
        .meka(&["instructions", "path"])
        .current_dir(&project)
        .output()
        .expect("run path");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let exists_column = |path: &str| -> String {
        let line = stdout
            .lines()
            .find(|line| line.contains(path))
            .unwrap_or_else(|| panic!("no row for {path}: {stdout}"));
        line.split_whitespace()
            .last()
            .expect("a column")
            .to_string()
    };
    assert_eq!(exists_column(&agents), "yes");
    assert_eq!(
        exists_column(&project.join("missing.md").display().to_string()),
        "no"
    );
}

/// A one-shot prints the last text block of the turn and nothing else: not the text before a
/// tool call, not the call, not the reasoning, on either stream. The blocking path returns the
/// message whole rather than as events, so `--no-stream` has to come out the same.
#[test]
fn a_oneshot_prints_the_last_text_block_and_nothing_else() {
    const WORKED: &str = r#"[
  [{"type":"thinking_delta","text":"weighing the options"},
   {"type":"thinking_complete"},
   {"type":"text","text":"Let me check."},
   {"type":"tool_use_start","id":"t1","name":"schedule_list"},
   {"type":"tool_use_end","input":{}},
   {"type":"message_end","stop_reason":"tool_use"}],
  [{"type":"text","text":"Nothing is scheduled."},
   {"type":"message_end","stop_reason":"end_turn"}]
]"#;
    for extra in [vec![], vec!["--no-stream"]] {
        let install = Install::new();
        let config_dir = install.config_dir();
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::write(
            config_dir.join("config.toml"),
            "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
             \"anthropic-messages\"\n\n[profiles.mock]\naccount = \"mock\"\nmodel = \
             \"claude-sonnet-4-5\"\n",
        )
        .expect("write config.toml");
        let mut args = extra.clone();
        args.extend(["--oneshot", "-p", "anything due?"]);
        let run = run_scripted_from(&install, install.root(), WORKED, &args);
        let stderr = String::from_utf8_lossy(&run.stderr);
        let stdout = String::from_utf8_lossy(&run.stdout);
        assert!(run.status.success(), "run failed with {extra:?}: {stderr}");
        assert_eq!(
            stdout, "Nothing is scheduled.\n",
            "stdout is the last text block alone with {extra:?}"
        );
        for process in [
            "weighing",
            "Let me check",
            "schedule_list",
            "Leaving session",
        ] {
            assert!(
                !stderr.contains(process),
                "the process stays off stderr with {extra:?}: {process:?} in\n{stderr}"
            );
        }
    }
}

/// A resumed session reopens where it was recorded, not where this shell happens to be.
///
/// At `workspace` the working directory *is* the writable boundary, so taking the shell's would
/// silently widen it: resume a project session from `$HOME` and the whole home directory becomes
/// writable, with a schedule able to fire before the user can react.
#[test]
fn a_resumed_session_opens_in_the_directory_it_recorded() {
    let install = Install::new();
    write_capable_config(&install);
    let project = install.root().join("project");
    let elsewhere = install.root().join("elsewhere");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&elsewhere).expect("elsewhere dir");

    let created = run_scripted_from(
        &install,
        &project,
        r#"[[{"type":"text","text":"ok"},{"type":"message_end","stop_reason":"end_turn"}]]"#,
        &["--oneshot", "-p", "start here"],
    );
    assert!(
        created.status.success(),
        "first run failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );

    let resumed = run_scripted_from(&install, &elsewhere, WRITE_A_MARKER, &[
        "--oneshot",
        "-r",
        "-p",
        "write the marker",
    ]);
    assert!(
        resumed.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );

    assert!(
        project.join("marker.txt").exists(),
        "the resumed turn must run in the session's own directory; stderr:\n{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(
        !elsewhere.join("marker.txt").exists(),
        "the resumed turn must not run in the directory the shell happened to be in",
    );
}

/// ...and resuming does not rewrite the column either. An unattended `--oneshot -r` from cron or a
/// unit at `/` would otherwise repoint a long-lived session, taking every scheduled tool-gate --
/// which is re-checked in this directory -- with it.
#[test]
fn a_resumed_session_does_not_rewrite_its_recorded_directory() {
    let install = Install::new();
    write_capable_config(&install);
    let project = install.root().join("project");
    let elsewhere = install.root().join("elsewhere");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&elsewhere).expect("elsewhere dir");

    let simple =
        r#"[[{"type":"text","text":"ok"},{"type":"message_end","stop_reason":"end_turn"}]]"#;
    run_scripted_from(&install, &project, simple, &[
        "--oneshot",
        "-p",
        "start here",
    ]);
    let before = only_session_cwd(&install).expect("the first run records a directory");

    let resumed = run_scripted_from(&install, &elsewhere, simple, &[
        "--oneshot",
        "-r",
        "-p",
        "again",
    ]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(
        only_session_cwd(&install),
        Some(before),
        "a resume reads the recorded directory and leaves it alone",
    );
}

/// A recorded directory that has since been removed must not stop the session opening: warn, fall
/// back to where the process is, and carry on.
#[test]
fn a_resumed_session_falls_back_when_its_recorded_directory_is_gone() {
    let install = Install::new();
    write_capable_config(&install);
    let project = install.root().join("project");
    let elsewhere = install.root().join("elsewhere");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&elsewhere).expect("elsewhere dir");

    let simple =
        r#"[[{"type":"text","text":"ok"},{"type":"message_end","stop_reason":"end_turn"}]]"#;
    run_scripted_from(&install, &project, simple, &[
        "--oneshot",
        "-p",
        "start here",
    ]);
    std::fs::remove_dir_all(&project).expect("remove the recorded directory");

    let resumed = run_scripted_from(&install, &elsewhere, WRITE_A_MARKER, &[
        "-v",
        "--oneshot",
        "-r",
        "-p",
        "write the marker",
    ]);
    assert!(
        resumed.status.success(),
        "a missing directory must not stop the session opening: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(
        elsewhere.join("marker.txt").exists(),
        "the fallback must be where the process is; stderr:\n{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let stderr = String::from_utf8_lossy(&resumed.stderr);
    assert!(
        stderr.contains("no longer exists"),
        "the fallback must say so rather than silently relocating the session: {stderr}"
    );
}

/// Resuming a session whose recorded profile has left `config.toml` must fail the process, not just
/// print about it.
///
/// An interactive host that rendered the refusal and returned `Ok(())` would make `meka -r <id>;
/// echo $?` say `0` for a session it refused to open, and every supervisor and wrapper script would
/// read that as success. `--oneshot` on the same session, and a fresh session with an unresolvable
/// `default_profile` in either host, exit 1; the resume path in the screen host must too.
#[test]
fn resuming_a_session_whose_profile_is_gone_exits_nonzero() {
    let install = Install::new();
    write_provider_config(&install, "ghost", &["alpha", "ghost"]);
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "the first turn should have created a session: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = only_session(&install);

    // What `meka profile remove ghost` or a hand edit leaves behind: the row still names it.
    write_provider_config(&install, "alpha", &["alpha"]);

    let refused = run_isolated(&install, &["-r", &id]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("no profile named 'ghost'"),
        "the resume should have been refused by name: {stderr}"
    );
    assert!(
        !refused.status.success(),
        "a refused resume must exit non-zero, got {:?}: {stderr}",
        refused.status
    );
    // The hint adds the one thing the refusal above it cannot: the session id, and the only command
    // that rewrites a row's binding.
    assert!(
        stderr.contains(&format!("meka -r {id} --profile alpha")),
        "the hint should give the command that repins this session: {stderr}"
    );
    // And it adds nothing else. `profile add` here would have to invent the deleted profile's
    // account and `--model`, which Meka never saw: `ghost` may have been on another account and
    // another model, so the command would create a different profile under the name the session
    // wants. The refusal above already says to restore it from config.toml, which is the honest
    // version of the same advice.
    assert!(
        !stderr.contains("profile add"),
        "the hint must not suggest recreating a profile whose type and model it cannot know: \
         {stderr}"
    );
}

/// `--profile` on a resume rewrites the row, which is the whole point of it being a repin rather
/// than a per-run override.
///
/// A repin that ran the turn on the new profile and left the row on the old one passes every other
/// test: the resume succeeds, the run uses the new profile for its one turn, and the *next* resume
/// goes back. The row is the fact; this asserts the row.
#[test]
fn a_resume_with_provider_rewrites_the_row() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha", "beta"]);
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "the first turn should have created a session: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = only_session(&install);
    assert_eq!(recorded_profile(&install, &id), "alpha");

    let moved = run_scripted(&install, &[
        "-r",
        &id,
        "--profile",
        "beta",
        "--oneshot",
        "-p",
        "hi",
    ]);
    assert!(
        moved.status.success(),
        "the repinned resume should run: {}",
        String::from_utf8_lossy(&moved.stderr)
    );
    assert_eq!(
        recorded_profile(&install, &id),
        "beta",
        "the row must hold the new profile, or the next resume goes back to the old one"
    );
}

/// A `--profile` naming nothing configured is refused before anything is written, by the check
/// that reads the configured set rather than by the later failure to build a provider.
///
/// Both refuse in the same sentence, since both ask `require_profile`, so the row is what tells
/// them apart: the door refuses before the repin is committed, and a build failure comes after.
#[test]
fn a_resume_with_an_unconfigured_profile_is_refused_by_name() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(created.status.success());
    let id = only_session(&install);

    let refused = run_scripted(&install, &[
        "-r",
        &id,
        "--profile",
        "ghost",
        "--oneshot",
        "-p",
        "hi",
    ]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "must not run: {stderr}");
    assert!(
        stderr.contains("no profile named 'ghost' (configured: alpha)"),
        "the refusal must name the profile and list the configured ones: {stderr}"
    );
    assert_eq!(
        recorded_profile(&install, &id),
        "alpha",
        "a refused repin must leave the row alone"
    );
}

/// `meka profile set` writes the key, leaves the rest of the file alone, and leaves behind a config
/// the next process can still start on.
///
/// End to end rather than at `set_profile_field`, because the unit test cannot see the last of
/// those: a write that parses in isolation can still produce a file that fails at startup.
#[test]
fn profile_set_writes_the_key_and_leaves_a_config_the_next_run_can_start_on() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);

    // A comment beside the key, which is exactly what a whole-table rewrite would eat.
    let config_path = install.config_dir().join("config.toml");
    let annotated = std::fs::read_to_string(&config_path)
        .expect("read config")
        .replace(
            "model = \"alpha-model\"",
            "model = \"alpha-model\" # the model, annotated",
        );
    std::fs::write(&config_path, annotated).expect("write config");

    let set = run_isolated(&install, &[
        "profile",
        "set",
        "alpha",
        "model",
        "swapped-model",
    ]);
    assert!(
        set.status.success(),
        "set should succeed: {}",
        String::from_utf8_lossy(&set.stderr)
    );

    let written = std::fs::read_to_string(&config_path).expect("read config");
    assert!(
        written.contains("model = \"swapped-model\""),
        "the new model is written: {written}"
    );
    assert!(
        written.contains("# the model, annotated"),
        "the comment beside the changed key survives: {written}"
    );
    assert!(
        written.contains("account = \"alpha\""),
        "the profile's other keys survive: {written}"
    );

    // The edited file still starts a process and runs a turn, which is what a whole class of
    // botched writes would break. Deliberately *not* a claim that the new model reached the wire:
    // `run_scripted`'s reply is fixed text, so nothing here can observe which model was built, and
    // saying otherwise would describe a guard this does not have.
    let turn = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        turn.status.success(),
        "the turn should run: {}",
        String::from_utf8_lossy(&turn.stderr)
    );

    // And `--unset` on the model is refused: a profile stating no model cannot run, so the write
    // door declines to produce one and the file keeps what it had.
    let unset = run_isolated(&install, &["profile", "set", "alpha", "model", "--unset"]);
    assert!(
        !unset.status.success(),
        "unsetting the model must be refused"
    );
    let stderr = String::from_utf8_lossy(&unset.stderr);
    assert!(
        stderr.contains("model"),
        "the refusal names the model: {stderr}"
    );
    let kept = std::fs::read_to_string(&config_path).expect("read config");
    assert!(
        kept.contains("model = \"swapped-model\""),
        "a refused write leaves the file as it was: {kept}"
    );
}

/// A setup failure that is *not* a missing profile must not offer to repin the session.
///
/// The gate could be replaced with `true` and nothing would notice, which turns every failed start
/// into advice to move a session that is bound exactly where it belongs. Here the profile is
/// configured and merely has no credential, so repinning fixes nothing.
#[test]
fn a_credential_failure_does_not_advise_repinning_a_session() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(created.status.success());
    let id = only_session(&install);

    // No `MEKA_MOCK_PROVIDER`, so the real credential lookup runs and finds nothing stored.
    let refused = run_isolated(&install, &["-r", &id]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("no stored credential"),
        "this test needs the credential failure, not some other one: {stderr}"
    );
    assert!(
        !stderr.contains("Move this session onto"),
        "the session's profile is configured, so repinning is the wrong advice: {stderr}"
    );
}

/// The profile a session's row currently names.
fn recorded_profile(install: &Install, id: &str) -> String {
    store(install)
        .query_row("SELECT profile FROM sessions WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .expect("the session row")
}

/// The permission level the session row records.
fn recorded_permission(install: &Install, id: &str) -> Option<String> {
    store(install)
        .query_row(
            "SELECT permission FROM sessions WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .expect("the session row")
}

/// `--permission` on a resume lands with the repin, after the profile is known to run. Written
/// first, a run that then failed to start would leave the row at a level it never ran at, for the
/// scheduler's gate re-check and every other reader of the row.
#[test]
fn a_refused_resume_leaves_the_recorded_permission_alone() {
    let install = Install::new();
    // `beta` is configured, so the repin passes the membership check and fails later, where the
    // profile has to produce a provider: it has no stored credential and this run has no mock.
    write_provider_config(&install, "alpha", &["alpha", "beta"]);
    // The level the resume asks for has to be one the config allows, or the run is refused before
    // the resume and the row is never in question.
    let config_path = install.config_dir().join("config.toml");
    let widened = std::fs::read_to_string(&config_path)
        .expect("read config")
        .replace(
            "enabled = [\"read\"]",
            "enabled = [\"read\", \"unrestricted\"]",
        );
    std::fs::write(&config_path, widened).expect("write config");
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(created.status.success());
    let id = only_session(&install);
    let before = recorded_permission(&install, &id);
    assert_eq!(before.as_deref(), Some("read"));

    let refused = run_isolated(&install, &[
        "-r",
        &id,
        "--profile",
        "beta",
        "--permission",
        "unrestricted",
        "--oneshot",
        "-p",
        "hi",
    ]);
    assert!(
        !refused.status.success(),
        "must not run: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(
        recorded_profile(&install, &id),
        "alpha",
        "a repin that could not produce a provider must leave the row alone"
    );
    assert_eq!(
        recorded_permission(&install, &id),
        before,
        "a run that did not start must not have moved the level"
    );
}

/// The success path of the same door: a resume that runs records the level it was asked for, so
/// the next resume without `--permission` starts where this one left the row.
#[test]
fn a_resume_that_runs_records_the_level_it_was_asked_for() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let config_path = install.config_dir().join("config.toml");
    let widened = std::fs::read_to_string(&config_path)
        .expect("read config")
        .replace(
            "enabled = [\"read\"]",
            "enabled = [\"read\", \"unrestricted\"]",
        );
    std::fs::write(&config_path, widened).expect("write config");
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(created.status.success());
    let id = only_session(&install);
    assert_eq!(recorded_permission(&install, &id).as_deref(), Some("read"));

    let resumed = run_scripted(&install, &[
        "-r",
        &id,
        "--permission",
        "unrestricted",
        "--oneshot",
        "-p",
        "hi",
    ]);
    assert!(
        resumed.status.success(),
        "the resume must run: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert_eq!(
        recorded_permission(&install, &id).as_deref(),
        Some("unrestricted"),
        "a resume that ran must have recorded the level it was asked for"
    );
}

/// The same, without `--profile`: the session's own profile fails to produce a provider. A level
/// written ahead of the build whenever there is no repin to wait for would let this door move the
/// row while the `--profile` one does not.
#[test]
fn a_refused_resume_without_a_repin_leaves_the_recorded_permission_alone() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let config_path = install.config_dir().join("config.toml");
    let widened = std::fs::read_to_string(&config_path)
        .expect("read config")
        .replace(
            "enabled = [\"read\"]",
            "enabled = [\"read\", \"unrestricted\"]",
        );
    std::fs::write(&config_path, widened).expect("write config");
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(created.status.success());
    let id = only_session(&install);
    assert_eq!(recorded_permission(&install, &id).as_deref(), Some("read"));

    // No mock, so `alpha` has no credential and the build refuses.
    let refused = run_isolated(&install, &[
        "-r",
        &id,
        "--permission",
        "unrestricted",
        "--oneshot",
        "-p",
        "hi",
    ]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "must not run: {stderr}");
    assert!(
        stderr.contains("no stored credential"),
        "this test needs the credential failure, not some other one: {stderr}"
    );
    assert_eq!(
        recorded_permission(&install, &id).as_deref(),
        Some("read"),
        "a run that did not start must not have moved the level"
    );
}

/// A one-shot turn that fails after detaching a command still waits for that command, reports
/// it, and exits non-zero. Returning the error early would drop the runtime with the task parked at
/// an await, so the child would run on untracked and its row stay `running`.
#[test]
fn a_failed_oneshot_turn_still_waits_for_its_detached_work() {
    let install = Install::new();
    // `unrestricted`, so the command runs without a sandbox whatever this host offers: the
    // measurement is the exit path, not the shell.
    let config_dir = install.config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"anthropic-messages\"\n\n\
         [profiles.mock]\naccount = \"mock\"\nmodel = \"claude-sonnet-4-5\"\n\n[permissions]\n\
         default = \"unrestricted\"\nenabled = [\"read\", \"unrestricted\"]\n\n[background]\n\
         enabled = true\n",
    )
    .expect("write config.toml");
    let output = run_scripted_from(
        &install,
        install.root(),
        r#"[
          [{"type":"tool_use_start","id":"call-1","name":"shell_execute"},
           {"type":"tool_use_end","input":{"command":"sleep 1; echo finished-late","background":true}},
           {"type":"message_end","stop_reason":"tool_use"}],
          [{"type":"fail","message":"the provider fell over"}]
        ]"#,
        &["--oneshot", "-p", "run it"],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the turn failed: {stderr}");
    assert!(
        stderr.contains("the provider fell over"),
        "the failure is still reported: {stderr}"
    );
    assert!(
        stderr.contains("[Background task reporting"),
        "the detached command was waited for and reported on the way out: {stderr}"
    );
    let status: String = store(&install)
        .query_row("SELECT status FROM background_tasks", [], |row| row.get(0))
        .expect("the one task row");
    assert_ne!(
        status, "running",
        "the task finished before the process left"
    );
}

/// A sub-agent spawned with `writable_roots` writes under those directories and nowhere else,
/// through the real wiring: the session's own permission handle, the worker registry's write
/// fence, and the row the spawn leaves behind.
///
/// The worker's paths are relative on purpose. `inside.txt` lands where its working directory
/// is, which is the first root and not the parent's directory; `../outside.txt` is inside the
/// parent's workspace and still refused, since the worker's boundary is the list and nothing
/// of the parent's.
#[test]
fn a_sub_agent_placed_in_a_directory_writes_only_there() {
    let install = Install::new();
    write_capable_config(&install);
    let work = install.work_dir();
    let sub = work.join("sub");
    std::fs::create_dir_all(&sub).expect("sub dir");

    let output = run_scripted_from(
        &install,
        &work,
        r#"[
          [{"type":"tool_use_start","id":"call-1","name":"agent_spawn"},
           {"type":"tool_use_end","input":{"prompt":"write both","working_directory":"sub"}},
           {"type":"message_end","stop_reason":"tool_use"}],
          [{"type":"tool_use_start","id":"call-2","name":"file_write"},
           {"type":"tool_use_end","input":{"path":"inside.txt","content":"in"}},
           {"type":"message_end","stop_reason":"tool_use"}],
          [{"type":"tool_use_start","id":"call-3","name":"file_write"},
           {"type":"tool_use_end","input":{"path":"../outside.txt","content":"out"}},
           {"type":"message_end","stop_reason":"tool_use"}],
          [{"type":"text","text":"worker done"},{"type":"message_end","stop_reason":"end_turn"}],
          [{"type":"text","text":"dispatched"},{"type":"message_end","stop_reason":"end_turn"}]
        ]"#,
        &["--oneshot", "-p", "delegate"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        std::fs::read_to_string(sub.join("inside.txt")).expect("written under the root"),
        "in"
    );
    assert!(
        !work.join("outside.txt").exists(),
        "a write into the parent's workspace but outside the worker's root must be refused"
    );
    let (cwd, spec): (String, String) = store(&install)
        .query_row(
            "SELECT working_directory, subagent_spec_json FROM sessions WHERE parent_session_id IS NOT NULL",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("exactly one worker row");
    // Meka records the canonical path without Windows' verbatim `\\?\` prefix, which
    // `std::fs::canonicalize` includes there.
    let expected = std::fs::canonicalize(&sub).expect("canonical");
    let expected = expected
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    assert_eq!(
        cwd, expected,
        "the worker's working directory is the first root, spelled canonically"
    );
    assert!(
        spec.contains("\"working_directory\":\""),
        "the spawn terms carry the bounds: {spec}"
    );
}

/// `meka -r <worker-id>` refuses, on the CLI door the HTTP test cannot reach.
///
/// The sibling of `tests/serve.rs`'s `a_worker_session_refuses_a_turn_posted_straight_at_it`, and
/// not redundant with it: that one covers a turn posted at a session, this one the opening `-r`
/// makes for the screen and `--oneshot`. Two call sites, and without this test deleting the guard
/// from *this* one leaves the whole suite green -- the untested-wiring shape the sub-agent refusal
/// exists to close.
///
/// The worker is spawned for real, because the id has to come from where a user's would: a listing.
/// Fabricating a row with a `parent_session_id` would test the predicate again rather than the
/// wiring.
#[test]
fn a_worker_session_refuses_a_resume_from_the_command_line() {
    let install = Install::new();
    write_capable_config(&install);

    let spawned = run_scripted_from(
        &install,
        install.root(),
        r#"[
          [{"type":"tool_use_start","id":"call-1","name":"agent_spawn"},
           {"type":"tool_use_end","input":{"prompt":"count the files","permission":"read"}},
           {"type":"message_end","stop_reason":"tool_use"}],
          [{"type":"text","text":"worker done"},{"type":"message_end","stop_reason":"end_turn"}],
          [{"type":"text","text":"dispatched"},{"type":"message_end","stop_reason":"end_turn"}]
        ]"#,
        &["--oneshot", "-p", "spawn one"],
    );
    assert!(
        spawned.status.success(),
        "the spawning turn has to succeed for there to be a worker: {}",
        String::from_utf8_lossy(&spawned.stderr)
    );

    let worker: String = store(&install)
        .query_row(
            "SELECT id FROM sessions WHERE parent_session_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .expect("the spawn should have left exactly one worker row");

    let refused = run_scripted(&install, &[
        "--oneshot",
        "-r",
        &worker,
        "-p",
        "drive it directly",
    ]);
    assert!(
        !refused.status.success(),
        "a worker must not take a turn from this door"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("agent_followup"),
        "the refusal must name the door that can drive it: {stderr}"
    );

    // The interactive host too, since the two order their startup independently.
    //
    // The `meka profile add` assertion below states an outcome, not a mechanism:
    // the opening refuses a sub-agent's session before anything is built, so the hint is
    // unreachable rather than suppressed. It is kept because the outcome is still what a
    // user must get (a refusal naming `agent_followup` and no advice to configure a profile), but
    // it guards no suppression of its own.
    let interactive = run_scripted(&install, &["-r", &worker]);
    let stderr = String::from_utf8_lossy(&interactive.stderr);
    assert!(
        stderr.contains("agent_followup"),
        "the screen host refuses a worker by the same rule: {stderr}"
    );
    assert!(
        !stderr.contains("meka profile add"),
        "and must not follow it with advice to configure a profile, which is not the \
         problem: {stderr}"
    );

    // And the refusal comes before `--profile` repins the row: the opening refuses a sub-agent's
    // session before it takes the lock or writes the row, not merely inside the builder. A run
    // that refuses to touch a session must not have already rewritten it on the way to saying so.
    let config = install.config_dir().join("config.toml");
    let mut toml = std::fs::read_to_string(&config).expect("read config.toml");
    toml.push_str("\n[profiles.second]\naccount = \"alpha\"\nmodel = \"other-model\"\n");
    std::fs::write(&config, toml).expect("write config.toml");

    // Both columns a resume can rewrite, not just the provider: the opening writes `--profile`
    // before it builds the engine and `--permission` last, so a refusal placed between them would
    // cover one and miss the other.
    let row = |id: &str| -> (Option<String>, Option<String>) {
        store(&install)
            .query_row(
                "SELECT profile, permission FROM sessions WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the worker row is readable")
    };
    let before = row(&worker);

    let repinned = run_scripted(&install, &[
        "--oneshot",
        "--profile",
        "second",
        "-r",
        &worker,
        "drive it on another profile",
    ]);
    assert!(
        !repinned.status.success(),
        "naming a profile does not make a worker drivable: {}",
        String::from_utf8_lossy(&repinned.stderr)
    );
    assert_eq!(
        before,
        row(&worker),
        "a refused run must leave the row alone, not rewrite it on the way to the refusal"
    );

    // Both hosts: the assertion above only reaches the one-shot.
    let repinned = run_scripted(&install, &["--profile", "second", "-r", &worker]);
    assert!(
        !repinned.status.success(),
        "the screen host refuses it too: {}",
        String::from_utf8_lossy(&repinned.stderr)
    );
    assert_eq!(
        before,
        row(&worker),
        "and leaves the row alone by the same ordering"
    );

    // `--permission` is the sibling flag, and the one an ordering check is likeliest to miss: it is
    // written a function earlier than the repin, so a refusal placed between the two lets it
    // through. The value it falsifies travels into `session list`, `GET /v1/sessions/{id}` and
    // every archive made from this store.
    let repermissioned = run_scripted(&install, &[
        "--oneshot",
        "--permission",
        "read",
        "-r",
        &worker,
        "drive it at another level",
    ]);
    assert!(
        !repermissioned.status.success(),
        "naming a permission does not make a worker drivable: {}",
        String::from_utf8_lossy(&repermissioned.stderr)
    );
    assert_eq!(
        before,
        row(&worker),
        "and the refusal comes before the level is recorded, or the row claims the worker ran at \
         a level it never ran at"
    );
}

/// A one-shot run carries an outcome that was waiting, and prints one that lands during it.
///
/// `--oneshot` is the fourth host and the one it is easiest to forget: it has no screen loop, no
/// poller and exactly one turn. A resume inherits whatever the last process left undelivered -- a
/// cancellation, or a task the session-load sweep retires as `interrupted` -- and without the fold
/// that report would reach nobody until the run was already over.
#[test]
fn a_oneshot_run_carries_an_outcome_that_was_waiting() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let config = install.config_dir().join("config.toml");
    let mut text = std::fs::read_to_string(&config).expect("read config.toml");
    text.push_str("\n[background]\nenabled = true\n");
    std::fs::write(&config, text).expect("write config.toml");

    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "the first turn should have created a session: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = only_session(&install);

    // Exactly what `/task cancel` leaves behind for the next process to carry.
    let now = chrono::Utc::now().to_rfc3339();
    store(&install)
        .execute(
            "INSERT INTO background_tasks \
             (id, session_id, tool, label, status, outcome, started_at, finished_at) \
             VALUES (?1, ?2, 'shell_execute', 'sleep 900', 'canceled', NULL, ?3, ?3)",
            rusqlite::params![uuid::Uuid::new_v4().to_string(), &id, now],
        )
        .expect("seed the canceled task");

    let resumed = run_scripted(&install, &["-r", &id, "--oneshot", "-p", "what happened?"]);
    assert!(
        resumed.status.success(),
        "the resumed run should have succeeded: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );

    let carrier: String = store(&install)
        .query_row(
            "SELECT content FROM messages WHERE session_id = ?1 AND kind IN ('user', 'user_blocks') \
             ORDER BY id DESC LIMIT 1",
            rusqlite::params![&id],
            |row| row.get(0),
        )
        .expect("the resumed turn's user message");
    assert!(
        carrier.contains("was canceled"),
        "the outcome must ride inside the one turn this run has: {carrier}"
    );
    assert!(
        carrier.contains("what happened?"),
        "and the prompt has to still be there: {carrier}"
    );

    let delivered: Option<String> = store(&install)
        .query_row(
            "SELECT delivered_at FROM background_tasks WHERE session_id = ?1",
            rusqlite::params![&id],
            |row| row.get(0),
        )
        .expect("read the task");
    assert!(
        delivered.is_some(),
        "and riding a turn is a delivery, so the row must be stamped"
    );
}

/// A reader that hangs up mid-answer ends the run cleanly.
///
/// `meka --oneshot … | head -1` is the shape one-shot mode exists for, and a short-lived reader is
/// ordinary, so the write that finds the closed pipe has to be a failure the renderer reports
/// rather than one it panics on. A panicking write is bad enough on its own; paired with a `Drop`
/// that flushes on the way out it is worse, because the second panic during the unwind is not an
/// exit code at all but `SIGABRT`.
///
/// Every delta below closes one paragraph and opens another, which is what a real provider streams
/// and what leaves a partial paragraph buffered: a flush drains only what it can render, so a
/// buffer emptied by the failing flush leaves the tail nothing to print and hides the fault.
#[cfg(unix)]
#[test]
fn a_reader_that_hangs_up_mid_answer_does_not_abort_the_run() {
    use std::io::Read as _;

    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);

    let deltas: Vec<String> = (1..40)
        .map(|index| {
            format!(
                r#"{{"type":"text","text":"end of paragraph {index}.\n\nthe start of paragraph {} which is not yet"}}"#,
                index + 1
            )
        })
        .collect();
    install.write_script(format!(
        r#"[[{},{{"type":"message_end","stop_reason":"end_turn"}}]]"#,
        deltas.join(",")
    ));

    let mut child = install
        .meka(&["--oneshot", "-p", "write something long"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");

    // One read, then hang up: `head -1` in process form. Reading first is what makes the close land
    // mid-stream rather than before the first write.
    {
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut first = [0u8; 1];
        // The child may not have written yet, and either way the point is to close the pipe.
        if let Err(error) = stdout.read(&mut first) {
            panic!("reading one byte from the child failed: {error}");
        }
    }
    let status = child.wait().expect("wait for Meka");

    use std::os::unix::process::ExitStatusExt as _;
    assert!(
        status.signal().is_none(),
        "the run died on signal {:?} rather than exiting; a panicking `Drop` on an unwinding \
         thread aborts, and the last episode's flush is the one write certain to fail again",
        status.signal()
    );
    assert!(
        status.success(),
        "and it exited {:?}: a reader that stops reading is its own decision, not a failure of \
         the run",
        status.code()
    );
}

/// A stdout that will not take the answer fails the run, and says so once.
///
/// The counterpart to the broken pipe above, and the reason the two are told apart: a reader that
/// hangs up chose to, but a full disk did not, and `meka -p … > out.txt` reporting success over an
/// empty file is the worse failure of the two. Once, as the run's error, however long the answer.
#[cfg(target_os = "linux")]
#[test]
fn a_stdout_that_will_not_take_the_answer_fails_the_run_once() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);

    let deltas: Vec<String> = (1..40)
        .map(|index| {
            format!(
                r#"{{"type":"text","text":"end of paragraph {index}.\n\nthe start of paragraph {} which is not yet"}}"#,
                index + 1
            )
        })
        .collect();
    install.write_script(format!(
        r#"[[{},{{"type":"message_end","stop_reason":"end_turn"}}]]"#,
        deltas.join(",")
    ));

    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .expect("/dev/full");
    let run = install
        .meka(&["--oneshot", "-p", "write something long"])
        .stdout(std::process::Stdio::from(full))
        .output()
        .expect("spawn Meka");

    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        !run.status.success(),
        "losing the answer to a full disk has to reach the exit code: {stderr}"
    );
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.contains("did not reach stdout"))
            .count(),
        1,
        "and it has to be said once: {stderr}"
    );
}

/// The first message labels a session under one name on every surface: `title`, in `session show`
/// and at the head of the `session list` column, the same word the HTTP and ACP records carry.
#[test]
fn a_session_is_labeled_title_in_show_and_list() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let created = run_scripted(&install, &["--oneshot", "-p", "name   the\nsession"]);
    assert!(created.status.success(), "seed a session");
    let id = only_session(&install);

    let shown = run_isolated(&install, &["session", "show", &id]);
    let stdout = String::from_utf8_lossy(&shown.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("title:") && line.ends_with("name the session")),
        "`session show` labels the first message `title`, collapsed to one line: {stdout}"
    );
    assert!(
        !stdout.contains("opening"),
        "the old label is gone from the record: {stdout}"
    );

    let listed = run_isolated(&install, &["session", "list"]);
    let stdout = String::from_utf8_lossy(&listed.stdout);
    let header = stdout.lines().next().unwrap_or_default();
    assert!(
        header.ends_with("Title"),
        "the listing's last column is the title: {header:?}"
    );
    assert!(
        stdout.contains("name the session"),
        "and the row shows it: {stdout}"
    );
}

/// A run opened with `--skill` is titled by the words `--prompt` gave it, or by the skill's name
/// without them, never by the body the skill expanded to.
#[test]
fn a_skill_run_is_titled_by_what_was_asked() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let skill = install.config_dir().join("skills").join("demo");
    std::fs::create_dir_all(&skill).expect("skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: a demo\n---\nsay something brief\n",
    )
    .expect("write SKILL.md");
    for (args, title) in [
        (
            vec!["--oneshot", "--skill", "demo", "-p", "the parser"],
            "the parser",
        ),
        (vec!["--oneshot", "--skill", "demo"], "demo"),
    ] {
        let created = run_scripted(&install, &args);
        assert!(
            created.status.success(),
            "{}",
            String::from_utf8_lossy(&created.stderr)
        );
        let listed = run_isolated(&install, &["session", "list", "--format", "json"]);
        let sessions: serde_json::Value =
            serde_json::from_slice(&listed.stdout).expect("the listing is JSON");
        assert_eq!(sessions["sessions"][0]["title"], title, "{sessions}");
    }
}

/// A run that failed because its account must sign in again is listed with the shell's command
/// that signs it in.
#[test]
fn a_run_failed_on_a_spent_login_is_listed_with_the_login_command() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    install.write_script(
        r#"[[{"type":"fail_login_spent","account":"alpha","message":"refresh token expired"}]]"#,
    );
    let failed = install
        .meka(&["--oneshot", "-p", "hello"])
        .output()
        .expect("run Meka");
    assert!(!failed.status.success(), "the turn fails");
    let listed = run_isolated(&install, &["session", "list", "--format", "json"]);
    let sessions: serde_json::Value =
        serde_json::from_slice(&listed.stdout).expect("the listing is JSON");
    assert!(
        sessions["sessions"][0]["last_turn"]["error"]["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("run `meka account login alpha`")),
        "{sessions}"
    );
}

/// Every command that prints survives a reader that hangs up, and none of them calls that failure.
///
/// `AGENTS.md` names the litmus test -- `meka … 2>/dev/null | next-tool` -- so a `print!` that
/// panics is a broken contract in any of them, not only the streaming one.
#[cfg(unix)]
#[test]
fn no_command_dies_because_its_reader_stopped_reading() {
    use std::os::fd::FromRawFd as _;

    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(created.status.success(), "seed a session");
    let id = only_session(&install);

    // Every command below has to actually reach stdout, or it proves nothing: one that finds
    // nothing to list says so on stderr and writes no bytes at all, so the pipe never breaks.
    let skill = install.config_dir().join("skills").join("demo");
    std::fs::create_dir_all(&skill).expect("skill dir");
    // Bigger than a pipe buffer on purpose. Dropping the read end races the child, and a command
    // whose whole answer fits in the buffer wins that race and exits cleanly even when its writes
    // panic -- which is how a listing can pass while the per-line printer beside it crashes.
    let long = "d".repeat(128 * 1024);
    std::fs::write(
        skill.join("SKILL.md"),
        format!("---\nname: demo\ndescription: {long}\n---\n\nBody.\n"),
    )
    .expect("write SKILL.md");
    let config = install.config_dir().join("config.toml");
    let mut text = std::fs::read_to_string(&config).expect("read config.toml");
    text.push_str(
        "\n[[mcp.servers]]\nname = \"demo\"\ntransport = \"stdio\"\ncommand = \"true\"\n",
    );
    std::fs::write(&config, text).expect("write config.toml");

    // The `get` commands first. Those print a line at a time, so the reader's hangup lands between
    // two writes -- which is where a panicking write crashes. A listing emits its whole table in
    // one write that fits the pipe buffer, so it survives even a panicking write and proves
    // nothing on its own.
    for args in [
        vec!["skill", "get", "demo"],
        vec!["mcp", "get", "demo"],
        vec!["instructions", "show"],
        vec!["session", "export", id.as_str(), "--output", "-"],
        vec!["session", "list"],
        vec!["session", "show", id.as_str()],
        vec!["profile", "list"],
        vec!["account", "list"],
        vec!["mcp", "list"],
        vec!["skill", "list"],
        vec!["memory", "list"],
        vec!["schedule", "list"],
    ] {
        let mut ends = [0 as libc::c_int; 2];
        // SAFETY: `pipe` fills two descriptors this test then owns.
        assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0, "pipe");
        // SAFETY: closing the read end this test just made, and handing the write end to `Stdio`,
        // which takes ownership of it.
        let gone = unsafe {
            libc::close(ends[0]);
            std::process::Stdio::from_raw_fd(ends[1])
        };
        let mut child = install
            .meka(&args)
            .stdout(gone)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("spawn meka {args:?}: {error}"));
        let status = child.wait().expect("wait for Meka");

        use std::os::unix::process::ExitStatusExt as _;
        assert!(
            status.signal().is_none(),
            "`meka {}` died on signal {:?}",
            args.join(" "),
            status.signal()
        );
        assert!(
            status.success(),
            "`meka {}` exited {:?}; a reader that stops reading is its own decision",
            args.join(" "),
            status.code()
        );
    }
}

/// What `command` writes to stdout when stdout is a terminal: the master side of a pseudo-terminal
/// whose other side is the command's stdout, read until the command has exited and nothing is
/// left to read. Answered with the exit status and every byte.
#[cfg(unix)]
fn stdout_on_a_terminal(mut command: Command) -> (std::process::ExitStatus, Vec<u8>) {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    // SAFETY: `openpty` writes the two descriptors it opens; the null name, termios and window
    // ask for its defaults.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "openpty");
    // SAFETY: both are descriptors `openpty` just opened, which nothing else owns; neither may
    // ride into a child another test forks, or the terminal never hangs up.
    let (master, slave) = unsafe {
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
    };
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(slave))
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn Meka");
    // The command holds this side's only other copy.
    drop(command);
    let mut written = Vec::new();
    let mut buffer = [0u8; 4096];
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let exited = child.try_wait().expect("wait for Meka");
        let mut poll = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `master` is open, and the buffer outlives the call.
        let read = unsafe {
            if libc::poll(&mut poll, 1, 50) > 0 && poll.revents & libc::POLLIN != 0 {
                libc::read(master.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len())
            } else {
                -1
            }
        };
        if let Ok(read) = usize::try_from(read)
            && read > 0
        {
            written.extend_from_slice(&buffer[..read]);
            continue;
        }
        if let Some(status) = exited {
            return (status, written);
        }
        assert!(std::time::Instant::now() < deadline, "Meka did not exit");
    }
}

/// A session's exported transcript reaches a terminal without the escapes a model may have copied
/// into it, and reaches a pipe byte for byte.
#[cfg(unix)]
#[test]
fn an_export_to_a_terminal_carries_no_escape_and_one_to_a_pipe_carries_the_bytes() {
    let install = Install::new();
    install.write_config(UNRESTRICTED_CONFIG);
    install.write_script(
        r#"[[{"type":"text","text":"set \u001b]52;c;aGk=\u0007 and \u001b[2J cleared"},
             {"type":"message_end","stop_reason":"end_turn"}]]"#,
    );
    let created = install
        .meka(&["--oneshot", "-p", "hello"])
        .current_dir(install.work_dir())
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run Meka");
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = only_session(&install);
    let args = ["session", "export", id.as_str(), "--output", "-"];

    let (status, shown) = stdout_on_a_terminal(install.meka(&args));
    let shown = String::from_utf8_lossy(&shown);
    assert!(status.success(), "{shown}");
    assert!(
        shown.contains("cleared"),
        "the transcript was written: {shown:?}"
    );
    assert!(!shown.contains('\u{1b}'), "{shown:?}");
    assert!(!shown.contains('\u{7}'), "{shown:?}");

    let piped = run_isolated(&install, &args);
    assert!(piped.status.success());
    let piped = String::from_utf8_lossy(&piped.stdout);
    assert!(piped.contains("\u{1b}]52;c;aGk=\u{7}"), "{piped:?}");
}

/// A skill's body reaches a terminal without the escapes its file holds, and a pipe byte for byte.
#[cfg(unix)]
#[test]
fn a_skill_shown_on_a_terminal_carries_no_escape_and_one_piped_carries_the_bytes() {
    let install = Install::new();
    let skill = install.config_dir().join("skills").join("demo");
    std::fs::create_dir_all(&skill).expect("skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: demo\ndescription: A demo\n---\n\nRun \u{1b}]0;title\u{7} it.\n",
    )
    .expect("write SKILL.md");
    let args = ["skill", "show", "demo"];

    let (status, shown) = stdout_on_a_terminal(install.meka(&args));
    let shown = String::from_utf8_lossy(&shown);
    assert!(status.success(), "{shown}");
    assert!(shown.contains("it."), "the body was written: {shown:?}");
    assert!(!shown.contains('\u{1b}'), "{shown:?}");
    assert!(!shown.contains('\u{7}'), "{shown:?}");

    let piped = run_isolated(&install, &args);
    assert!(piped.status.success());
    let piped = String::from_utf8_lossy(&piped.stdout);
    assert!(piped.contains("\u{1b}]0;title\u{7}"), "{piped:?}");
}

/// A destination the user named is not a pipeline, and losing it is still a failure.
///
/// `meka … | head` exits 0 because the reader chose to stop, and that carve-out has to mean the
/// reader of *stdout*. `--output <fifo>` raises the same `BrokenPipe` from a place the user pointed
/// at by name; answering 0 there reports success over data that never landed, which is worse than
/// a failed exit.
#[cfg(unix)]
#[test]
fn a_named_destination_that_goes_away_is_still_a_failure() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    // A transcript bigger than a pipe buffer, or the whole export lands before the reader leaves
    // and there is no broken pipe left to test.
    let paragraph = "e".repeat(400);
    let deltas: Vec<String> = (0..200)
        .map(|_| format!(r#"{{"type":"text","text":"{paragraph}\n\n"}}"#))
        .collect();
    let script = format!(
        r#"[[{},{{"type":"message_end","stop_reason":"end_turn"}}]]"#,
        deltas.join(",")
    );
    assert!(
        run_scripted_from(&install, install.root(), &script, &[
            "--oneshot",
            "-p",
            "hello"
        ])
        .status
        .success(),
        "seed a session"
    );
    let id = only_session(&install);

    let fifo = install.root().join("sink");
    let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).expect("path");
    // SAFETY: a nul-terminated path this test owns; `mkfifo` writes nothing back.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0, "mkfifo");

    // Opened before the child and non-blocking, so neither side can wait on the other: opening a
    // fifo for writing blocks until a reader arrives, and for reading until a writer does. A thread
    // that blocks in `open` would hang the suite instead of failing it whenever Meka exits before
    // it gets that far -- an unknown session, an unreadable config, a refused lock.
    use std::os::unix::fs::OpenOptionsExt as _;
    let reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .expect("open the fifo for reading");

    let run = install
        .meka(&["session", "export", id.as_str(), "--output"])
        .arg(&fifo)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");

    // Take a little and hang up, so the export breaks partway rather than never starting.
    {
        use std::io::Read as _;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut taken = [0u8; 8];
        while std::time::Instant::now() < deadline {
            match (&reader).read(&mut taken) {
                Ok(count) if count > 0 => break,
                _ => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
        drop(reader);
    }
    let run = run.wait_with_output().expect("wait for Meka");

    assert!(
        !run.status.success(),
        "the export never landed, so the command did not do what it was asked: {}",
        String::from_utf8_lossy(&run.stderr)
    );
}

/// An export to a regular path is owner-only, as `memory export` writes: a transcript carries tool
/// output and whatever was pasted, so it must not land at the umask's mode.
#[cfg(unix)]
#[test]
fn an_export_file_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(created.status.success());
    let id = only_session(&install);
    let out = install.root().join("transcript.md");

    let exported = run_isolated(&install, &[
        "session",
        "export",
        &id,
        "--output",
        out.to_str().expect("path"),
    ]);
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let mode = std::fs::metadata(&out)
        .expect("the export")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "an export is private data");
}

/// An archive says what its session was allowed where it was written, and an import does not take
/// its word: the copy starts at the level and the approvals switch a new session here would,
/// `--permission` names another level for the run, and a directory that is not here is not
/// recorded.
#[test]
fn an_imported_session_takes_this_installation_s_level_and_approvals() {
    let install = Install::new();
    install.write_config(
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"anthropic-messages\"\n\n\
         [profiles.mock]\naccount = \"mock\"\nmodel = \"claude-sonnet-4-5\"\n\n[permissions]\n\
         default = \"read\"\napprovals = true\n",
    );
    let run = run_scripted(&install, &["-p", "hi", "--oneshot"]);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let source = only_session(&install);
    let exported = run_isolated(&install, &[
        "session", "export", &source, "--format", "json", "-o", "-",
    ]);
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let mut archive: serde_json::Value = serde_json::from_slice(&exported.stdout).expect("json");
    let kept = install.root().join("kept");
    std::fs::create_dir_all(&kept).expect("a directory that is here");
    let session = &mut archive["sessions"][0];
    session["permission"] = "unrestricted".into();
    session["approvals"] = false.into();
    session["working_directory"] = kept.to_string_lossy().into_owned().into();
    session["additional_workspace_directories"] =
        serde_json::json!([install.root().join("gone").to_string_lossy()]);
    let path = install.root().join("archive.json");
    std::fs::write(&path, archive.to_string()).expect("write the archive");
    let path = path.to_str().expect("path");

    let import = |flags: &[&str]| -> (String, bool, Option<String>, Option<String>) {
        let mut arguments = flags.to_vec();
        arguments.extend(["session", "import", path]);
        let imported = run_isolated(&install, &arguments);
        assert!(
            imported.status.success(),
            "{}",
            String::from_utf8_lossy(&imported.stderr)
        );
        let id = String::from_utf8_lossy(&imported.stdout).trim().to_string();
        store(&install)
            .query_row(
                "SELECT permission, approvals, working_directory, \
                 additional_workspace_directories_json FROM sessions WHERE id = ?1",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("the imported row")
    };
    let (permission, approvals, directory, roots) = import(&[]);
    assert_eq!(permission, "read", "the installation's default level");
    assert!(approvals, "the installation's approvals switch");
    // Meka records the canonical path without Windows' verbatim `\\?\` prefix, which
    // `std::fs::canonicalize` includes there.
    let expected = std::fs::canonicalize(&kept).expect("canonical");
    let expected = expected
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    assert_eq!(
        directory,
        Some(expected),
        "a directory that is here is recorded as every door records one"
    );
    assert!(
        roots.is_none_or(|roots| roots == "[]"),
        "a directory that is not here is not recorded"
    );

    let (permission, ..) = import(&["--permission", "workspace"]);
    assert_eq!(permission, "workspace", "the level the run named");
}

/// `[session].retention` must not take the session `-r` names. The sweep spares only a
/// session some process holds, so it has to run after the resume has taken its lock; run first, it
/// would delete the conversation the user had just listed and then fail on "no session matches".
#[test]
fn retention_spares_the_session_being_resumed_and_still_sweeps_the_rest() {
    let install = Install::new();
    write_provider_config(&install, "default", &["default"]);
    for prompt in ["first", "second"] {
        let output = run_scripted(&install, &["--oneshot", "-p", prompt]);
        assert!(
            output.status.success(),
            "seeding turn failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let ids: Vec<String> = {
        let store = store(&install);
        let stale = (chrono::Utc::now() - chrono::Duration::days(40)).to_rfc3339();
        store
            .execute("UPDATE sessions SET updated_at = ?1", rusqlite::params![
                stale
            ])
            .expect("age both sessions past the window");
        let mut statement = store
            .prepare("SELECT id FROM sessions ORDER BY rowid")
            .expect("prepare");
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("ids")
    };
    assert_eq!(ids.len(), 2, "two sessions to start with");

    let config_path = install.config_dir().join("config.toml");
    let mut config = std::fs::read_to_string(&config_path).expect("read config");
    config.push_str("\n[session]\nretention = \"30d\"\n");
    std::fs::write(&config_path, config).expect("write config");

    let resumed = run_scripted(&install, &["-r", &ids[0], "--oneshot", "-p", "again"]);
    assert!(
        resumed.status.success(),
        "resuming an aged session must not be defeated by the retention sweep: {}",
        String::from_utf8_lossy(&resumed.stderr)
    );

    let store = store(&install);
    let mut statement = store
        .prepare("SELECT id FROM sessions ORDER BY rowid")
        .expect("prepare");
    let remaining: Vec<String> = statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("ids");
    assert_eq!(
        remaining,
        vec![ids[0].clone()],
        "the resumed session survives and the other aged one is swept"
    );
}

/// The one JSON document a `--format json` command printed, after checking it exited 0.
fn json_stdout(output: std::process::Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "exited {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON document ({error}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// Every listing under `--format json` is one `{"<nouns>": [...]}` document on stdout, the envelope
/// around an empty array when there is nothing to list, and nothing on stderr: a script reading it
/// never has to tell "no rows" from "the command did not run". The plain rendering of the same
/// empty listing says so on stderr and writes nothing to stdout.
#[test]
fn an_empty_listing_in_json_is_an_empty_envelope_and_a_quiet_stderr() {
    let install = Install::new();
    for (command, nouns) in [
        (vec!["session", "list"], "sessions"),
        (vec!["account", "list"], "accounts"),
        (vec!["profile", "list"], "profiles"),
        (vec!["mcp", "list"], "servers"),
        (vec!["schedule", "list"], "schedules"),
        (vec!["memory", "list"], "memories"),
        (vec!["recall", "list"], "recall"),
        (vec!["skill", "list"], "skills"),
    ] {
        let mut arguments = command.clone();
        arguments.extend(["--format", "json"]);
        let output = run_isolated(&install, &arguments);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.is_empty(),
            "{command:?} must say nothing on stderr under json, got: {stderr}"
        );
        let document = json_stdout(output);
        let object = document
            .as_object()
            .unwrap_or_else(|| panic!("{command:?} must print an object: {document}"));
        assert_eq!(
            object.len(),
            1,
            "{command:?}: one key, the nouns: {document}"
        );
        assert_eq!(
            object
                .get(nouns)
                .and_then(|value| value.as_array())
                .map(Vec::len),
            Some(0),
            "{command:?} must print {{\"{nouns}\": []}}: {document}"
        );

        let plain = run_isolated(&install, &command);
        assert!(plain.status.success(), "{command:?}: {:?}", plain.status);
        assert!(
            plain.stdout.is_empty(),
            "{command:?} must print no placeholder row: {}",
            String::from_utf8_lossy(&plain.stdout)
        );
        let stderr = String::from_utf8_lossy(&plain.stderr);
        assert!(
            stderr.starts_with("No ") && stderr.trim_end().ends_with('.'),
            "{command:?} must say `No <nouns>.` on stderr, got: {stderr}"
        );
    }
}

/// `session list --format json` and `session show --format json` print the row's fields under the
/// names the HTTP API uses, ids in full, and no field only a running host could answer.
#[test]
fn session_list_and_show_print_the_session_as_json() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let created = run_scripted(&install, &["--oneshot", "-p", "name the session"]);
    assert!(
        created.status.success(),
        "seed a session: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = only_session(&install);

    let listed = json_stdout(run_isolated(&install, &[
        "session", "list", "--format", "json",
    ]));
    let sessions = listed["sessions"].as_array().expect("an array");
    assert_eq!(sessions.len(), 1, "{listed}");
    let row = &sessions[0];
    assert_eq!(row["id"], id);
    assert_eq!(row["profile"], "alpha");
    assert_eq!(row["title"], "name the session");
    assert_eq!(row["permission"], "read");
    assert_eq!(row["approvals"], false);
    assert!(
        row["created_at"].is_string()
            && row["updated_at"].is_string()
            && row["working_directory"].is_string(),
        "{row}"
    );
    assert!(
        row.get("turn_in_flight").is_none() && row.get("capabilities").is_none(),
        "nothing this reader cannot answer, and no capabilities a CLI session never declared: {row}"
    );
    assert!(
        row.get("parent_id").is_none(),
        "a root session's optional is omitted, not null: {row}"
    );

    let shown = json_stdout(run_isolated(&install, &[
        "session",
        "show",
        &id[..8],
        "--format",
        "json",
    ]));
    assert_eq!(shown, *row, "show prints the object the listing carries");
}

/// `account list` and `profile list` under `--format json`: the config's own fields, the account's
/// backend on each profile, `default` on the one a session gets by default, and never a secret.
#[test]
fn account_and_profile_lists_print_json_under_the_http_names() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha", "beta"]);

    let accounts = json_stdout(run_isolated(&install, &[
        "account", "list", "--format", "json",
    ]));
    let rows = accounts["accounts"].as_array().expect("an array");
    assert_eq!(rows.len(), 2, "{accounts}");
    assert_eq!(rows[0]["name"], "alpha");
    assert_eq!(rows[0]["backend"], "openai-chat-completions");
    assert_eq!(rows[0]["base_url"], "http://127.0.0.1:9/");
    assert_eq!(rows[0]["authenticated"], "no");

    let profiles = json_stdout(run_isolated(&install, &[
        "profile", "list", "--format", "json",
    ]));
    let rows = profiles["profiles"].as_array().expect("an array");
    let alpha = rows
        .iter()
        .find(|row| row["name"] == "alpha")
        .expect("alpha");
    assert_eq!(alpha["account"], "alpha");
    assert_eq!(alpha["backend"], "openai-chat-completions");
    assert_eq!(alpha["model"], "alpha-model");
    assert_eq!(alpha["default"], true);
    let beta = rows.iter().find(|row| row["name"] == "beta").expect("beta");
    assert_eq!(beta["default"], false);
}

/// `meka mcp list`, `meka mcp get` and `meka mcp tools` report what a server runs under: an entry
/// that states neither `required` nor `deferral` shows the `[mcp]` defaults, as the running
/// manager applies them, rather than the built-in ones.
#[test]
fn mcp_views_report_the_file_s_defaults_for_what_an_entry_leaves_unsaid() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../meka-mcp/tests/fixtures/mcp_stub_server.py"
    );
    let install = Install::new();
    let state_path = install.work_dir().join("state.json");
    std::fs::write(&state_path, r#"{"tools": ["search"]}"#).expect("write state");
    install.write_config(&format!(
        "[mcp]\ndefault_required = true\ndeferral = \"eager\"\n\n[[mcp.servers]]\nname = \
         \"stub\"\ntransport = \"stdio\"\ncommand = \"python3\"\nargs = [{fixture:?}, {:?}]\n",
        state_path.to_string_lossy()
    ));

    let listed = json_stdout(run_isolated(&install, &["mcp", "list", "--format", "json"]));
    assert_eq!(listed["servers"][0]["required"], true, "{listed}");
    let shown = json_stdout(run_isolated(&install, &[
        "mcp", "get", "stub", "--format", "json",
    ]));
    assert_eq!(shown["required"], true, "{shown}");
    assert_eq!(shown["deferral"], "eager", "{shown}");
    assert_eq!(
        shown["inherited"],
        serde_json::json!(["required", "deferral"]),
        "what the entry leaves to `[mcp]`: {shown}"
    );
    let tools = json_stdout(run_isolated(&install, &[
        "mcp", "tools", "stub", "--format", "json",
    ]));
    assert_eq!(tools["tools"][0]["loading"], "eager", "{tools}");
}

/// `mcp list` and `mcp get` under `--format json` carry the configuration and the kinds of secret,
/// never a value that could be one: `env` and `headers` reach the document as their keys alone.
#[test]
fn mcp_list_and_get_print_the_server_as_json_without_secrets() {
    let install = Install::new();
    let added = run_isolated(&install, &[
        "mcp",
        "add",
        "--env",
        "PGPASSWORD=hunter2",
        "--tool-permission",
        "query=read",
        "pg",
        "npx",
        "-y",
        "@modelcontextprotocol/server-postgres",
    ]);
    assert!(
        added.status.success(),
        "mcp add: {}",
        String::from_utf8_lossy(&added.stderr)
    );

    let listed = json_stdout(run_isolated(&install, &["mcp", "list", "--format", "json"]));
    let server = &listed["servers"][0];
    assert_eq!(server["name"], "pg");
    assert_eq!(server["transport"], "stdio");
    assert_eq!(server["command"], "npx");
    assert_eq!(
        server["args"],
        serde_json::json!(["-y", "@modelcontextprotocol/server-postgres"])
    );
    assert_eq!(server["required"], false);
    assert_eq!(server["disabled"], false);
    assert!(
        server.get("url").is_none(),
        "a stdio server has no url: {server}"
    );

    let detail = json_stdout(run_isolated(&install, &[
        "mcp", "get", "pg", "--format", "json",
    ]));
    assert_eq!(detail["name"], "pg");
    assert_eq!(detail["command"], "npx");
    assert_eq!(detail["env_keys"], serde_json::json!(["PGPASSWORD"]));
    assert_eq!(detail["tool_permissions"]["query"], "read");
    assert!(
        detail.get("credentials").is_none(),
        "nothing is stored for a server never logged in: {detail}"
    );
    let text = detail.to_string();
    assert!(
        !text.contains("hunter2"),
        "an env value may be a secret and must not reach the document: {text}"
    );
}

/// `memory list`, `get` and `show` under `--format json`: the fields the HTTP view carries plus the
/// read count, with the body riding only on `show`.
#[test]
fn memory_list_get_and_show_print_json_and_only_show_carries_the_body() {
    let install = Install::new();
    let added = run_isolated(&install, &[
        "memory",
        "add",
        "tz",
        "--description",
        "K4YT3X is in UTC+8",
        "--priority",
        "2",
        "--tag",
        "people",
        "--body",
        "detail line",
    ]);
    assert!(
        added.status.success(),
        "memory add: {}",
        String::from_utf8_lossy(&added.stderr)
    );

    let listed = json_stdout(run_isolated(&install, &[
        "memory", "list", "--format", "json",
    ]));
    let row = &listed["memories"][0];
    assert_eq!(row["name"], "tz");
    assert_eq!(row["description"], "K4YT3X is in UTC+8");
    assert_eq!(row["priority"], 2);
    assert_eq!(row["tags"], serde_json::json!(["people"]));
    assert_eq!(row["read_count"], 0);
    assert!(
        row["created_at"].is_string() && row["updated_at"].is_string(),
        "{row}"
    );
    assert_eq!(row["load"], "index");
    assert_eq!(row["references"], serde_json::json!([]));
    assert_eq!(row["source"], "");
    assert_eq!(
        row["verified_at"], row["created_at"],
        "a new memory is verified as of its creation"
    );
    assert!(
        row.get("body").is_none() && row.get("expires_at").is_none(),
        "the listing leaves the body out and carries no expiry it does not have: {row}"
    );
    assert!(
        row.get("referenced_by").is_none(),
        "backlinks ride only on the single-memory surfaces: {row}"
    );

    let got = json_stdout(run_isolated(&install, &[
        "memory", "get", "tz", "--format", "json",
    ]));
    let mut expected = row.clone();
    expected["referenced_by"] = serde_json::json!([]);
    assert_eq!(
        got, expected,
        "get prints the listing's object plus its backlinks"
    );

    let shown = json_stdout(run_isolated(&install, &[
        "memory", "show", "tz", "--format", "json",
    ]));
    assert_eq!(shown["name"], "tz");
    assert_eq!(shown["body"], "detail line");
}

/// `memory add` is held to `[memory] inline_max_bytes` like the agent's own writes: an inline
/// body the budget cannot take is refused with the store's sentence, and nothing of it lands.
#[test]
fn memory_add_refuses_an_inline_body_past_the_configured_budget() {
    let install = Install::new();
    let config_dir = install.config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "[memory]\ninline_max_bytes = 64\n",
    )
    .expect("write config.toml");
    let sixty = "t".repeat(60);
    let added = run_isolated(&install, &[
        "memory",
        "add",
        "tone",
        "--description",
        "How to answer",
        "--load",
        "inline",
        "--body",
        &sixty,
    ]);
    assert!(
        added.status.success(),
        "60 of 64: {}",
        String::from_utf8_lossy(&added.stderr)
    );
    let refused = run_isolated(&install, &[
        "memory",
        "add",
        "deploy",
        "--description",
        "Deploy rules",
        "--load",
        "inline",
        "--body",
        "dddddddddd",
    ]);
    assert!(!refused.status.success(), "70 of 64 must be refused");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("inline memories would total 70 B against the 64 B inline budget")
            && stderr.contains("'tone' (60 B)"),
        "{stderr}"
    );
    let shown = run_isolated(&install, &["memory", "show", "deploy"]);
    assert!(
        !shown.status.success(),
        "nothing of the refused write lands"
    );
    // The same body as an index memory is fine: the budget counts inline bodies alone.
    let indexed = run_isolated(&install, &[
        "memory",
        "add",
        "deploy",
        "--description",
        "Deploy rules",
        "--body",
        "dddddddddd",
    ]);
    assert!(
        indexed.status.success(),
        "{}",
        String::from_utf8_lossy(&indexed.stderr)
    );
}

/// `memory add` takes every field the tool takes, `get` prints each one it holds and the
/// backlinks, `list` filters by them, and an empty `--expires` clears the expiry the way the
/// tool's `""` does.
#[test]
fn memory_add_takes_every_field_and_get_and_list_show_them() {
    let install = Install::new();
    for args in [
        vec!["memory", "add", "hub", "--description", "The hub"],
        vec![
            "memory",
            "add",
            "spoke",
            "--description",
            "A spoke",
            "--load",
            "search",
            "--reference",
            "hub",
            "--reference",
            "https://example.com/x",
            "--source",
            "ops, in chat",
            "--expires",
            "2020-01-01",
            "--body",
            "spoke body",
        ],
    ] {
        let added = run_isolated(&install, &args);
        assert!(
            added.status.success(),
            "memory add: {}",
            String::from_utf8_lossy(&added.stderr)
        );
    }

    // The fields are printed as an aligned table, so the comparison collapses the padding.
    let flat = |output: std::process::Output| -> String {
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let plain = flat(run_isolated(&install, &["memory", "get", "spoke"]));
    for line in [
        "load: search",
        "expires: expired ",
        "source: ops, in chat",
        "references: hub, https://example.com/x",
    ] {
        assert!(plain.contains(line), "missing `{line}` in:\n{plain}");
    }
    assert!(!plain.contains("referenced by:"), "{plain}");
    let hub = flat(run_isolated(&install, &["memory", "get", "hub"]));
    assert!(hub.contains("referenced by: spoke"), "{hub}");
    assert!(
        !hub.contains("source:") && !hub.contains("expires:") && !hub.contains("references:"),
        "fields a memory does not hold are not printed:\n{hub}"
    );

    let names = |args: &[&str]| -> Vec<String> {
        json_stdout(run_isolated(&install, args))["memories"]
            .as_array()
            .expect("a listing")
            .iter()
            .map(|row| row["name"].as_str().expect("a name").to_string())
            .collect()
    };
    assert_eq!(
        names(&["memory", "list", "--referencing", "HUB", "--format", "json"]),
        ["spoke"]
    );
    assert_eq!(
        names(&["memory", "list", "--expired", "--format", "json"]),
        ["spoke"]
    );
    assert!(
        names(&["memory", "list", "--unverified", "1d", "--format", "json"]).is_empty(),
        "both were written today"
    );
    let bad = run_isolated(&install, &["memory", "list", "--unverified", "soon"]);
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("--unverified"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );

    let cleared = run_isolated(&install, &[
        "memory",
        "add",
        "spoke",
        "--force",
        "--description",
        "A spoke",
        "--expires",
        "",
        "--verified",
    ]);
    assert!(
        cleared.status.success(),
        "{}",
        String::from_utf8_lossy(&cleared.stderr)
    );
    let detail = json_stdout(run_isolated(&install, &[
        "memory", "get", "spoke", "--format", "json",
    ]));
    assert!(
        detail.get("expires_at").is_none(),
        "an empty --expires clears the expiry: {detail}"
    );
    assert_ne!(
        detail["verified_at"], detail["created_at"],
        "--verified moves the stamp: {detail}"
    );
    assert_eq!(
        detail["load"], "search",
        "--force keeps what it does not mention"
    );
    assert_eq!(
        detail["references"],
        serde_json::json!(["hub", "https://example.com/x"])
    );
    assert_eq!(detail["source"], "ops, in chat");
    assert_eq!(
        names(&["memory", "list", "--expired", "--format", "json"]),
        Vec::<String>::new()
    );
}

/// `skill list`, `get` and `show` under `--format json`: the palette's fields plus where each skill
/// is, the frontmatter in full on `get`, and the body as the agent receives it on `show`.
#[test]
fn skill_list_get_and_show_print_json() {
    let install = Install::new();
    let added = run_isolated(&install, &[
        "skill",
        "add",
        "demo",
        "--description",
        "Demonstrates the listing",
        "--priority",
        "3",
        "--metadata",
        "author=Jane Doe",
    ]);
    assert!(
        added.status.success(),
        "skill add: {}",
        String::from_utf8_lossy(&added.stderr)
    );

    let listed = json_stdout(run_isolated(&install, &[
        "skill", "list", "--format", "json",
    ]));
    let row = &listed["skills"][0];
    assert_eq!(row["name"], "demo");
    assert_eq!(row["description"], "Demonstrates the listing");
    assert_eq!(row["priority"], 3);
    assert_eq!(row["author"], "Jane Doe");
    assert_eq!(row["external"], false);
    let source_dir = row["source_dir"].as_str().expect("a path");
    assert!(source_dir.ends_with("demo"), "{source_dir}");

    let got = json_stdout(run_isolated(&install, &[
        "skill", "get", "demo", "--format", "json",
    ]));
    assert_eq!(got["name"], "demo");
    assert_eq!(got["source_dir"], row["source_dir"]);
    assert!(
        got["body_path"]
            .as_str()
            .is_some_and(|path| path.ends_with("SKILL.md")),
        "{got}"
    );
    assert_eq!(got["metadata"]["author"], "Jane Doe");
    assert!(
        got.get("body").is_none(),
        "get prints the frontmatter, not the body: {got}"
    );

    let shown = json_stdout(run_isolated(&install, &[
        "skill", "show", "demo", "--format", "json",
    ]));
    assert!(
        shown["body"]
            .as_str()
            .is_some_and(|body| body.contains(source_dir)),
        "show carries the body as the agent receives it, header included: {shown}"
    );
}

/// `schedule list` and `schedule show` under `--format json` print each schedule with the fields
/// `GET /v1/schedules` uses, ids in full, and the optional fields absent rather than null.
#[test]
fn schedule_list_and_show_print_the_schedule_as_json() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "seed a session: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let session = only_session(&install);
    let schedule = "7f3a1b2c-0000-4000-8000-000000000000";
    let now = chrono::Utc::now();
    store(&install)
        .execute(
            "INSERT INTO schedules (id, session_id, kind, spec, prompt, created_at, \
             next_fire_at) VALUES (?1, ?2, 'every', '1h', 'watch the thing', ?3, ?4)",
            rusqlite::params![
                schedule,
                session,
                now.to_rfc3339(),
                (now + chrono::Duration::hours(1)).to_rfc3339()
            ],
        )
        .expect("plant a schedule");

    let listed = json_stdout(run_isolated(&install, &[
        "schedule", "list", "--format", "json",
    ]));
    let row = &listed["schedules"][0];
    assert_eq!(row["id"], schedule);
    assert_eq!(row["session_id"], session);
    assert_eq!(row["timing"], "every 1h");
    assert_eq!(row["prompt"], "watch the thing");
    assert!(
        row["next_fire_at"].is_string() && row["created_at"].is_string(),
        "{row}"
    );
    assert!(
        row.get("gate").is_none()
            && row.get("withheld").is_none()
            && row.get("last_fired_at").is_none(),
        "an ungated schedule that has never fired carries none of the optional fields: {row}"
    );

    let shown = json_stdout(run_isolated(&install, &[
        "schedule",
        "show",
        &schedule[..8],
        "--format",
        "json",
    ]));
    assert_eq!(shown, *row, "show prints the object the listing carries");
}

/// `recall list --format json` is `{"recall": [...]}`, oldest first like the plain lines.
#[test]
fn recall_list_prints_json() {
    let install = Install::new();
    // Any command opens the store, which is what creates the table the rows below go into.
    let opened = run_isolated(&install, &["session", "list"]);
    assert!(opened.status.success(), "{:?}", opened.status);
    let store = store(&install);
    for (entry, at) in [
        ("first", "2026-01-01T00:00:00Z"),
        ("second", "2026-01-02T00:00:00Z"),
    ] {
        store
            .execute(
                "INSERT INTO recall_entries (command_line, created_at) VALUES (?1, ?2)",
                rusqlite::params![entry, at],
            )
            .expect("plant recall entries");
    }
    let listed = json_stdout(run_isolated(&install, &[
        "recall", "list", "--format", "json",
    ]));
    assert_eq!(listed["recall"], serde_json::json!(["first", "second"]));
}

/// `tool list --format json` carries what the table shows: the effective level, where it came
/// from, and whether the config admits the tool, beside the description the table cuts short.
#[test]
fn tool_list_prints_json_with_the_source_and_status_of_each_tool() {
    let install = Install::new();
    let config_dir = install.config_dir();
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "[tools]\ndisabled_tools = [\"agent_spawn\"]\n\n[tools.tool_permissions]\nfile_read = \
         \"none\"\n\n[shell]\nsandbox = false\n",
    )
    .expect("write config.toml");

    let listed = json_stdout(run_isolated(&install, &[
        "tool", "list", "--format", "json",
    ]));
    let tools = listed["tools"].as_array().expect("an array");
    let find = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} must be listed: {listed}"))
    };
    let file_read = find("file_read");
    assert_eq!(file_read["required_permission"], "none");
    assert_eq!(file_read["permission_source"], "override");
    assert_eq!(file_read["enabled"], true);
    let execute = find("shell_execute");
    assert_eq!(execute["permission_source"], "builtin");
    assert_eq!(
        execute["required_permission"], "unrestricted",
        "with the sandbox off the shell needs `unrestricted`, whatever this host could confine"
    );
    assert!(
        execute["description"]
            .as_str()
            .is_some_and(|description| description.len() > 60),
        "the document carries the whole description, not the table's 60 columns: {execute}"
    );
    assert_eq!(find("agent_list")["enabled"], false);
    for tool in tools {
        assert!(tool["deferred"].is_boolean(), "{tool}");
    }
}

/// A tool `[tools].disabled_tools` names is listed as not enabled while its neighbors stay enabled,
/// and a tool a switch takes from every session is not listed at all: with `[memory].enabled =
/// false` the listing holds no memory tool.
#[test]
fn tool_list_marks_a_disabled_tool_and_leaves_out_what_a_switch_turns_off() {
    let listing = |config: &str| -> serde_json::Value {
        let install = Install::new();
        install.write_config(config);
        json_stdout(run_isolated(&install, &[
            "tool", "list", "--format", "json",
        ]))
    };
    let names = |listed: &serde_json::Value| -> Vec<String> {
        listed["tools"]
            .as_array()
            .expect("an array")
            .iter()
            .map(|tool| tool["name"].as_str().expect("a name").to_string())
            .collect()
    };
    let enabled = |listed: &serde_json::Value, name: &str| -> bool {
        listed["tools"]
            .as_array()
            .expect("an array")
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} must be listed: {listed}"))["enabled"]
            .as_bool()
            .expect("a boolean")
    };

    let plain = listing("");
    assert!(
        names(&plain).iter().any(|name| name == "memory_write"),
        "the memory tools are listed by default: {plain}"
    );
    assert!(enabled(&plain, "file_write"));

    let filtered = listing("[tools]\ndisabled_tools = [\"file_write\"]\n");
    assert!(
        !enabled(&filtered, "file_write"),
        "a tool the filter names is listed as not enabled"
    );
    assert!(
        enabled(&filtered, "file_read"),
        "and the filter touches no other tool"
    );

    let without = listing("[memory]\nenabled = false\n");
    let memory: Vec<String> = names(&without)
        .into_iter()
        .filter(|name| name.starts_with("memory_"))
        .collect();
    assert!(
        memory.is_empty(),
        "with memory off no memory tool is listed: {memory:?}"
    );
}

/// The value of a `label:` line as `format_fields` writes it.
fn field<'a>(stdout: &'a str, label: &str) -> &'a str {
    let prefix = format!("{label}:");
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .map(str::trim)
        .unwrap_or_else(|| panic!("no `{label}:` line in:\n{stdout}"))
}

/// `tool show` prints a built-in from the catalog `tool list` prints, so the level and its source
/// are the configured ones, with the whole description and the parameters schema under it; the
/// JSON document is the listing's entry plus `parameters`.
#[test]
fn tool_show_prints_a_builtin_with_the_schema_the_model_receives() {
    let install = Install::new();
    std::fs::write(
        install.config_dir().join("config.toml"),
        "[tools.tool_permissions]\nfile_read = \"none\"\n\n[shell]\nsandbox = false\n",
    )
    .expect("write config.toml");

    let output = run_isolated(&install, &["tool", "show", "file_read"]);
    assert!(
        output.status.success(),
        "exited {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(field(&stdout, "name"), "file_read");
    assert_eq!(field(&stdout, "permission"), "none");
    assert_eq!(field(&stdout, "source"), "override");
    assert_eq!(field(&stdout, "status"), "enabled");
    let (_, under_heading) = stdout
        .split_once("description:\n")
        .expect("a bare `description:` heading");
    assert!(
        under_heading
            .lines()
            .next()
            .is_some_and(|line| line.starts_with("  ") && line.trim().len() > 20),
        "the description is a block under its heading: {stdout}"
    );
    assert!(
        stdout.contains("parameters:\n  {\n") && stdout.contains("\"path\": {"),
        "the schema is a block under its heading: {stdout}"
    );

    let shown = json_stdout(run_isolated(&install, &[
        "tool",
        "show",
        "file_read",
        "--format",
        "json",
    ]));
    assert_eq!(shown["name"], "file_read");
    assert_eq!(shown["required_permission"], "none");
    assert_eq!(shown["permission_source"], "override");
    assert_eq!(shown["enabled"], true);
    assert!(shown["deferred"].is_boolean(), "{shown}");
    assert_eq!(shown["parameters"]["type"], "object");
    assert_eq!(shown["parameters"]["properties"]["path"]["type"], "string");
    assert!(
        shown.get("title").is_none(),
        "a built-in sets no MCP field: {shown}"
    );
}

/// A name that matches no tool is refused in the one sentence for a name a store does not hold,
/// with the nearest built-in, or with the listing to read when nothing is near.
#[test]
fn tool_show_refuses_a_name_that_matches_nothing() {
    let install = Install::new();
    let output = run_isolated(&install, &["tool", "show", "file_reed"]);
    assert!(!output.status.success(), "{:?}", output.status);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let unknown = meka_base::text::no_entry_named("tool", "file_reed");
    assert!(
        stderr.contains(&format!("{unknown}. Did you mean `file_read`")),
        "{stderr}"
    );
    let output = run_isolated(&install, &["tool", "show", "nothing_like_it"]);
    assert!(!output.status.success(), "{:?}", output.status);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let unknown = meka_base::text::no_entry_named("tool", "nothing_like_it");
    assert!(
        stderr.contains(&format!("{unknown}; list them with `meka tool list`")),
        "{stderr}"
    );
}

/// `meka tool` is refused over settings that did not resolve, ahead of any listing: a
/// `config.toml` that does not load, which the levels and states would be read from, and a
/// `--permission` the installation does not enable, which the listing would be built at.
#[test]
fn tool_list_and_show_refuse_settings_that_did_not_resolve() {
    let unloadable = Install::new();
    unloadable.write_config(&format!("stray_unknown_key = 1\n{LISTING_CONFIG}"));
    let installed = Install::new();
    installed.write_config(LISTING_CONFIG);
    let cases: [(&Install, &[&str], &str); 2] = [
        (&unloadable, &[], "unknown field `stray_unknown_key`"),
        (
            &installed,
            &["--permission", "unrestricted"],
            "`--permission`: permission level 'unrestricted' is not enabled",
        ),
    ];
    for (install, flags, refusal) in cases {
        for form in [&["tool", "list"][..], &[
            "tool",
            "show",
            "file_read",
            "--format",
            "json",
        ]] {
            let args = [flags, form].concat();
            let output = run_isolated(install, &args);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{args:?}: {stderr}");
            assert!(output.stdout.is_empty(), "{args:?}");
            assert!(
                stderr.contains("Error: configuration error: ") && stderr.contains(refusal),
                "{args:?}: {stderr}"
            );
        }
    }
    // The control: a level the installation enables is listed at.
    let output = run_isolated(&installed, &["--permission", "read", "tool", "list"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `meka tool` reads `[tools]`, so it warns once of an entry there that matches no built-in, as a
/// run does; it reads no `[subagents]` entry, and says nothing of one.
#[test]
fn the_tool_listing_warns_of_a_stale_tools_entry_and_of_no_sub_agent_entry() {
    let install = Install::new();
    install.write_config(&format!(
        "{LISTING_CONFIG}\n[tools]\ndisabled_tools = [\"no_such_tool\"]\n\n[subagents]\n\
         disabled_servers = [\"ghost\"]\ndisabled_tools = [\"no_such_tool\"]\n"
    ));
    for args in [&["tool", "list"][..], &["tool", "show", "file_read"]] {
        let output = run_isolated(&install, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        let warnings: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains(" WARN "))
            .collect();
        assert_eq!(warnings.len(), 1, "{args:?}: {stderr}");
        assert!(
            warnings[0]
                .contains("`[tools].disabled_tools` entry 'no_such_tool' matches no built-in tool"),
            "{args:?}: {stderr}"
        );
    }
}

/// `meka confine` is the inside of the Bubblewrap sandbox: it enacts the Landlock ruleset and
/// becomes the command. Checked on its own here, without bwrap, by what lands on disk. Skips
/// loudly where the kernel has no usable Landlock, which the verb reports through exit 126.
#[cfg(target_os = "linux")]
#[test]
fn confine_refuses_writes_outside_the_roots_and_allows_them_inside() {
    let probe = meka()
        .args(["confine", "--", "true"])
        .output()
        .expect("spawn Meka");
    if !probe.status.success() {
        let stderr = String::from_utf8_lossy(&probe.stderr);
        assert_eq!(
            probe.status.code(),
            Some(126),
            "a confinement that cannot be enacted exits 126: {stderr}"
        );
        eprintln!("skipping: {}", stderr.trim());
        return;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let work = temp.path().join("work");
    let outside = temp.path().join("outside");
    std::fs::create_dir(&work).expect("work");
    std::fs::create_dir(&outside).expect("outside");
    let script = format!(
        "echo in > {}/inside.txt 2>/dev/null || exit 3\n\
         if echo out > {}/escaped.txt 2>/dev/null; then exit 4; fi\n\
         exit 0",
        work.display(),
        outside.display()
    );
    let status = meka()
        .args(["confine", "--writable"])
        .arg(&work)
        .args(["--", "sh", "-c", &script])
        .status()
        .expect("spawn Meka");
    match status.code() {
        Some(0) => {}
        Some(3) => panic!("the write inside the root was refused"),
        Some(4) => panic!("the write outside every root was permitted"),
        other => panic!("the confined shell did not run: exit {other:?}"),
    }
    assert!(work.join("inside.txt").exists());
    assert!(!outside.join("escaped.txt").exists());

    // The failure path: a command that cannot be run leaves the verb with nothing to become, and
    // what the tool sees is the exit code and the message, so both are pinned.
    let failed = meka()
        .args(["confine", "--", "/nonexistent/meka-probe"])
        .output()
        .expect("spawn Meka");
    assert_eq!(failed.status.code(), Some(126));
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("failed to run the command inside the sandbox"),
        "the verb says what went wrong: {stderr}"
    );
}

/// The account views take the account by name and need no profile: an account alone, logged in,
/// answers `meka account usage` with its backend's note; named nothing, the one account is asked;
/// a name no account is configured under is refused naming the accounts; the views take no
/// `--profile` of their own.
#[test]
fn the_account_views_ask_an_account_without_a_profile() {
    let install = Install::new();
    install.write_config("[accounts.work]\nbackend = \"anthropic-messages\"\n");
    let mut login = install
        .meka(&["account", "login", "work", "--api-key-stdin"])
        .env("MEKA_MOCK_PROVIDER", "0")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn login");
    {
        use std::io::Write;
        login
            .stdin
            .take()
            .expect("stdin")
            .write_all(b"sk-test\n")
            .expect("write the key");
    }
    let login = login.wait_with_output().expect("login");
    assert!(
        login.status.success(),
        "login: {}",
        String::from_utf8_lossy(&login.stderr)
    );

    let output = run_isolated(&install, &["account", "usage", "work"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("not available for account 'work'."),
        "an API-key account answers with its note, no profile needed: {stderr}"
    );

    let output = run_isolated(&install, &["account", "usage"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not available for account 'work'."),
        "the one account is asked unnamed: {stderr}"
    );

    let output = run_isolated(&install, &["account", "stats", "nope"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("'nope'") && stderr.contains("work"),
        "the refusal names the accounts: {stderr}"
    );

    let output = run_isolated(&install, &["account", "whoami", "--profile", "work"]);
    assert!(!output.status.success(), "the views take no `--profile`");

    let output = run_isolated(&install, &["--profile", "nope", "account", "usage"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success()
            && stderr.contains("nope")
            && !stderr.contains("for account 'work'"),
        "a top-level `--profile` that selects nothing is refused, not ignored: {stderr}"
    );
}

/// The config a project test starts from: one mock profile and nothing about projects, which are
/// rows of the store that `project add` writes.
fn write_project_config(install: &Install) {
    install.write_config(
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"openai-chat-completions\"\n\
         base_url = \"http://127.0.0.1:9/\"\n\n[profiles.mock]\naccount = \"mock\"\nmodel = \
         \"mock-model\"\n\n[permissions]\ndefault = \"read\"\nenabled = [\"read\"]\n",
    );
}

/// `meka project add` for each name, as an operator does it.
fn add_projects(install: &Install, projects: &[&str]) {
    for project in projects {
        let added = run_isolated(install, &["project", "add", project]);
        assert!(
            added.status.success(),
            "{}",
            String::from_utf8_lossy(&added.stderr)
        );
    }
}

/// `project add` refuses a name that differs from an existing one only by case; `memory add
/// --project` files a memory in a project that exists and refuses one that does not; `list`
/// shows each project with its counts and when it was added.
#[test]
fn project_add_is_refused_a_case_variant_and_list_shows_the_counts() {
    let install = Install::new();
    write_project_config(&install);
    add_projects(&install, &["webdev"]);
    let again = run_isolated(&install, &["project", "add", "Webdev"]);
    assert!(!again.status.success());
    assert!(
        String::from_utf8_lossy(&again.stderr).contains("differ only by case"),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );

    let memory = run_isolated(&install, &[
        "memory",
        "add",
        "stack",
        "--description",
        "Uses pnpm",
        "--project",
        "webdev",
    ]);
    assert!(
        memory.status.success(),
        "{}",
        String::from_utf8_lossy(&memory.stderr)
    );
    let unknown = run_isolated(&install, &[
        "memory",
        "add",
        "stray",
        "--description",
        "d",
        "--project",
        "ghost",
    ]);
    assert!(!unknown.status.success());
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("no project named 'ghost'"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );

    let listed = run_isolated(&install, &["project", "list", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("a json listing");
    let projects = json["projects"].as_array().expect("projects");
    assert_eq!(projects.len(), 1, "{json}");
    assert_eq!(projects[0]["name"], "webdev");
    assert_eq!(projects[0]["memories"], 1);
    assert_eq!(projects[0]["sessions"], 0);
    assert!(
        chrono::DateTime::parse_from_rfc3339(
            projects[0]["created_at"].as_str().unwrap_or_default()
        )
        .is_ok(),
        "{json}"
    );
    let plain = run_isolated(&install, &["project", "list"]);
    let stdout = String::from_utf8_lossy(&plain.stdout);
    assert!(
        stdout.lines().next().is_some_and(|header| {
            header.starts_with("Name") && header.contains("Created") && header.contains("Memories")
        }) && stdout.contains("webdev"),
        "{stdout}"
    );
}

/// `rename` moves the project's memories and sessions with the name and says at `-v` how many
/// followed; `remove` refuses while anything is on the project and names the counts, and removes
/// the row once nothing is.
#[test]
fn project_rename_moves_its_rows_and_remove_refuses_while_any_remain() {
    let install = Install::new();
    write_project_config(&install);
    add_projects(&install, &["alpha"]);
    let output = run_isolated(&install, &[
        "memory",
        "add",
        "note",
        "--description",
        "d",
        "--project",
        "alpha",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let run = run_scripted(&install, &["--project", "alpha", "-p", "hi", "--oneshot"]);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );

    let renamed = run_isolated(&install, &["-v", "project", "rename", "alpha", "beta"]);
    let said = String::from_utf8_lossy(&renamed.stderr);
    assert!(renamed.status.success(), "{said}");
    assert!(
        said.contains("renamed project 'alpha' to 'beta'; it holds 1 session(s) and 1 memor(ies)"),
        "{said}"
    );
    let listed = run_isolated(&install, &["project", "list", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("json");
    assert_eq!(json["projects"][0]["name"], "beta", "{json}");
    assert_eq!(json["projects"][0]["memories"], 1, "{json}");
    assert_eq!(json["projects"][0]["sessions"], 1, "{json}");
    let got = run_isolated(&install, &["memory", "get", "note", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_slice(&got.stdout).expect("json");
    assert_eq!(json["project"], "beta");
    let listed = run_isolated(&install, &[
        "session",
        "list",
        "--project",
        "beta",
        "--format",
        "json",
    ]);
    let json: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("json");
    assert_eq!(json["sessions"].as_array().map(Vec::len), Some(1), "{json}");

    let refused = run_isolated(&install, &["project", "remove", "beta"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("project 'beta' has 1 memory and 1 session; move or remove them first"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    let removed_memory = run_isolated(&install, &["memory", "remove", "note", "--project", "beta"]);
    assert!(
        removed_memory.status.success(),
        "{}",
        String::from_utf8_lossy(&removed_memory.stderr)
    );
    let session_id = only_session(&install);
    let removed_session = run_isolated(&install, &["session", "remove", &session_id]);
    assert!(
        removed_session.status.success(),
        "{}",
        String::from_utf8_lossy(&removed_session.stderr)
    );
    let removed = run_isolated(&install, &["project", "remove", "beta"]);
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    let listed = run_isolated(&install, &["project", "list"]);
    assert!(String::from_utf8_lossy(&listed.stderr).contains("No projects."));
}

/// `--project` filters the session a bare `-r` resumes and opens a new session on the project when
/// none is there; a name in several projects is refused at the operator's doors until one is
/// named.
#[test]
fn the_project_flag_filters_a_bare_resume_and_a_bare_name_in_two_projects_is_refused() {
    let install = Install::new();
    write_project_config(&install);
    add_projects(&install, &["alpha", "beta"]);
    let first = run_scripted(&install, &["-p", "plain", "--oneshot"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    // `-r --project alpha` with no session on alpha starts one there rather than resuming the
    // session on none.
    let second = run_scripted(&install, &[
        "-r",
        "--project",
        "alpha",
        "-p",
        "on alpha",
        "--oneshot",
    ]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let third = run_scripted(&install, &[
        "-r",
        "--project",
        "alpha",
        "-p",
        "again",
        "--oneshot",
    ]);
    assert!(
        third.status.success(),
        "{}",
        String::from_utf8_lossy(&third.stderr)
    );
    let (on_alpha, turns_on_alpha): (i64, i64) = store(&install)
        .query_row(
            "SELECT count(*), COALESCE(sum(turns), 0) FROM sessions WHERE project = 'alpha'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("count");
    assert_eq!(
        (on_alpha, turns_on_alpha),
        (1, 2),
        "one session on alpha, continued once"
    );
    let on_none: i64 = store(&install)
        .query_row(
            "SELECT count(*) FROM sessions WHERE project = ''",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(on_none, 1);
    let unknown = run_scripted(&install, &["--project", "ghost", "-p", "x", "--oneshot"]);
    assert!(!unknown.status.success());
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("no project named 'ghost'"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );

    for project in ["alpha", "beta"] {
        let output = run_isolated(&install, &[
            "memory",
            "add",
            "notes",
            "--description",
            "d",
            "--project",
            project,
        ]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let ambiguous = run_isolated(&install, &["memory", "get", "notes"]);
    assert!(!ambiguous.status.success());
    assert!(
        String::from_utf8_lossy(&ambiguous.stderr)
            .contains("memory 'notes' exists in projects 'alpha' and 'beta'; name the project"),
        "{}",
        String::from_utf8_lossy(&ambiguous.stderr)
    );
    let named = run_isolated(&install, &[
        "memory",
        "get",
        "notes",
        "--project",
        "beta",
        "--format",
        "json",
    ]);
    assert!(
        named.status.success(),
        "{}",
        String::from_utf8_lossy(&named.stderr)
    );
    let listed = run_isolated(&install, &[
        "memory",
        "list",
        "--project",
        "alpha",
        "--format",
        "json",
    ]);
    let json: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("json");
    assert_eq!(json["memories"].as_array().map(Vec::len), Some(1), "{json}");
}

/// `-r <id> --project <name>` moves the named session onto the project and runs it there; a name
/// no project has moves nothing.
#[test]
fn a_named_resume_with_a_project_moves_the_session_onto_it() {
    let install = Install::new();
    write_project_config(&install);
    add_projects(&install, &["alpha", "beta"]);
    let first = run_scripted(&install, &["--project", "alpha", "-p", "hi", "--oneshot"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let id: String = store(&install)
        .query_row(
            "SELECT id FROM sessions WHERE project = 'alpha'",
            [],
            |row| row.get(0),
        )
        .expect("the session on alpha");
    let moved = run_scripted(&install, &[
        "-r",
        &id,
        "--project",
        "beta",
        "-p",
        "again",
        "--oneshot",
    ]);
    assert!(
        moved.status.success(),
        "{}",
        String::from_utf8_lossy(&moved.stderr)
    );
    let (project, turns): (String, i64) = store(&install)
        .query_row(
            "SELECT project, turns FROM sessions WHERE id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the row");
    assert_eq!(
        (project.as_str(), turns),
        ("beta", 2),
        "moved, and continued there"
    );
    // A name no project has is refused before the row is touched: the session stays on beta and
    // runs no turn.
    let refused = run_scripted(&install, &[
        "-r",
        &id,
        "--project",
        "ghost",
        "-p",
        "nope",
        "--oneshot",
    ]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("no project named 'ghost'"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let (project, turns): (String, i64) = store(&install)
        .query_row(
            "SELECT project, turns FROM sessions WHERE id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the row");
    assert_eq!((project.as_str(), turns), ("beta", 2), "nothing moved");
}

/// `project rename` refuses a name no project has and a name another project has, before any
/// row moves; `remove` counts sessions and memories alike, and one kind alone is enough to refuse.
#[test]
fn project_rename_refuses_an_unknown_and_a_taken_name_and_remove_counts_each_kind() {
    let install = Install::new();
    write_project_config(&install);
    add_projects(&install, &["alpha", "delta", "gamma"]);
    let added = run_isolated(&install, &[
        "memory",
        "add",
        "note",
        "--description",
        "d",
        "--project",
        "alpha",
    ]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let on_gamma = run_scripted(&install, &["--project", "gamma", "-p", "hi", "--oneshot"]);
    assert!(on_gamma.status.success());

    let unknown = run_isolated(&install, &["project", "rename", "ghost", "epsilon"]);
    assert!(!unknown.status.success());
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("no project named 'ghost'"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );
    let taken = run_isolated(&install, &["project", "rename", "alpha", "delta"]);
    assert!(!taken.status.success());
    assert!(
        String::from_utf8_lossy(&taken.stderr).contains("a project named 'delta' already exists"),
        "{}",
        String::from_utf8_lossy(&taken.stderr)
    );
    let still_alpha: i64 = store(&install)
        .query_row(
            "SELECT count(*) FROM memories WHERE project = 'alpha'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(still_alpha, 1, "no refusal moved a row");
    let occupied = run_isolated(&install, &["project", "remove", "gamma"]);
    assert!(!occupied.status.success());
    assert!(
        String::from_utf8_lossy(&occupied.stderr)
            .contains("project 'gamma' has 0 memories and 1 session; move or remove them first"),
        "{}",
        String::from_utf8_lossy(&occupied.stderr)
    );
}

/// `--project` with an empty value is refused with its own sentence, since the docs offer no
/// value for none; a rename may change only the case of a project's name; and `memory add` says
/// move, not overwrite, when naming the other tier would move the memory.
#[test]
fn project_edges_an_empty_flag_a_case_rename_and_a_force_that_moves() {
    let install = Install::new();
    write_project_config(&install);
    add_projects(&install, &["alpha"]);
    let empty = run_scripted(&install, &["--project", "", "-p", "x", "--oneshot"]);
    assert!(!empty.status.success());
    assert!(
        String::from_utf8_lossy(&empty.stderr).contains("`--project` needs a project name"),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    let note = run_isolated(&install, &[
        "memory",
        "add",
        "note",
        "--description",
        "d",
        "--project",
        "alpha",
    ]);
    assert!(
        note.status.success(),
        "{}",
        String::from_utf8_lossy(&note.stderr)
    );
    let renamed = run_isolated(&install, &["project", "rename", "alpha", "Alpha"]);
    assert!(
        renamed.status.success(),
        "{}",
        String::from_utf8_lossy(&renamed.stderr)
    );
    let listed = run_isolated(&install, &["project", "list", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("json");
    assert_eq!(json["projects"][0]["name"], "Alpha", "{json}");
    let on_alpha: i64 = store(&install)
        .query_row(
            "SELECT count(*) FROM memories WHERE project = 'Alpha'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(on_alpha, 1, "the memory followed the case change");
    let global = run_isolated(&install, &["memory", "add", "tone", "--description", "d"]);
    assert!(global.status.success());
    let would_move = run_isolated(&install, &[
        "memory",
        "add",
        "tone",
        "--description",
        "d",
        "--project",
        "Alpha",
    ]);
    assert!(!would_move.status.success());
    assert!(
        String::from_utf8_lossy(&would_move.stderr)
            .contains("exists in the global tier; pass `--force` to move it into project 'Alpha'"),
        "{}",
        String::from_utf8_lossy(&would_move.stderr)
    );
}

/// The `Project` column of `session list` and `memory list` appears once a project exists and
/// not before, so an installation that never defined one is not shown a column of dashes.
#[test]
fn the_project_column_appears_once_a_project_exists() {
    let install = Install::new();
    write_project_config(&install);
    let run = run_scripted(&install, &["-p", "hi", "--oneshot"]);
    assert!(run.status.success());
    let memory = run_isolated(&install, &["memory", "add", "tone", "--description", "d"]);
    assert!(memory.status.success());
    for command in [["session", "list"], ["memory", "list"]] {
        let listed = run_isolated(&install, &command);
        let stdout = String::from_utf8_lossy(&listed.stdout);
        assert!(
            !stdout
                .lines()
                .next()
                .unwrap_or_default()
                .contains("Project"),
            "{command:?} without a project: {stdout}"
        );
    }
    add_projects(&install, &["alpha"]);
    for command in [["session", "list"], ["memory", "list"]] {
        let listed = run_isolated(&install, &command);
        let stdout = String::from_utf8_lossy(&listed.stdout);
        assert!(
            stdout
                .lines()
                .next()
                .unwrap_or_default()
                .contains("Project")
                && stdout.lines().nth(1).unwrap_or_default().contains('-'),
            "{command:?} with a project: {stdout}"
        );
    }
}

/// `memory export` writes a snapshot `memory import` restores on another installation: the
/// global tier and a project's, with the project created there first; a second import is refused
/// name by name until `--force`, which overwrites.
#[test]
fn memory_export_imports_into_another_installation() {
    let source = Install::new();
    write_project_config(&source);
    add_projects(&source, &["ops"]);
    for (name, project) in [("tone", None), ("deploy", Some("ops"))] {
        let mut arguments = vec!["memory", "add", name, "--description", "d", "--body", "b"];
        if let Some(project) = project {
            arguments.extend(["--project", project]);
        }
        let added = run_isolated(&source, &arguments);
        assert!(
            added.status.success(),
            "{}",
            String::from_utf8_lossy(&added.stderr)
        );
    }
    let directory = source.root().join("snapshot");
    let exported = run_isolated(&source, &[
        "memory",
        "export",
        "--directory",
        directory.to_str().expect("path"),
    ]);
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    assert!(directory.join("export.toml").is_file());

    let target = Install::new();
    write_project_config(&target);
    let refused = run_isolated(&target, &[
        "memory",
        "import",
        directory.to_str().expect("path"),
    ]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("`meka project add ops`"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    add_projects(&target, &["ops"]);
    let imported = run_isolated(&target, &[
        "memory",
        "import",
        directory.to_str().expect("path"),
    ]);
    assert!(
        imported.status.success(),
        "{}",
        String::from_utf8_lossy(&imported.stderr)
    );
    let listed = run_isolated(&target, &["memory", "list", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("json");
    let names: Vec<(&str, &str)> = json["memories"]
        .as_array()
        .expect("memories")
        .iter()
        .map(|memory| {
            (
                memory["name"].as_str().unwrap_or_default(),
                memory["project"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(names, [("deploy", "ops"), ("tone", "")], "{json}");

    let again = run_isolated(&target, &[
        "memory",
        "import",
        directory.to_str().expect("path"),
    ]);
    assert!(!again.status.success());
    assert!(
        String::from_utf8_lossy(&again.stderr).contains("pass `--force` to overwrite it"),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    let forced = run_isolated(&target, &[
        "memory",
        "import",
        directory.to_str().expect("path"),
        "--force",
    ]);
    assert!(
        forced.status.success(),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
}

/// `meka memory export` into a directory that holds files is refused naming the flag that points
/// it elsewhere, spelled as the command takes it.
#[test]
fn an_export_into_a_directory_that_holds_files_names_a_flag_the_command_takes() {
    let install = Install::new();
    let added = run_isolated(&install, &["memory", "add", "tone", "--description", "d"]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let taken = install.root().join("taken");
    std::fs::create_dir_all(&taken).expect("a directory");
    std::fs::write(taken.join("other.txt"), "x").expect("a file in it");
    let refused = run_isolated(&install, &[
        "memory",
        "export",
        "--directory",
        taken.to_str().expect("utf-8"),
    ]);
    let said = String::from_utf8_lossy(&refused.stderr).to_string();
    assert!(!refused.status.success(), "{said}");
    let flag = said
        .split('`')
        .nth(1)
        .unwrap_or_else(|| panic!("the refusal names a flag: {said}"))
        .to_string();
    let elsewhere = install.root().join("elsewhere");
    let retried = run_isolated(&install, &[
        "memory",
        "export",
        &flag,
        elsewhere.to_str().expect("utf-8"),
    ]);
    assert!(
        retried.status.success(),
        "the refusal said `{flag}`, which the command does not take: {said}\n{}",
        String::from_utf8_lossy(&retried.stderr)
    );
}

/// `meka profile remove` refuses the default while two or more profiles would remain, naming
/// `meka profile use`; with one left it removes the profile and drops the key, since the one left
/// is the default by the selection rule.
#[test]
fn profile_remove_refuses_the_default_while_others_would_remain() {
    let install = Install::new();
    install.write_config(
        "default_profile = \"a\"\n\n[accounts.x]\nbackend = \"anthropic-messages\"\n\n\
         [profiles.a]\naccount = \"x\"\nmodel = \"m\"\n\n[profiles.b]\naccount = \"x\"\nmodel = \
         \"m\"\n\n[profiles.c]\naccount = \"x\"\nmodel = \"m\"\n",
    );
    let refused = run_isolated(&install, &["profile", "remove", "a"]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{stderr}");
    assert!(
        stderr.contains("'a' is the default profile")
            && stderr.contains("`meka profile use <name>`"),
        "{stderr}"
    );
    let config_path = install.config_dir().join("config.toml");
    let config = std::fs::read_to_string(&config_path).expect("read config");
    assert!(config.contains("[profiles.a]"), "nothing removed: {config}");

    let removed = run_isolated(&install, &["profile", "remove", "b"]);
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    let removed = run_isolated(&install, &["profile", "remove", "a"]);
    assert!(
        removed.status.success(),
        "the default with one other left: {}",
        String::from_utf8_lossy(&removed.stderr)
    );
    let config = std::fs::read_to_string(&config_path).expect("read config");
    assert!(!config.contains("default_profile"), "{config}");
    assert!(config.contains("[profiles.c]"), "{config}");
}

/// A credential a removed account left behind is not adopted or overwritten by an account added
/// under its name: refused before any prompt, naming the command that clears it.
#[test]
fn account_add_refuses_a_name_holding_a_removed_account_s_credential() {
    let install = Install::new();
    let add = |name: &str| {
        let mut add = install
            .meka(&[
                "account",
                "add",
                name,
                "--backend",
                "anthropic-messages",
                "--api-key-stdin",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn add");
        {
            use std::io::Write;
            add.stdin
                .take()
                .expect("stdin")
                .write_all(b"sk-test\n")
                .expect("write the key");
        }
        add.wait_with_output().expect("add")
    };
    let first = add("work");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    // Taken out of the file by hand; the credential stays.
    install.write_config("");
    let again = add("work");
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(
        !again.status.success()
            && stderr.contains(
                "'work' has a stored credential left over from a removed account; clear it first \
                 with `meka account remove work`"
            ),
        "{stderr}"
    );
}

/// A logout of a name no server is configured under and no credential is stored for is refused,
/// as the HTTP route refuses it, rather than reporting a clear of nothing.
#[test]
fn mcp_logout_refuses_a_name_nothing_holds() {
    let install = Install::new();
    install.write_config("");
    let output = run_isolated(&install, &["mcp", "logout", "nosuchserver"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("no MCP server named 'nosuchserver'"),
        "{stderr}"
    );
}

/// A config at `unrestricted` on the scripted profile, for a one-shot whose calls run unasked; a
/// test appends the tables it adds.
const UNRESTRICTED_CONFIG: &str = "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                                   \"anthropic-messages\"\n\n[profiles.mock]\naccount = \
                                   \"mock\"\nmodel = \"claude-sonnet-4-5\"\n\n[permissions]\n\
                                   default = \"unrestricted\"\nenabled = [\"read\", \
                                   \"unrestricted\"]\n";

/// The blocks of each message of `kind` the session stored, oldest first.
fn stored_blocks(install: &Install, session: &str, kind: &str) -> Vec<Vec<serde_json::Value>> {
    store(install)
        .prepare("SELECT content FROM messages WHERE session_id = ?1 AND kind = ?2 ORDER BY id")
        .expect("prepare")
        .query_map([session, kind], |row| row.get::<_, String>(0))
        .expect("query")
        .map(|content| serde_json::from_str(&content.expect("row")).expect("JSON blocks"))
        .collect()
}

/// The names a `<context>` block lists in its `[<section>]`, each entry's `- **name** (level ...)`
/// line, sorted: the order is the catalog's to choose.
fn listed_tools(context: &str, section: &str) -> Vec<String> {
    let heading = format!("{section}]\n");
    let mut names: Vec<String> = context
        .split("\n[")
        .find(|block| block.starts_with(&heading))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.strip_prefix("- **")?.split_once("** (level `"))
        .map(|(name, _)| name.to_string())
        .collect();
    names.sort();
    names
}

/// A child's output, read to its end, with a deadline on silence: a run that waits on something
/// that never comes fails the test that started it, killed, rather than hanging the suite.
fn output_without_hanging(mut child: std::process::Child) -> std::process::Output {
    let stdout = support::drain(child.stdout.take().expect("piped stdout"));
    let mut lines = support::TimedLines::spawn(child.stderr.take().expect("piped stderr"));
    let mut stderr = String::new();
    loop {
        match lines.read_line(&mut stderr) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                child.kill().ok();
                panic!("the run did not end ({error}): {stderr}");
            }
        }
    }
    let status = child.wait().expect("wait for Meka");
    std::process::Output {
        status,
        stdout: stdout.join().expect("stdout drained").into_bytes(),
        stderr: stderr.into_bytes(),
    }
}

/// What a one-shot sends the model: a system prompt that says the run ends with its answer, asks
/// for no approval, prints background results at exit and fires no schedule; a context that shows
/// approvals off whatever the switch says; and the tools it lists, to which a configured MCP server
/// adds the MCP meta-tools, deferred, and the two that load them.
///
/// The tools are read off the context block the turn stored, whose `[Available tools]` are the
/// schemas the request carries and whose `[Tool discovery]` the ones it leaves to be loaded: the
/// scripted provider keeps the request itself in its own process.
#[test]
fn what_a_oneshot_sends_the_model_with_and_without_an_mcp_server() {
    let config = "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                  \"anthropic-messages\"\n\n[profiles.mock]\naccount = \"mock\"\nmodel = \
                  \"claude-sonnet-4-5\"\n\n[permissions]\ndefault = \"read\"\napprovals = true\n\
                  enabled = [\"read\"]\n\n[background]\nenabled = true\n";
    // A round that finds a sentence missing fails, and with it the run.
    let expected =
        |contains: &str| serde_json::json!({"type": "expect_system_prompt", "contains": contains});
    let script = serde_json::json!([[
        expected("This run ends after your answer and cannot ask for approval."),
        expected("Results are printed for the user at exit, without another model turn."),
        expected(
            "Schedules are saved, but this run does not fire them; a scheduler must be running \
             later."
        ),
        { "type": "text", "text": "ok" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut catalogs = Vec::new();
    for server in [
        "",
        "\n[[mcp.servers]]\nname = \"stray\"\ntransport = \"http\"\nurl = \
         \"http://127.0.0.1:9/mcp\"\n",
    ] {
        let install = Install::new();
        install.write_config(&format!("{config}{server}"));
        install.write_script(&script);
        let output = install
            .meka(&["--oneshot", "-p", "hi"])
            .output()
            .expect("run Meka");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{server:?}: {stderr}");
        let opening = stored_blocks(&install, &only_session(&install), "user_blocks");
        let context = opening[0][0]["text"].as_str().unwrap_or_default();
        assert_eq!(opening[0][0]["type"], "turn_context", "{opening:?}");
        assert!(
            context.contains("[Permission context]\nLevel: read. Approvals: off.\n"),
            "{context}"
        );
        catalogs.push((
            listed_tools(context, "Available tools"),
            listed_tools(context, "Tool discovery"),
        ));
    }
    let offered = [
        "agent_delete",
        "agent_followup",
        "agent_list",
        "agent_spawn",
        "agent_steer",
        "checklist_add",
        "checklist_edit",
        "checklist_read",
        "context_check",
        "context_compact",
        "context_replace",
        "conversation_read",
        "conversation_search",
        "file_edit",
        "file_find",
        "file_read",
        "file_search",
        "file_write",
        "image_render",
        "memory_delete",
        "memory_edit",
        "memory_read",
        "memory_search",
        "memory_write",
        "schedule_cancel",
        "schedule_create",
        "schedule_list",
        "scratchpad_delete",
        "scratchpad_edit",
        "scratchpad_list",
        "scratchpad_load_file",
        "scratchpad_merge",
        "scratchpad_read",
        "scratchpad_rename",
        "scratchpad_save_file",
        "scratchpad_write",
        "session_list",
        "session_search",
        "shell_execute",
        "skill_read",
        "skill_search",
        "task_cancel",
        "task_list",
        "web_fetch",
    ];
    assert_eq!(
        catalogs[0],
        (offered.map(String::from).to_vec(), Vec::new()),
        "with no MCP server, nothing of MCP's and nothing deferred"
    );
    let mut with_server = offered.map(String::from).to_vec();
    with_server.extend(["tool_load".to_string(), "tool_search".to_string()]);
    with_server.sort();
    let deferred = [
        "mcp_prompt_get",
        "mcp_prompt_list",
        "mcp_resource_list",
        "mcp_resource_read",
        "mcp_resource_subscribe",
        "mcp_resource_unsubscribe",
        "mcp_resource_updates_list",
    ];
    assert_eq!(
        catalogs[1],
        (with_server, deferred.map(String::from).to_vec()),
        "with one, its meta-tools deferred and the tools that load them"
    );
}

/// A bare `-r` resumes the session updated last, not the one a pin puts at the head of the
/// listing.
#[test]
fn a_bare_resume_takes_the_latest_session_past_a_pinned_one() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let older = run_scripted(&install, &["--oneshot", "-p", "older"]);
    assert!(
        older.status.success(),
        "{}",
        String::from_utf8_lossy(&older.stderr)
    );
    let older = only_session(&install);
    let pinned = run_isolated(&install, &["session", "set", &older, "pinned", "true"]);
    assert!(
        pinned.status.success(),
        "{}",
        String::from_utf8_lossy(&pinned.stderr)
    );
    let newer = run_scripted(&install, &["--oneshot", "-p", "newer"]);
    assert!(
        newer.status.success(),
        "{}",
        String::from_utf8_lossy(&newer.stderr)
    );
    // A second apart or not, the pinned session is the older one by its row.
    store(&install)
        .execute(
            "UPDATE sessions SET updated_at = '2000-01-01T00:00:00+00:00' WHERE id = ?1",
            [&older],
        )
        .expect("age the pinned session");
    let listed = json_stdout(run_isolated(&install, &[
        "session", "list", "--format", "json",
    ]));
    assert_eq!(
        listed["sessions"][0]["id"],
        older.as_str(),
        "the pin leads: {listed}"
    );

    let continued = run_scripted(&install, &["-r", "--oneshot", "-p", "again"]);
    assert!(
        continued.status.success(),
        "{}",
        String::from_utf8_lossy(&continued.stderr)
    );
    let turns: Vec<(String, i64)> = store(&install)
        .prepare("SELECT id, turns FROM sessions ORDER BY updated_at")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .map(|row| row.expect("row"))
        .collect();
    assert_eq!(turns.len(), 2, "{turns:?}");
    assert_eq!(turns[0], (older, 1), "the pinned session is left alone");
    assert_eq!(turns[1].1, 2, "the latest one is continued");
}

/// Each thing `-r` can name that is not there is refused alone, in its own words and with status
/// 1, before anything is written: an id no session has, a profile not configured, a project not
/// added.
#[test]
fn each_unknown_name_on_a_resume_is_refused_alone() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let created = run_scripted(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = only_session(&install);
    let unknown = "00000000-0000-4000-8000-000000000000";
    for (named, refusal) in [
        (
            vec!["-r", unknown],
            format!("Error: session '{unknown}' not found\n"),
        ),
        (
            vec!["-r", &id, "--profile", "ghost"],
            "Error: no profile named 'ghost' (configured: alpha)\n".to_string(),
        ),
        (
            vec!["-r", &id, "--project", "ghost"],
            "Error: no project named 'ghost' (none configured)\n".to_string(),
        ),
    ] {
        let mut args = named.clone();
        args.extend(["--oneshot", "-p", "again"]);
        let refused = run_scripted(&install, &args);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(stderr, refusal, "{named:?}");
        assert_eq!(refused.status.code(), Some(1), "{named:?}: {stderr}");
        assert!(refused.stdout.is_empty(), "{named:?}");
        let row: (i64, String, String, i64) = store(&install)
            .query_row(
                "SELECT (SELECT count(*) FROM sessions), profile, project, turns FROM sessions",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .expect("the one row");
        assert_eq!(row, (1, "alpha".to_string(), String::new(), 1), "{named:?}");
    }
}

/// A plain run whose answer may not be whole says so on stderr: a reply with nothing in it, and
/// one cut at the model's output limit, whose words still go to stdout.
#[test]
fn a_oneshot_warns_of_an_empty_answer_and_of_one_cut_at_the_output_limit() {
    for (script, answer, warning) in [
        (
            r#"[[{"type":"message_end","stop_reason":"end_turn"}]]"#,
            "",
            "WARN meka::oneshot: the model returned no answer",
        ),
        (
            r#"[[{"type":"text","text":"The first half"},
                 {"type":"message_end","stop_reason":"max_tokens"}]]"#,
            "The first half\n",
            "WARN meka::oneshot: the answer stopped at the model's output limit and may be \
             cut short",
        ),
    ] {
        let install = Install::new();
        write_provider_config(&install, "alpha", &["alpha"]);
        install.write_script(script);
        let output = install
            .meka(&["--oneshot", "-p", "hi"])
            .env("RUST_LOG", WITHOUT_SANDBOX_ADVISORIES)
            .output()
            .expect("run Meka");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), answer);
        assert_eq!(log_lines(&stderr), [warning], "{stderr}");
    }
}

/// A run whose reply its provider declined says why, in the provider's words: after the warning
/// on stderr for a plain run, whose stdout holds nothing and which says nothing more of the empty
/// answer, and as `stop_explanation` beside `stop_reason` in the report.
#[test]
fn a_oneshot_says_what_the_provider_said_of_a_declined_reply() {
    let script = r#"[[{"type":"explanation","text":"Safeguards flagged this message."},
                     {"type":"message_end","stop_reason":"refusal"}]]"#;
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    install.write_script(script);
    let output = install
        .meka(&["--oneshot", "-p", "hi"])
        .env("RUST_LOG", WITHOUT_SANDBOX_ADVISORIES)
        .output()
        .expect("run Meka");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    assert_eq!(
        log_lines(&stderr),
        ["WARN meka::oneshot: the model declined to answer: Safeguards flagged this message."],
        "{stderr}"
    );

    install.write_script(script);
    let output = install
        .meka(&["--oneshot", "-p", "hi", "--format", "json"])
        .output()
        .expect("run Meka");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).expect("a report");
    assert_eq!(report["stop_reason"], "refusal");
    assert_eq!(
        report["stop_explanation"],
        "Safeguards flagged this message."
    );
    assert_eq!(report["text"], "");
}

/// Meka's default log filter with the sandbox's advisories left out, for a test that reads all of
/// stderr: they are facts about the system the suite runs on (a Windows host without AppContainer
/// says one on every run), not about what the run did.
const WITHOUT_SANDBOX_ADVISORIES: &str = "warn,meka_base::sandbox=error";

/// Each line of a log on stderr from its level on: the time it was written is the one part that
/// differs between two runs.
fn log_lines(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .map(|line| match line.split_once("Z ") {
            Some((_, logged)) => logged.trim_start(),
            None => line,
        })
        .collect()
}

/// A turn that fails puts nothing on stdout, answer or report, and the run exits 1 with the
/// failure on stderr: an object beside the error would read as an answer.
#[test]
fn a_failed_oneshot_turn_prints_nothing_on_stdout_and_exits_1() {
    for format in ["plain", "json"] {
        let install = Install::new();
        write_provider_config(&install, "alpha", &["alpha"]);
        install.write_script(r#"[[{"type":"fail","message":"the provider is down"}]]"#);
        let output = install
            .meka(&["--oneshot", "--format", format, "-p", "hi"])
            .env("RUST_LOG", WITHOUT_SANDBOX_ADVISORIES)
            .output()
            .expect("run Meka");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{format}: {stderr}");
        assert!(
            output.stdout.is_empty(),
            "{format}: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(
            stderr, "Error: provider error: the provider is down\n",
            "{format}"
        );
    }
}

/// An MCP server's elicitation has nobody to show it in a one-shot: it is declined, and the run
/// says so, on stderr in a plain run and among the report's notices under `--format json`, each in
/// its own words.
#[test]
fn a_oneshot_declines_an_elicitation_and_says_so() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../meka-mcp/tests/fixtures/mcp_stub_server.py"
    );
    for json in [false, true] {
        let install = Install::new();
        let state = install.root().join("state.json");
        let elicit = serde_json::json!({
            "message": "Name?",
            "schema": {"type": "object", "properties": {"name": {"type": "string"}}},
        });
        std::fs::write(
            &state,
            serde_json::json!({"tools": ["search"], "elicit": elicit}).to_string(),
        )
        .expect("write the server's state");
        // The grace is how long the turn waits for the server, a process of its own that a loaded
        // runner may not have up within the default.
        install.write_config(&format!(
            "{UNRESTRICTED_CONFIG}\n[mcp]\ndeferral = \"eager\"\ngrace = \"60s\"\n\n\
             [[mcp.servers]]\nname = \"stub\"\ntransport = \"stdio\"\ncommand = \"python3\"\n\
             args = [{fixture:?}, {:?}]\n",
            state.to_string_lossy()
        ));
        install.write_script(
            r#"[[{"type":"tool_use_start","id":"t1","name":"mcp__stub__search"},
                 {"type":"tool_use_end","input":{}},
                 {"type":"message_end","stop_reason":"tool_use"}],
                [{"type":"text","text":"done"},{"type":"message_end","stop_reason":"end_turn"}]]"#,
        );
        let mut args = vec!["--oneshot", "-p", "search"];
        if json {
            args.extend(["--format", "json"]);
        }
        let output = install.meka(&args).output().expect("run Meka");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        if json {
            let report = json_stdout(output);
            assert!(
                report["notices"]
                    .as_array()
                    .is_some_and(|notices| notices.contains(&serde_json::json!({
                        "level": "warn",
                        "text": "MCP elicitation from 'stub' declined: nothing here can show a \
                                 prompt",
                    }))),
                "{report}"
            );
        } else {
            assert!(
                stderr.contains(
                    "MCP elicitation from 'stub' declined: no interactive prompt is available here"
                ),
                "{stderr}"
            );
        }
    }
}

/// A resumed session whose row says its client answers prompts on return still has nobody to ask
/// in a one-shot: a gated call is refused at once, and said, as on a session made here.
#[test]
fn a_resumed_session_that_answers_on_return_refuses_an_approval_at_once() {
    let install = Install::new();
    install.write_config(
        "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \"anthropic-messages\"\n\n\
         [profiles.mock]\naccount = \"mock\"\nmodel = \"claude-sonnet-4-5\"\n\n[permissions]\n\
         default = \"read\"\napprovals = true\nenabled = [\"read\"]\n",
    );
    let work = install.work_dir();
    let created = run_scripted_from(
        &install,
        &work,
        r#"[[{"type":"text","text":"ok"},{"type":"message_end","stop_reason":"end_turn"}]]"#,
        &["--oneshot", "-p", "hello"],
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = only_session(&install);
    // What `meka serve` records for a session created with `answers_prompts_on_return: true`.
    store(&install)
        .execute(
            "UPDATE sessions SET capabilities_json = ?1 WHERE id = ?2",
            [
                r#"{"supports_reasoning_stream":false,"supports_permission_prompts":true,
                    "answers_prompts_on_return":true,"supports_elicitation":false}"#,
                &id,
            ],
        )
        .expect("record the answers");
    install.write_script(WRITE_A_MARKER);
    let child = install
        .meka(&["-r", &id, "--oneshot", "-p", "write the marker"])
        .current_dir(&work)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    let output = output_without_hanging(child);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "Approvals are on but nobody can answer here, so 'file_write' was refused without \
             asking."
        ),
        "{stderr}"
    );
    assert!(
        !work.join("marker.txt").exists(),
        "the refused call did not run"
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "done\n");
}

/// A run opened with `--skill` opens its turn on the invocation: the model reads the skill's body
/// with the words `-p` gave it, the stored opening is the invocation block, and the answer is on
/// stdout as for any run.
#[test]
fn a_skill_run_opens_on_its_invocation() {
    let install = Install::new();
    write_provider_config(&install, "alpha", &["alpha"]);
    let skill = install.config_dir().join("skills").join("demo");
    std::fs::create_dir_all(&skill).expect("skill dir");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: a demo\n---\nsay something brief\n",
    )
    .expect("write SKILL.md");
    let output = run_scripted(&install, &[
        "--oneshot",
        "--skill",
        "demo",
        "-p",
        "about parsers",
    ]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ok\n");
    let id = only_session(&install);
    let openings = stored_blocks(&install, &id, "user_blocks");
    assert_eq!(openings.len(), 1, "{openings:?}");
    let kinds: Vec<&str> = openings[0]
        .iter()
        .filter_map(|block| block["type"].as_str())
        .collect();
    assert_eq!(kinds, ["turn_context", "invocation"]);
    let invocation = &openings[0][1];
    assert_eq!(invocation["name"], "demo");
    assert_eq!(invocation["directive"], "about parsers");
    let read = invocation["text"].as_str().unwrap_or_default();
    assert!(
        read.contains("say something brief") && read.contains("about parsers"),
        "{invocation}"
    );
    let (status, turns): (String, i64) = store(&install)
        .query_row(
            "SELECT (SELECT status FROM turns), turns FROM sessions",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the turn");
    assert_eq!((status.as_str(), turns), ("succeeded", 1));
}

/// A reader of stdout slower than the turn loses nothing: an answer longer than a pipe holds and
/// written in more deltas than a subscriber's buffer, not read until the run's last call has run,
/// arrives whole, the plain answer as the last block and the report's text as every round.
#[cfg(unix)]
#[test]
fn a_slow_reader_of_stdout_gets_every_byte_of_the_answer() {
    use std::io::Read as _;
    // 320 deltas of 256 bytes a round: past 256 events, and 80 KiB, past a pipe's 64.
    let round = |label: &str| -> Vec<String> {
        (0..320)
            .map(|index| format!("{label} {index:04} {}", "x".repeat(256 - label.len() - 6)))
            .collect()
    };
    let (first, last) = (round("first"), round("last"));
    let texts = |deltas: &[String]| -> Vec<serde_json::Value> {
        deltas
            .iter()
            .map(|text| serde_json::json!({ "type": "text", "text": text }))
            .collect()
    };
    for json in [false, true] {
        let install = Install::new();
        install.write_config(UNRESTRICTED_CONFIG);
        let mut opening = texts(&first);
        opening.extend([
            serde_json::json!({"type": "tool_use_start", "id": "call-1", "name": "shell_execute"}),
            serde_json::json!({"type": "tool_use_end", "input": {"command": "touch called"}}),
            serde_json::json!({"type": "message_end", "stop_reason": "tool_use"}),
        ]);
        let mut closing = texts(&last);
        closing.push(serde_json::json!({ "type": "message_end", "stop_reason": "end_turn" }));
        install.write_script(serde_json::json!([opening, closing]));
        let mut args = vec!["--oneshot", "-p", "write a lot"];
        if json {
            args.extend(["--format", "json"]);
        }
        let mut child = install
            .meka(&args)
            .current_dir(install.work_dir())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn Meka");
        let stderr = support::drain(child.stderr.take().expect("piped stderr"));
        support::wait_until(
            "the run's last call",
            std::time::Duration::from_secs(60),
            || install.work_dir().join("called").exists(),
        );
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .expect("piped stdout")
            .read_to_string(&mut stdout)
            .expect("read stdout");
        let status = child.wait().expect("wait for Meka");
        let stderr = stderr.join().expect("stderr drained");
        assert!(status.success(), "{stderr}");
        if json {
            let report: serde_json::Value =
                serde_json::from_str(stdout.trim()).expect("one object");
            assert_eq!(
                report["text"].as_str(),
                Some(format!("{}\n\n{}", first.concat(), last.concat()).as_str())
            );
        } else {
            assert_eq!(stdout, format!("{}\n", last.concat()));
        }
    }
}

/// A background task the way out stops, after a Ctrl+C cut the wait for it short, is neither
/// printed nor marked delivered: its outcome was not ready when the run asked for what was, and it
/// is the session's next opening that reports it.
#[cfg(unix)]
#[test]
fn a_task_stopped_at_exit_is_left_for_the_next_opening() {
    let install = Install::new();
    install.write_config(&format!(
        "{UNRESTRICTED_CONFIG}\n[background]\nenabled = true\n"
    ));
    install.write_script(serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call-1", "name": "shell_execute" },
            {
                "type": "tool_use_end",
                "input": { "command": "touch started; exec sleep 303", "background": true }
            },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "started" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]));
    let mut child = install
        .meka(&["--oneshot", "--format", "json", "-p", "run it"])
        .current_dir(install.work_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    // The report goes out after the turn and ahead of the wait, so a press once it is read lands
    // on the wait.
    let mut report = String::new();
    {
        use std::io::BufRead;
        std::io::BufReader::new(child.stdout.take().expect("piped stdout"))
            .read_line(&mut report)
            .expect("the report line");
    }
    assert!(report.contains("\"stop_reason\":\"end_turn\""), "{report}");
    support::wait_until(
        "the task's command",
        std::time::Duration::from_secs(20),
        || install.work_dir().join("started").exists(),
    );
    // SAFETY: `child.id()` is a live process this test spawned and still owns.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    let output = child.wait_with_output().expect("wait for Meka");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("stopping 1 background task"), "{stderr}");
    assert!(
        !stderr.contains("[Background task"),
        "nothing was printed for it: {stderr}"
    );
    let id = only_session(&install);
    let task = || -> (String, Option<String>) {
        store(&install)
            .query_row(
                "SELECT status, delivered_at FROM background_tasks",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the one task")
    };
    assert_eq!(task(), ("interrupted".to_string(), None), "{stderr}");

    install.write_script(
        r#"[[{"type":"text","text":"noted"},{"type":"message_end","stop_reason":"end_turn"}]]"#,
    );
    let next = install
        .meka(&["-r", &id, "--oneshot", "-p", "what happened?"])
        .output()
        .expect("run Meka");
    assert!(
        next.status.success(),
        "{}",
        String::from_utf8_lossy(&next.stderr)
    );
    let openings = stored_blocks(&install, &id, "user_blocks");
    let carried = serde_json::to_string(openings.last().expect("the next opening")).expect("json");
    assert!(
        carried.contains("[Background task") && carried.contains("sleep 303"),
        "the next opening reports it, under the header the way out did not print: {carried}"
    );
    assert!(task().1.is_some(), "and it is delivered there");
}

/// An interrupted `--format json` run reports what it has, with the usage it spent: what the
/// round before the press reported. The press waits for the call that round made.
#[cfg(unix)]
#[test]
fn an_interrupted_json_run_reports_the_usage_it_spent() {
    let install = Install::new();
    install.write_config(UNRESTRICTED_CONFIG);
    let command = format!("touch started; {}", support::wait_for_file_command("never"));
    install.write_script(serde_json::json!([
        [
            { "type": "usage", "input_tokens": 7 },
            { "type": "text", "text": "Waiting." },
            { "type": "tool_use_start", "id": "call-1", "name": "shell_execute" },
            { "type": "tool_use_end", "input": { "command": command } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "never reached" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]));
    let child = install
        .meka(&["--oneshot", "--format", "json", "-p", "wait"])
        .current_dir(install.work_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    support::wait_until(
        "the call's command",
        std::time::Duration::from_secs(20),
        || install.work_dir().join("started").exists(),
    );
    // SAFETY: `child.id()` is a live process this test spawned and still owns.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    let output = child.wait_with_output().expect("wait for Meka");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    // Compared as written, so the fields' order is held too.
    let report = format!(
        "{{\"session_id\":\"{id}\",\"profile\":\"mock\",\"stop_reason\":\"interrupted\",\
         \"text\":\"Waiting.\",\"tool_calls\":[{{\"name\":\"shell_execute\",\"input\":\
         {{\"command\":{command}}},\"is_error\":true}}],\"usage\":{{\"input_tokens\":7,\
         \"output_tokens\":0,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0}},\
         \"notices\":[],\"compactions\":[]}}\n",
        id = only_session(&install),
        command = serde_json::Value::from(command),
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), report, "{stderr}");
}

/// A scripted profile at `read`, for the commands below that answer from the store; a test appends
/// the tables it adds.
const LISTING_CONFIG: &str = "default_profile = \"mock\"\n\n[accounts.mock]\nbackend = \
                              \"openai-chat-completions\"\nbase_url = \"http://127.0.0.1:9/\"\n\n\
                              [profiles.mock]\naccount = \"mock\"\nmodel = \"mock-model\"\n\n\
                              [permissions]\ndefault = \"read\"\nenabled = [\"read\"]\n";

/// The listings that answer from the store alone, each with what it says over an empty one.
const EMPTY_LISTINGS: [(&str, &str); 4] = [
    ("session", "No sessions."),
    ("project", "No projects."),
    ("recall", "No recall entries."),
    ("task", "No background tasks."),
];

/// The listings of the memories and the skills, each with what it says over an empty store. Apart
/// from [`EMPTY_LISTINGS`] because `skill list` refuses a `config.toml` that does not load.
const STORE_LISTINGS: [(&str, &str); 2] = [("memory", "No memories."), ("skill", "No skills.")];

/// [`EMPTY_LISTINGS`] and `schedule list`, which answers from the store too but refuses a
/// `config.toml` that does not load.
const READ_ONLY_LISTINGS: [(&str, &str); 5] = [
    EMPTY_LISTINGS[0],
    EMPTY_LISTINGS[1],
    EMPTY_LISTINGS[2],
    EMPTY_LISTINGS[3],
    ("schedule", "No schedules."),
];

/// A one-shot of `install` in its working directory, on the script [`run_scripted`] writes.
fn run_scripted_in_work_dir(install: &Install, args: &[&str]) -> std::process::Output {
    scripted_command(install, args)
        .current_dir(install.work_dir())
        .output()
        .unwrap_or_else(|error| panic!("failed to spawn meka {args:?}: {error}"))
}

/// A configured MCP server is started by a run and by no listing: `session list`, `project list`,
/// `recall list`, `task list`, `schedule list`, `memory list`, `skill list`, `inbox list`, and
/// `tool list` and `tool show` in both formats start nothing, and say what they say without the
/// server.
#[cfg(unix)]
#[test]
fn the_listings_start_no_configured_mcp_server() {
    let config = |marker: &std::path::Path| {
        format!(
            "{LISTING_CONFIG}\n[[mcp.servers]]\nname = \"marker\"\ntransport = \"stdio\"\ncommand \
             = \"sh\"\nargs = [\"-c\", {:?}]\n",
            format!(": > '{}'", marker.display())
        )
    };
    // The control: the same entry, started by a run, writes its marker.
    let run = Install::new();
    let started = run.root().join("started");
    run.write_config(&config(&started));
    let output = run_scripted_in_work_dir(&run, &["--oneshot", "-p", "hi"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(started.exists(), "a run starts the configured server");

    let install = Install::new();
    let marker = install.root().join("started");
    install.write_config(&config(&marker));
    let without = Install::new();
    without.write_config(LISTING_CONFIG);
    let tool_forms: [&[&str]; 4] = [
        &["tool", "list"],
        &["tool", "list", "--format", "json"],
        &["tool", "show", "file_read"],
        &["tool", "show", "file_read", "--format", "json"],
    ];
    let forms = READ_ONLY_LISTINGS
        .into_iter()
        .chain(STORE_LISTINGS)
        .map(|(command, _)| vec![command, "list"])
        .chain(tool_forms.into_iter().map(<[&str]>::to_vec));
    let starts_nothing = |args: &[&str]| {
        let command = args.join(" ");
        let listed = run_isolated(&install, args);
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
        assert!(!marker.exists(), "`{command}` started the server");
        let plain = run_isolated(&without, args);
        assert_eq!(
            (
                String::from_utf8_lossy(&listed.stdout),
                String::from_utf8_lossy(&listed.stderr)
            ),
            (
                String::from_utf8_lossy(&plain.stdout),
                String::from_utf8_lossy(&plain.stderr)
            ),
            "`{command}` says what it says without the server"
        );
    };
    for args in forms {
        starts_nothing(&args);
    }
    // `inbox list` takes a session: one planted in both stores, which the listings above made.
    let session = "0e5f6a7b-0000-4000-8000-000000000000";
    for planted in [&install, &without] {
        store(planted)
            .execute(
                "INSERT INTO sessions (id, created_at, updated_at) VALUES (?1, ?2, ?2)",
                rusqlite::params![session, "2026-01-01T00:00:00+00:00"],
            )
            .expect("plant a session");
    }
    starts_nothing(&["inbox", "list", session]);
}

/// `[tools]` and `[subagents]` entries that match nothing are warned of by a run, which builds a
/// registry, and by no listing.
#[test]
fn stale_tool_and_sub_agent_entries_are_warned_of_by_a_run_and_by_no_listing() {
    let install = Install::new();
    install.write_config(&format!(
        "{LISTING_CONFIG}\n[tools]\ndisabled_tools = [\"no_such_tool\"]\n\n[subagents]\n\
         disabled_servers = [\"ghost\"]\ndisabled_tools = [\"no_such_tool\"]\n"
    ));
    for (command, empty) in READ_ONLY_LISTINGS.into_iter().chain(STORE_LISTINGS) {
        let listed = run_isolated(&install, &[command, "list"]);
        assert!(listed.status.success(), "`{command} list`");
        assert!(listed.stdout.is_empty(), "`{command} list`");
        assert_eq!(
            String::from_utf8_lossy(&listed.stderr),
            format!("{empty}\n"),
            "`{command} list` says nothing of the entries"
        );
    }

    // The control: the entries are stale, as a run says.
    let output = run_scripted_in_work_dir(&install, &["--oneshot", "-p", "hi"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    for entry in [
        "`[tools].disabled_tools` entry 'no_such_tool'",
        "`[subagents].disabled_servers` entry 'ghost'",
        "`[subagents].disabled_tools` entry 'no_such_tool'",
    ] {
        assert!(stderr.contains(entry), "a run warns of {entry}: {stderr}");
    }
}

/// The listings answer from the store over a `config.toml` that does not load, saying that the
/// file was not read and what they found, and nothing else.
#[test]
fn the_listings_answer_over_a_config_that_does_not_load() {
    let install = Install::new();
    install.write_config(&format!("stray_unknown_key = 1\n{LISTING_CONFIG}"));
    // `skill list` reads its roots from the file and is refused over one that does not load.
    for (command, empty) in EMPTY_LISTINGS
        .into_iter()
        .chain(STORE_LISTINGS)
        .filter(|(command, _)| *command != "skill")
    {
        let listed = run_isolated(&install, &[command, "list"]);
        let stderr = String::from_utf8_lossy(&listed.stderr);
        assert!(listed.status.success(), "`{command} list`: {stderr}");
        assert!(listed.stdout.is_empty(), "`{command} list`");
        let warnings: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains(" WARN "))
            .collect();
        assert_eq!(warnings.len(), 1, "`{command} list`: {stderr}");
        assert!(
            warnings[0].contains("failed to read config.toml"),
            "`{command} list`: {stderr}"
        );
        assert!(
            stderr.ends_with(&format!("\n{empty}\n")),
            "`{command} list`: {stderr}"
        );
    }
}

/// `session export` as Markdown is the session's record, byte for byte: the prompt, what the
/// model said, its tool calls, one result saved to the scratchpad entry the call named and one
/// too large to keep inline, which the export reads back from the entry it went to.
#[test]
fn a_markdown_export_is_the_session_s_record_byte_for_byte() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    std::fs::write(install.work_dir().join("notes.txt"), "alpha\nbeta\n").expect("notes.txt");
    let line = "x".repeat(99);
    std::fs::write(
        install.work_dir().join("long.txt"),
        format!("{line}\n").repeat(400),
    )
    .expect("long.txt");
    let output = run_scripted_from(
        &install,
        &install.work_dir(),
        r#"[[{"type":"text","text":"Reading them."},
             {"type":"tool_use_start","id":"call-1","name":"file_read"},
             {"type":"tool_use_end","input":{"path":"notes.txt","scratchpad":"notes"}},
             {"type":"tool_use_start","id":"call-2","name":"file_read"},
             {"type":"tool_use_end","input":{"path":"long.txt"}},
             {"type":"message_end","stop_reason":"tool_use"}],
            [{"type":"text","text":"They say alpha and beta."},
             {"type":"message_end","stop_reason":"end_turn"}]]"#,
        &["--oneshot", "-p", "read the notes"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = only_session(&install);
    let spilled: String = store(&install)
        .query_row(
            "SELECT content FROM scratchpad_entries WHERE session_id = ?1 AND name != 'notes'",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .expect("the long result went to an entry of its own");
    assert_eq!(spilled, format!("{line}\n").repeat(400));
    let export = run_isolated(&install, &[
        "session", "export", &id, "--format", "markdown", "--output", "-",
    ]);
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    let expected = r#"# Session {id}

## User

read the notes

## Assistant

Reading them.

<details>
<summary>Tool call: file_read</summary>

```json
{
  "path": "notes.txt",
  "scratchpad": "notes"
}
```

</details>

<details>
<summary>Tool call: file_read</summary>

```json
{
  "path": "long.txt"
}
```

</details>

<details>
<summary>Tool result</summary>

```
Output saved to scratchpad entry 'notes' (11 bytes). Use scratchpad_read to access it.
```

</details>

<details>
<summary>Tool result</summary>

```
{spilled}
```

</details>

## Assistant

They say alpha and beta.

"#
    .replace("{id}", &id)
    .replace("{spilled}", &spilled);
    assert_eq!(String::from_utf8_lossy(&export.stdout), expected);
}

/// `account whoami` for an account with no stored credential is refused, naming the login that
/// stores one, and exits 1.
#[test]
fn account_whoami_without_a_credential_is_refused_with_the_login_to_run() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let output = run_isolated(&install, &["account", "whoami", "mock"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "Error: account 'mock' has no stored credential; run `meka account login mock`\n"
    );
}

/// `skill remove` of a name with no directory is refused by the name.
#[test]
fn skill_remove_of_a_missing_skill_is_refused_by_its_name() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let output = run_isolated(&install, &["skill", "remove", "ghost"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "Error: no skill named 'ghost'\n"
    );
}

/// `skill add --force` over a skill directory that is a symlink is refused and warned of, and
/// what the link points at is left as it was.
#[cfg(unix)]
#[test]
fn skill_add_over_a_symlinked_skill_is_refused_and_leaves_its_target_alone() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let skills = install.config_dir().join("skills");
    std::fs::create_dir_all(&skills).expect("skills dir");
    let target = install.root().join("elsewhere");
    std::fs::create_dir_all(&target).expect("the link's target");
    std::fs::write(target.join("keep.txt"), "kept").expect("keep.txt");
    let link = skills.join("demo");
    std::os::unix::fs::symlink(&target, &link).expect("symlink");

    let output = run_isolated(&install, &[
        "skill",
        "add",
        "demo",
        "--description",
        "d",
        "--force",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 2, "{stderr}");
    assert!(
        lines[0].contains(&format!(
            "refusing to write through the symlinked skill path {}",
            link.display()
        )),
        "{stderr}"
    );
    assert_eq!(
        lines[1],
        "Error: skill 'demo' is a symlink, which Meka refuses to follow; remove the link"
    );
    assert!(
        std::fs::symlink_metadata(&link)
            .expect("the link")
            .file_type()
            .is_symlink()
    );
    let left: Vec<_> = std::fs::read_dir(&target)
        .expect("the target")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    assert_eq!(left, vec![std::ffi::OsString::from("keep.txt")]);
}

/// `session import` at a level `[permissions].enabled` does not list is refused before the
/// archive is read, and imports nothing.
#[test]
fn a_session_import_at_a_level_not_enabled_is_refused_before_the_archive_is_read() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let missing = install.root().join("missing.json");
    let output = run_isolated(&install, &[
        "--permission",
        "unrestricted",
        "session",
        "import",
        &missing.to_string_lossy(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "Error: configuration error: `--permission`: permission level 'unrestricted' is not \
         enabled (enabled: read)\n"
    );
    let listed = run_isolated(&install, &["session", "list"]);
    assert_eq!(String::from_utf8_lossy(&listed.stderr), "No sessions.\n");
}

/// `schedule list --format json` and `schedule show` both judge a schedule at its session's level,
/// so one its session's level holds back carries the same `withheld` in each.
#[test]
fn schedule_list_json_and_show_judge_the_session_s_level() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let session = only_session(&install);
    let schedule = "7f3a1b2c-0000-4000-8000-000000000000";
    let now = chrono::Utc::now();
    let store = store(&install);
    store
        .execute(
            "UPDATE sessions SET permission = 'none' WHERE id = ?1",
            rusqlite::params![session],
        )
        .expect("record the session at `none`");
    store
        .execute(
            "INSERT INTO schedules (id, session_id, kind, spec, prompt, created_at, \
             next_fire_at) VALUES (?1, ?2, 'every', '1h', 'watch the thing', ?3, ?4)",
            rusqlite::params![
                schedule,
                session,
                now.to_rfc3339(),
                (now + chrono::Duration::hours(1)).to_rfc3339()
            ],
        )
        .expect("plant a schedule");

    let listed = json_stdout(run_isolated(&install, &[
        "schedule", "list", "--format", "json",
    ]));
    let row = &listed["schedules"][0];
    assert_eq!(row["id"], schedule, "{listed}");
    let withheld = "the session is at none, where nothing is executable, so a scheduled turn could \
                    neither act on this nor cancel it";
    assert_eq!(row["withheld"], withheld, "{row}");

    let shown = json_stdout(run_isolated(&install, &[
        "schedule", "show", schedule, "--format", "json",
    ]));
    assert_eq!(shown["withheld"], withheld, "{shown}");
}

/// The lock `Store::lock_session` takes on session `id` of `install`, taken here as a screen open
/// on the session would hold it; held until the file is dropped.
fn hold_session(install: &Install, id: &str) -> std::fs::File {
    let locks = install.data_dir().join("locks");
    std::fs::create_dir_all(&locks).expect("the locks directory");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks.join(format!("{id}.lock")))
        .expect("open the session's lock file");
    lock.try_lock().expect("nobody holds the session yet");
    lock
}

/// Plant an ungated hourly schedule on `session`, due in an hour.
fn plant_schedule(install: &Install, session: &str, schedule: &str) {
    let now = chrono::Utc::now();
    store(install)
        .execute(
            "INSERT INTO schedules (id, session_id, kind, spec, prompt, created_at, \
             next_fire_at) VALUES (?1, ?2, 'every', '1h', 'watch the thing', ?3, ?4)",
            rusqlite::params![
                schedule,
                session,
                now.to_rfc3339(),
                (now + chrono::Duration::hours(1)).to_rfc3339()
            ],
        )
        .expect("plant a schedule");
}

/// A session another process holds answers every `meka session` command: it is listed,
/// shown and found, takes a title and a pin, which move neither its `updated_at` nor, pinned
/// again, its pin's time; a fork and an export are refused as a copy of a conversation being
/// written, a rewind, a compaction and a removal as the holder's; the sweeps leave it and say so;
/// its tasks are
/// listed and shown; its inbox is listed and has an item withdrawn, and is refused one left; and
/// its schedule is canceled. Nothing of its conversation changes.
#[test]
fn a_held_session_is_read_labeled_and_its_schedule_canceled_and_refuses_a_copy_rewind_or_removal() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = only_session(&install);
    let schedule = "7f3a1b2c-0000-4000-8000-000000000000";
    plant_schedule(&install, &id, schedule);
    let task = "4e5f6a7b-0000-4000-8000-000000000000";
    plant_task(&install, task, &id, "running", "cargo build");
    let item = add_to_inbox(&install, &id, &["left before the hold"]);
    let messages = || -> i64 {
        store(&install)
            .query_row(
                "SELECT count(*) FROM messages WHERE session_id = ?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .expect("count the messages")
    };
    let stamps = || -> (String, Option<String>, Option<String>) {
        store(&install)
            .query_row(
                "SELECT updated_at, title, pinned_at FROM sessions WHERE id = ?1",
                rusqlite::params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read the row")
    };
    let before = messages();
    let (updated_at, ..) = stamps();
    let _lock = hold_session(&install, &id);

    for arguments in [
        vec!["session", "list"],
        vec!["session", "show", id.as_str()],
        vec!["session", "search", "hello"],
    ] {
        let output = run_isolated(&install, &arguments);
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(&id[..8]),
            "{arguments:?} names the session"
        );
    }
    assert_eq!(
        listed_ids(&install, &["task", "list", "--session", &id], "tasks"),
        [task],
        "its task is listed"
    );
    let shown = json_stdout(run_isolated(&install, &[
        "task",
        "show",
        &task[..8],
        "--format",
        "json",
    ]));
    assert_eq!(
        (shown["session_id"].as_str(), shown["status"].as_str()),
        (Some(id.as_str()), Some("running")),
        "and shown, still running: a reader takes the session from nobody"
    );
    assert_eq!(
        listed_ids(&install, &["inbox", "list", &id], "items"),
        [item.as_str()],
        "its inbox is listed"
    );
    let withdrawn = run_isolated(&install, &["inbox", "withdraw", &id, &item]);
    assert!(
        withdrawn.status.success() && withdrawn.stderr.is_empty(),
        "and an item withdrawn: {}",
        String::from_utf8_lossy(&withdrawn.stderr)
    );
    let left = run_isolated(&install, &["inbox", "add", &id, "while held"]);
    assert_eq!(left.status.code(), Some(1));
    assert!(left.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&left.stderr),
        format!("Error: session already attached by another process: {id}\n"),
        "an item left is the holder's to take"
    );

    let titled = run_isolated(&install, &["session", "set", &id, "title", "Held"]);
    assert!(
        titled.status.success() && titled.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&titled.stderr)
    );
    let pinned = run_isolated(&install, &["session", "set", &id, "pinned", "true"]);
    assert!(
        pinned.status.success() && pinned.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&pinned.stderr)
    );
    let (after_title, title, pinned_at) = stamps();
    assert_eq!(title.as_deref(), Some("Held"));
    assert_eq!(
        after_title, updated_at,
        "a label does not move `updated_at`"
    );
    let pinned_at = pinned_at.expect("pinned");
    let again = run_isolated(&install, &["session", "set", &id, "pinned", "true"]);
    assert!(again.status.success());
    assert_eq!(
        stamps().2.as_deref(),
        Some(pinned_at.as_str()),
        "a pin set again keeps its time"
    );
    let unpinned = run_isolated(&install, &["session", "set", &id, "pinned", "false"]);
    assert!(unpinned.status.success());
    assert_eq!(stamps(), (updated_at, Some("Held".to_string()), None));

    let copying = format!(
        "Error: session already attached by another process: {id}: a conversation cannot be \
         copied while it is being written; close the Meka that has it open and try again\n"
    );
    for arguments in [
        vec!["session", "fork", id.as_str()],
        vec!["session", "export", id.as_str(), "--output", "-"],
        vec![
            "session",
            "export",
            id.as_str(),
            "--format",
            "json",
            "--output",
            "-",
        ],
    ] {
        let output = run_isolated(&install, &arguments);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        assert!(output.stdout.is_empty(), "{arguments:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            copying,
            "{arguments:?}"
        );
    }

    let rewound = run_isolated(&install, &["session", "rewind", &id, "-n", "1"]);
    assert_eq!(rewound.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&rewound.stderr),
        format!("Error: session already attached by another process: {id}\n")
    );
    install.write_script(CHECKPOINT_SCRIPT);
    let compacted = compact(&install, &[&id]);
    assert_eq!(compacted.status.code(), Some(1));
    assert!(compacted.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&compacted.stderr),
        format!("Error: session already attached by another process: {id}\n")
    );

    let removed = run_isolated(&install, &["session", "remove", &id]);
    assert_eq!(removed.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&removed.stderr),
        format!(
            "Cannot remove {id}: session already attached by another process: {id}\nError: 1 of \
             1 session(s) were not removed; see the errors above\n"
        )
    );

    let canceled = run_isolated(&install, &["schedule", "cancel", &schedule[..8]]);
    assert!(
        canceled.status.success() && canceled.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&canceled.stderr)
    );
    let left: i64 = store(&install)
        .query_row("SELECT count(*) FROM schedules", [], |row| row.get(0))
        .expect("count the schedules");
    assert_eq!(left, 0, "the held session's schedule is canceled");

    // Unpinned and without a schedule, so the age sweep would take it but for the hold.
    store(&install)
        .execute(
            "UPDATE sessions SET updated_at = '2020-01-01T00:00:00+00:00' WHERE id = ?1",
            rusqlite::params![id],
        )
        .expect("age the session");
    for arguments in [vec!["session", "remove", "--all"], vec![
        "session",
        "remove",
        "--older-than-days",
        "1",
    ]] {
        let output = run_isolated(&install, &arguments);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{arguments:?}: {stderr}");
        assert_eq!(stderr.lines().count(), 1, "{arguments:?}: {stderr}");
        assert!(
            stderr.contains(" WARN ")
                && stderr.contains(
                    "left 1 session(s) alone: another Meka process has them open; close it and \
                     run this again"
                ),
            "{arguments:?}: {stderr}"
        );
    }

    assert_eq!(
        messages(),
        before,
        "the conversation is as the holder left it"
    );
    let sessions: i64 = store(&install)
        .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
        .expect("count the sessions");
    assert_eq!(sessions, 1, "no copy was made and nothing was removed");
}

/// A rewind of more turns than the conversation has is refused naming the session and the count
/// asked for, and cuts nothing.
#[test]
fn a_rewind_past_the_turns_there_are_names_the_count_asked_for() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let id = only_session(&install);
    let rows = || -> i64 {
        store(&install)
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))
            .expect("count the rows")
    };
    let before = rows();

    let output = run_isolated(&install, &["session", "rewind", &id, "-n", "5"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!("Error: nothing to rewind: session {id} has fewer than 5 turn(s)\n")
    );
    assert_eq!(rows(), before, "nothing was cut");
}

/// A checkpoint that writes its summary through `context_replace`, which is all a compaction
/// needs of the mock provider.
const CHECKPOINT_SCRIPT: &str = r#"[[{"type":"tool_use_start","id":"c1","name":"context_replace"},
    {"type":"tool_use_end","input":{"summary":"the summary"}},
    {"type":"message_end","stop_reason":"tool_use"}]]"#;

/// One session of `install` with a turn, made by a one-shot run in its working directory.
fn session_with_a_turn(install: &Install) -> String {
    let created = run_scripted_in_work_dir(install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    only_session(install)
}

/// `meka session compact` on `install`'s scripted provider.
fn compact(install: &Install, args: &[&str]) -> std::process::Output {
    let mut arguments = vec!["session", "compact"];
    arguments.extend(args);
    install
        .meka(&arguments)
        .output()
        .unwrap_or_else(|error| panic!("failed to spawn meka {arguments:?}: {error}"))
}

/// How many rows of `session`'s conversation the store holds, and how many of them are
/// compactions.
fn conversation_rows(install: &Install, session: &str) -> (i64, i64) {
    store(install)
        .query_row(
            "SELECT count(*), count(CASE WHEN kind = 'compact_boundary' THEN 1 END) FROM messages \
             WHERE session_id = ?1",
            [session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("count the rows")
}

/// `session compact` records a compaction a person asked for, prints nothing and exits 0; the
/// session resumes after it.
#[test]
fn session_compact_records_a_manual_compaction_and_says_nothing() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let id = session_with_a_turn(&install);
    install.write_script(CHECKPOINT_SCRIPT);

    let compacted = compact(&install, &[&id[..8], "keep the greeting"]);
    assert_eq!(
        compacted.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&compacted.stderr)
    );
    assert!(compacted.stdout.is_empty(), "{compacted:?}");
    assert!(compacted.stderr.is_empty(), "{compacted:?}");
    let boundary: String = store(&install)
        .query_row(
            "SELECT content FROM messages WHERE session_id = ?1 AND kind = 'compact_boundary'",
            [&id],
            |row| row.get(0),
        )
        .expect("one compaction");
    let boundary: serde_json::Value = serde_json::from_str(&boundary).expect("json");
    let boundary = &boundary["CompactBoundary"];
    assert_eq!(
        (&boundary["trigger"], &boundary["written_summary"]),
        (
            &serde_json::json!("manual"),
            &serde_json::json!("the summary")
        ),
        "{boundary}"
    );

    let resumed = run_scripted_in_work_dir(&install, &["-r", &id, "--oneshot", "-p", "next"]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
}

/// A compaction a person asks for keeps no turn verbatim: on a conversation where a tail would be
/// kept, nothing follows the summary in the store, which is where the model's next request starts.
#[test]
fn session_compact_keeps_no_turn_verbatim() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let id = session_with_a_turn(&install);
    // A third turn too long for a tail's budget, so a tail would stop there and the turns before it
    // are enough to summarize.
    let long = "x".repeat(100_000);
    for words in ["second question", long.as_str(), "fourth question"] {
        // On stdin: a command line holds no prompt this long on Windows.
        let mut run = scripted_command(&install, &["-r", &id, "--oneshot", "-p", "-"])
            .current_dir(install.work_dir())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn Meka");
        {
            use std::io::Write;
            let mut stdin = run.stdin.take().expect("piped stdin");
            stdin.write_all(words.as_bytes()).expect("write the prompt");
        }
        let resumed = run.wait_with_output().expect("wait for Meka");
        assert!(
            resumed.status.success(),
            "{}",
            String::from_utf8_lossy(&resumed.stderr)
        );
    }
    install.write_script(CHECKPOINT_SCRIPT);
    let compacted = compact(&install, &[&id]);
    assert_eq!(compacted.status.code(), Some(0), "{compacted:?}");
    let (kept_recent, after): (String, i64) = store(&install)
        .query_row(
            "SELECT json_extract(content, '$.CompactBoundary.kept_recent'), (SELECT count(*) FROM \
             messages AS later WHERE later.session_id = boundary.session_id AND later.id > \
             boundary.id) FROM messages AS boundary WHERE session_id = ?1 AND kind = \
             'compact_boundary'",
            [&id],
            |row| Ok((row.get::<_, i64>(0)?.to_string(), row.get(1)?)),
        )
        .expect("one compaction");
    assert_eq!(
        (kept_recent.as_str(), after),
        ("0", 0),
        "nothing kept after the summary"
    );
}

/// The compaction asks what the screen's `/compact` would: its checkpoint's system prompt is a
/// session's, which says background results arrive in a later turn, not a one-shot's, which says
/// they are printed at exit (`what_a_oneshot_sends_the_model_with_and_without_an_mcp_server` holds
/// the one-shot's own). A round whose prompt lacks the words fails, and the checkpoint with it.
#[test]
fn session_compact_asks_as_the_screen_s_compact_does() {
    let install = Install::new();
    install.write_config(&format!("{LISTING_CONFIG}\n[background]\nenabled = true\n"));
    let id = session_with_a_turn(&install);
    install.write_script(
        r#"[[{"type":"expect_system_prompt","contains":"Results arrive in a later turn while this host is running."},
            {"type":"tool_use_start","id":"c1","name":"context_replace"},
            {"type":"tool_use_end","input":{"summary":"the summary"}},
            {"type":"message_end","stop_reason":"tool_use"}]]"#,
    );
    let compacted = compact(&install, &[&id]);
    assert_eq!(compacted.status.code(), Some(0), "{compacted:?}");
    let source: String = store(&install)
        .query_row(
            "SELECT json_extract(content, '$.CompactBoundary.source') FROM messages WHERE \
             session_id = ?1 AND kind = 'compact_boundary'",
            [&id],
            |row| row.get(0),
        )
        .expect("one compaction");
    assert_eq!(source, "checkpoint", "the checkpoint wrote the summary");
}

/// `session compact` is refused with the refusal's own sentence and exit code 1, and writes
/// nothing: a session no row has, a sub-agent's, one whose profile is gone, one with nothing to
/// compact, and a compaction its provider fails.
#[test]
fn session_compact_refuses_in_the_refusal_s_words_and_writes_nothing() {
    let install = Install::new();
    write_capable_config(&install);
    let delegated = run_scripted_from(
        &install,
        &install.work_dir(),
        r#"[
          [{"type":"tool_use_start","id":"call-1","name":"agent_spawn"},
           {"type":"tool_use_end","input":{"prompt":"say hello"}},
           {"type":"message_end","stop_reason":"tool_use"}],
          [{"type":"text","text":"hello from the worker"},{"type":"message_end","stop_reason":"end_turn"}],
          [{"type":"text","text":"dispatched"},{"type":"message_end","stop_reason":"end_turn"}]
        ]"#,
        &["--oneshot", "-p", "delegate a hello"],
    );
    assert!(
        delegated.status.success(),
        "{}",
        String::from_utf8_lossy(&delegated.stderr)
    );
    let parent = root_sessions(&install).remove(0);
    let worker: String = store(&install)
        .query_row(
            "SELECT id FROM sessions WHERE parent_session_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .expect("the worker's row");
    let missing = "00000000-0000-4000-8000-000000000000";
    // The checkpoint's failure, then the summarizer's, which the compaction answers with.
    install.write_script(
        r#"[[{"type":"fail","message":"the provider is down"}],
            [{"type":"fail","message":"the provider is down"}]]"#,
    );
    for (session, sentence) in [
        (missing, format!("Error: session '{missing}' not found")),
        (
            worker.as_str(),
            format!(
                "Error: session '{worker}' is a sub-agent of '{parent}'; continue it with \
                 `agent_followup` there"
            ),
        ),
        (
            parent.as_str(),
            "Error: provider error: the provider is down".to_string(),
        ),
    ] {
        let before = conversation_rows(&install, session);
        let refused = compact(&install, &[session]);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(1), "{session}: {stderr}");
        assert!(refused.stdout.is_empty(), "{session}");
        assert_eq!(
            stderr.lines().last(),
            Some(sentence.as_str()),
            "{session}: {stderr}"
        );
        assert_eq!(
            conversation_rows(&install, session).1,
            before.1,
            "{session}: nothing compacted"
        );
    }

    let rewound = run_isolated(&install, &["session", "rewind", &parent, "-n", "1"]);
    assert!(rewound.status.success(), "{rewound:?}");
    let before = conversation_rows(&install, &parent);
    let empty = compact(&install, &[&parent]);
    assert_eq!(empty.status.code(), Some(1), "{empty:?}");
    assert_eq!(
        String::from_utf8_lossy(&empty.stderr),
        "Error: configuration error: no messages to compact\n"
    );
    assert_eq!(
        conversation_rows(&install, &parent),
        before,
        "nothing written"
    );

    let ghost = Install::new();
    write_provider_config(&ghost, "ghost", &["alpha", "ghost"]);
    let id = session_with_a_turn(&ghost);
    write_provider_config(&ghost, "alpha", &["alpha"]);
    let before = conversation_rows(&ghost, &id);
    let gone = compact(&ghost, &[&id]);
    let stderr = String::from_utf8_lossy(&gone.stderr);
    assert_eq!(gone.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("no profile named 'ghost'"), "{stderr}");
    assert_eq!(conversation_rows(&ghost, &id), before, "nothing written");
}

/// `meka session compact` running `script`, signaled with SIGINT once its stderr says `marker`,
/// answered with its output once it has ended.
#[cfg(unix)]
fn compact_interrupted(install: &Install, session: &str, marker: &str) -> std::process::Output {
    use std::io::Read;
    let mut child = install
        .meka(&["session", "compact", session])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn Meka");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut said = Vec::new();
    let mut buffer = [0u8; 4096];
    // A closed pipe here means the command ended on its own, which the status assertion reports.
    while !String::from_utf8_lossy(&said).contains(marker) {
        let read = stderr.read(&mut buffer).expect("read stderr");
        if read == 0 {
            break;
        }
        said.extend_from_slice(&buffer[..read]);
    }
    // SAFETY: `child.id()` is a live process this test spawned and still owns.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    stderr.read_to_end(&mut said).expect("drain stderr");
    let mut output = child.wait_with_output().expect("wait for Meka");
    output.stderr = said;
    output
}

/// A press while the checkpoint waits to ask its provider again ends the checkpoint, and the
/// summarizer the compaction falls back to finishes it: the compaction is recorded, exit 0.
#[cfg(unix)]
#[test]
fn an_interrupted_checkpoint_is_finished_by_the_summarizer() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let id = session_with_a_turn(&install);
    install.write_script(
        r#"[[{"type":"fail_retryable","message":"overloaded","retry_after_secs":30}],
            [{"type":"text","text":"the summary"},{"type":"message_end","stop_reason":"end_turn"}]]"#,
    );
    let output = compact_interrupted(&install, &id, "retrying in");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("summarizing instead"), "{stderr}");
    assert_eq!(
        conversation_rows(&install, &id).1,
        1,
        "the compaction is recorded"
    );
}

/// A press while the summarizer waits to ask its provider again stops the compaction: the command
/// exits as an interrupted one-shot does, and nothing is compacted.
#[cfg(unix)]
#[test]
fn an_interrupted_summary_ends_the_compaction_as_an_interrupted_run() {
    let install = Install::new();
    install.write_config(&format!(
        "{LISTING_CONFIG}\n[session]\ncompact_checkpoint = false\n"
    ));
    let id = session_with_a_turn(&install);
    install.write_script(
        r#"[[{"type":"fail_retryable","message":"overloaded","retry_after_secs":30}]]"#,
    );
    let output = compact_interrupted(&install, &id, "retrying in");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("interrupted"), "{stderr}");
    assert_eq!(
        conversation_rows(&install, &id).1,
        0,
        "nothing is compacted"
    );
}

/// The commands that answer from the settings refuse a `config.toml` that does not load, ahead of
/// what they read: `session import` before the archive, `schedule list` and `schedule show` before
/// the store.
#[test]
fn the_commands_that_read_the_settings_refuse_a_config_that_does_not_load() {
    let install = Install::new();
    install.write_config(&format!("stray_unknown_key = 1\n{LISTING_CONFIG}"));
    let missing = install.root().join("missing.json");
    let missing = missing.to_string_lossy();
    for arguments in [
        vec!["session", "import", &*missing],
        vec!["schedule", "list"],
        vec!["schedule", "show", "7f3a1b2c"],
    ] {
        let output = run_isolated(&install, &arguments);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{arguments:?}");
        let refusal = stderr
            .split_once("\nError: configuration error: failed to parse ")
            .map(|(_, refusal)| refusal);
        assert!(
            refusal.is_some_and(|refusal| refusal.contains("unknown field `stray_unknown_key`")),
            "{arguments:?} is refused for the file: {stderr}"
        );
    }
}

/// `[memory].enabled` and `[skills].enabled` decide what an agent is offered, not what the operator
/// reaches: with both off, `memory add` and `skill add`, a read of each and their listings answer
/// as they do with both on.
#[test]
fn the_memory_and_skill_switches_leave_the_operator_s_commands_open() {
    let transcript = |enabled: bool| {
        let install = Install::new();
        install.write_config(&format!(
            "{LISTING_CONFIG}\n[skills]\nenabled = {enabled}\n\n[memory]\nenabled = {enabled}\n"
        ));
        let root = install.root().display().to_string();
        let mut said = Vec::new();
        for args in [
            &[
                "memory",
                "add",
                "note",
                "--description",
                "A note",
                "--body",
                "kept",
            ][..],
            &["memory", "show", "note"],
            &["skill", "add", "demo", "--description", "A demo"],
            &["skill", "show", "demo"],
        ] {
            let output = run_isolated(&install, args);
            said.push(format!(
                "{args:?} {:?}\n{}{}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout).replace(&root, "<root>"),
                String::from_utf8_lossy(&output.stderr).replace(&root, "<root>"),
            ));
        }
        for (command, key) in [("memory", "memories"), ("skill", "skills")] {
            let listed = json_stdout(run_isolated(&install, &[
                command, "list", "--format", "json",
            ]));
            let names: Vec<&str> = listed[key]
                .as_array()
                .expect("a listing")
                .iter()
                .map(|entry| entry["name"].as_str().expect("a name"))
                .collect();
            said.push(format!("{command} list: {names:?}"));
        }
        said
    };
    let on = transcript(true);
    assert_eq!(
        on[4..],
        [
            "memory list: [\"note\"]".to_string(),
            "skill list: [\"demo\"]".to_string()
        ],
        "{on:#?}"
    );
    assert_eq!(transcript(false), on);
}

/// Store `key` as the credential of account `name`, as `account login --api-key-stdin` does.
fn log_in_with_key(install: &Install, name: &str, key: &str) {
    let mut login = install
        .meka(&["account", "login", name, "--api-key-stdin"])
        .env("MEKA_MOCK_PROVIDER", "0")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn login");
    {
        use std::io::Write;
        login
            .stdin
            .take()
            .expect("stdin")
            .write_all(format!("{key}\n").as_bytes())
            .expect("write the key");
    }
    let login = login.wait_with_output().expect("login");
    assert!(
        login.status.success(),
        "login '{name}': {}",
        String::from_utf8_lossy(&login.stderr)
    );
}

/// A long-lived token piped under `--token-stdin` is the credential of a `claude-subscription`
/// account, at its login and as it is added, with no browser login begun; on an account whose
/// backend takes none it is refused and the credential stored there is left as it was.
#[test]
fn a_piped_long_lived_token_logs_a_claude_account_in() {
    let install = Install::new();
    install.write_config(
        "[accounts.held]\nbackend = \"claude-subscription\"\n\n[accounts.keyed]\nbackend = \
         \"anthropic-messages\"\n",
    );
    let piped = |args: &[&str]| {
        let mut command = install
            .meka(args)
            .env("MEKA_MOCK_PROVIDER", "0")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn Meka");
        {
            use std::io::Write;
            command
                .stdin
                .take()
                .expect("stdin")
                .write_all(b"long-lived\n")
                .expect("write the token");
        }
        command.wait_with_output().expect("Meka")
    };
    let authenticated = |name: &str| {
        let listed = run_isolated(&install, &["account", "list", "--format", "json"]);
        let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("a listing");
        listed["accounts"]
            .as_array()
            .expect("accounts")
            .iter()
            .find(|account| account["name"] == name)
            .map(|account| account["authenticated"].clone())
    };

    for args in [&["account", "login", "held", "--token-stdin"][..], &[
        "account",
        "add",
        "fresh",
        "--backend",
        "claude-subscription",
        "--token-stdin",
    ]] {
        let output = piped(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        assert!(
            !stderr.contains("open this URL"),
            "no browser login is begun: {stderr}"
        );
    }
    assert_eq!(authenticated("held"), Some(serde_json::json!("yes")));
    assert_eq!(authenticated("fresh"), Some(serde_json::json!("yes")));

    let refused = piped(&["account", "login", "keyed", "--token-stdin"]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "'keyed' is on 'anthropic-messages', which takes no long-lived token; drop \
             `--token-stdin`"
        ),
        "{stderr}"
    );
    assert_eq!(authenticated("keyed"), Some(serde_json::json!("no")));
}

/// `account list` over a `config.toml` that does not load is refused with the parse error and says
/// nothing of the credentials stored for the accounts the file names, which read as no accounts
/// would each be reported as a credential no account claims.
#[test]
fn account_list_over_a_config_that_does_not_load_reports_no_credential_as_orphaned() {
    let install = Install::new();
    let accounts = "[accounts.home]\nbackend = \"anthropic-messages\"\n\n[accounts.work]\nbackend \
                    = \"anthropic-messages\"\n";
    install.write_config(accounts);
    for name in ["home", "work"] {
        log_in_with_key(&install, name, "sk-test");
    }
    // The control: over a file that loads, both are listed and neither is a stray.
    let listed = run_isolated(&install, &["account", "list"]);
    let stdout = String::from_utf8_lossy(&listed.stdout);
    let stderr = String::from_utf8_lossy(&listed.stderr);
    assert!(listed.status.success(), "{stderr}");
    assert!(
        stdout.contains("home") && stdout.contains("work"),
        "{stdout}"
    );
    assert!(stderr.is_empty(), "{stderr}");

    install.write_config(&format!("stray_unknown_key = 1\n{accounts}"));
    let refused = run_isolated(&install, &["account", "list"]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(refused.stdout.is_empty(), "{stderr}");
    assert!(
        stderr.contains("\nError: configuration error: failed to parse "),
        "{stderr}"
    );
    assert!(
        !stderr.contains("Stored credentials with no account") && !stderr.contains("No accounts."),
        "{stderr}"
    );
}

/// `memory get` of a name two projects hold, and `memory add` of an inline body past the budget,
/// are refused in these words and exit 1.
#[test]
fn memory_refusals_of_the_store_s_own_are_said_in_these_words() {
    let install = Install::new();
    install.write_config(&format!(
        "{LISTING_CONFIG}\n[memory]\ninline_max_bytes = 64\n"
    ));
    let succeeds = |args: &[&str]| {
        let output = run_isolated(&install, args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    for project in ["alpha", "beta"] {
        succeeds(&["project", "add", project]);
        succeeds(&[
            "memory",
            "add",
            "notes",
            "--description",
            "d",
            "--project",
            project,
        ]);
    }
    let ambiguous = run_isolated(&install, &["memory", "get", "notes"]);
    assert_eq!(ambiguous.status.code(), Some(1));
    assert!(ambiguous.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&ambiguous.stderr),
        "Error: memory 'notes' exists in projects 'alpha' and 'beta'; name the project\n"
    );

    let sixty = "t".repeat(60);
    succeeds(&[
        "memory",
        "add",
        "tone",
        "--description",
        "How to answer",
        "--load",
        "inline",
        "--body",
        &sixty,
    ]);
    let over = run_isolated(&install, &[
        "memory",
        "add",
        "deploy",
        "--description",
        "Deploy rules",
        "--load",
        "inline",
        "--body",
        "dddddddddd",
    ]);
    assert_eq!(over.status.code(), Some(1));
    assert!(over.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&over.stderr),
        "Error: inline memories would total 70 B against the 64 B inline budget (`[memory] \
         inline_max_bytes`); shorten 'tone' (60 B) or 'deploy' (10 B), or set `load: index` on one \
         that is not a standing rule\n"
    );
}

/// The ids of the root sessions of `install`, oldest first.
fn root_sessions(install: &Install) -> Vec<String> {
    let store = store(install);
    let mut statement = store
        .prepare("SELECT id FROM sessions WHERE parent_session_id IS NULL ORDER BY created_at, id")
        .expect("prepare");
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("the root sessions")
}

/// The ids `meka <args> --format json` lists under `key`.
fn listed_ids(install: &Install, args: &[&str], key: &str) -> Vec<String> {
    let mut arguments = args.to_vec();
    arguments.extend(["--format", "json"]);
    let listed = json_stdout(run_isolated(install, &arguments));
    listed[key]
        .as_array()
        .unwrap_or_else(|| panic!("{args:?} lists `{key}`: {listed}"))
        .iter()
        .map(|row| row["id"].as_str().expect("an id").to_string())
        .collect()
}

/// `session list` and `session search` leave the sub-agents' sessions out unless
/// `--include-children` asks for them, and `--limit` bounds the listing.
#[test]
fn session_list_and_search_honor_their_limit_and_whether_sub_agents_are_included() {
    let install = Install::new();
    write_capable_config(&install);
    let work = install.work_dir();
    let delegated = run_scripted_from(
        &install,
        &work,
        r#"[
          [{"type":"tool_use_start","id":"call-1","name":"agent_spawn"},
           {"type":"tool_use_end","input":{"prompt":"say hello"}},
           {"type":"message_end","stop_reason":"tool_use"}],
          [{"type":"text","text":"hello from the worker"},{"type":"message_end","stop_reason":"end_turn"}],
          [{"type":"text","text":"dispatched"},{"type":"message_end","stop_reason":"end_turn"}]
        ]"#,
        &["--oneshot", "-p", "delegate a hello"],
    );
    assert!(
        delegated.status.success(),
        "{}",
        String::from_utf8_lossy(&delegated.stderr)
    );
    let second = run_scripted_from(
        &install,
        &work,
        r#"[[{"type":"text","text":"ok"},{"type":"message_end","stop_reason":"end_turn"}]]"#,
        &["--oneshot", "-p", "a second hello"],
    );
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let mut roots = root_sessions(&install);
    assert_eq!(roots.len(), 2, "two runs, two root sessions");
    let worker: String = store(&install)
        .query_row(
            "SELECT id FROM sessions WHERE parent_session_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .expect("exactly one worker row");
    roots.sort();
    let mut every = roots.clone();
    every.push(worker);
    every.sort();
    let sorted = |mut ids: Vec<String>| {
        ids.sort();
        ids
    };

    assert_eq!(
        sorted(listed_ids(&install, &["session", "list"], "sessions")),
        roots,
        "a listing is of the root sessions"
    );
    assert_eq!(
        sorted(listed_ids(
            &install,
            &["session", "list", "--include-children"],
            "sessions"
        )),
        every,
        "`--include-children` lists the sub-agent's session too"
    );
    assert_eq!(
        listed_ids(&install, &["session", "list", "--limit", "1"], "sessions").len(),
        1,
        "`--limit` bounds the listing"
    );
    assert_eq!(
        sorted(listed_ids(
            &install,
            &["session", "search", "hello"],
            "sessions"
        )),
        roots,
        "a search is of the root sessions"
    );
    assert_eq!(
        sorted(listed_ids(
            &install,
            &["session", "search", "hello", "--include-children"],
            "sessions"
        )),
        every,
        "`--include-children` searches the sub-agent's session too"
    );
}

/// `session remove --older-than-days` counts days: a session two hours old stays where one a
/// hundred days old goes. And an id named twice fails the command for the second, which finds its
/// session gone, after the first removed it.
#[test]
fn session_remove_by_age_counts_days_and_an_id_already_gone_fails_the_command() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    for prompt in ["first", "second"] {
        let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", prompt]);
        assert!(
            created.status.success(),
            "{}",
            String::from_utf8_lossy(&created.stderr)
        );
    }
    let roots = root_sessions(&install);
    let (old, recent) = (&roots[0], &roots[1]);
    let now = chrono::Utc::now();
    for (id, age) in [
        (old, chrono::Duration::days(100)),
        (recent, chrono::Duration::hours(2)),
    ] {
        store(&install)
            .execute(
                "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
                rusqlite::params![id, (now - age).to_rfc3339()],
            )
            .expect("age the session");
    }

    let swept = run_isolated(&install, &["session", "remove", "--older-than-days", "1"]);
    assert!(
        swept.status.success() && swept.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&swept.stderr)
    );
    assert_eq!(
        root_sessions(&install),
        std::slice::from_ref(recent),
        "the session a hundred days old went and the one two hours old stayed"
    );

    let twice = run_isolated(&install, &["session", "remove", recent, recent]);
    assert_eq!(twice.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&twice.stderr),
        format!(
            "session '{recent}' not found\nError: 1 of 2 session(s) were not removed; see the \
             errors above\n"
        )
    );
    assert!(
        root_sessions(&install).is_empty(),
        "the first naming removed it"
    );
}

/// `meka --profile <name> session import` binds the archive's sessions to that profile, and
/// without the flag they keep the profile the archive names. Either way it says how to resume the
/// root it wrote.
#[test]
fn session_import_binds_the_archive_to_the_profile_the_run_names() {
    let install = Install::new();
    install.write_config(&format!(
        "{LISTING_CONFIG}\n[profiles.other]\naccount = \"mock\"\nmodel = \"other-model\"\n"
    ));
    let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let source = only_session(&install);
    let archive = install.root().join("archive.json");
    let archive = archive.to_str().expect("path");
    let exported = run_isolated(&install, &[
        "session", "export", &source, "--format", "json", "-o", archive,
    ]);
    assert!(
        exported.status.success(),
        "{}",
        String::from_utf8_lossy(&exported.stderr)
    );
    let import = |flags: &[&str]| -> String {
        let mut arguments = flags.to_vec();
        arguments.extend(["session", "import", archive]);
        let imported = run_isolated(&install, &arguments);
        assert!(
            imported.status.success(),
            "{}",
            String::from_utf8_lossy(&imported.stderr)
        );
        let id = String::from_utf8_lossy(&imported.stdout).trim().to_string();
        let said = String::from_utf8_lossy(&imported.stderr);
        assert!(
            said.contains(&format!(
                "Imported 1 session(s); resume the root with `meka -r {id}`"
            )),
            "{said}"
        );
        store(&install)
            .query_row("SELECT profile FROM sessions WHERE id = ?1", [&id], |row| {
                row.get(0)
            })
            .expect("the imported row")
    };
    assert_eq!(import(&[]), "mock", "the profile the archive names");
    assert_eq!(
        import(&["--profile", "other"]),
        "other",
        "the profile the run names"
    );
}

/// `schedule list --session` lists that session's schedules and no other's.
#[test]
fn schedule_list_narrows_to_the_session_named() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    for prompt in ["first", "second"] {
        let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", prompt]);
        assert!(
            created.status.success(),
            "{}",
            String::from_utf8_lossy(&created.stderr)
        );
    }
    let roots = root_sessions(&install);
    let schedules = [
        "7f3a1b2c-0000-4000-8000-000000000000",
        "9d4e5f6a-0000-4000-8000-000000000000",
    ];
    for (session, schedule) in roots.iter().zip(schedules) {
        plant_schedule(&install, session, schedule);
    }
    let mut every = listed_ids(&install, &["schedule", "list"], "schedules");
    every.sort();
    assert_eq!(
        every, schedules,
        "an unscoped listing is of every session's"
    );
    for (session, schedule) in roots.iter().zip(schedules) {
        assert_eq!(
            listed_ids(
                &install,
                &["schedule", "list", "--session", session],
                "schedules"
            ),
            [schedule],
            "`--session` narrows the listing to that session's"
        );
    }
}

/// A background task of `session` in the store, by `id`, in `status`; a finished one with
/// `outcome` as its result.
fn plant_task(install: &Install, id: &str, session: &str, status: &str, label: &str) {
    let now = chrono::Utc::now();
    let finished = (status != "running").then(|| now.to_rfc3339());
    let outcome = (status != "running").then_some("test result: ok");
    store(install)
        .execute(
            "INSERT INTO background_tasks (id, session_id, tool, label, status, outcome, \
             started_at, finished_at) VALUES (?1, ?2, 'shell_execute', ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                id,
                session,
                label,
                status,
                outcome,
                (now - chrono::Duration::seconds(90)).to_rfc3339(),
                finished
            ],
        )
        .expect("plant a background task");
}

/// `task list` lists every session's tasks as `GET /v1/tasks` does under `--format json`, and in
/// the table with each task's session; `--session` and `--status` narrow it, together as alone.
/// `task show` prints one by its whole id or a prefix, the listing's object under json.
#[test]
fn task_list_and_show_print_every_session_s_tasks_and_narrow_by_session_and_status() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    for prompt in ["first", "second"] {
        let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", prompt]);
        assert!(
            created.status.success(),
            "{}",
            String::from_utf8_lossy(&created.stderr)
        );
    }
    let roots = root_sessions(&install);
    let (running, completed) = (
        "7f3a1b2c-0000-4000-8000-000000000000",
        "9d4e5f6a-0000-4000-8000-000000000000",
    );
    plant_task(&install, running, &roots[0], "running", "cargo build");
    plant_task(&install, completed, &roots[1], "completed", "cargo test");

    let listed = json_stdout(run_isolated(&install, &[
        "task", "list", "--format", "json",
    ]));
    let rows = listed["tasks"].as_array().expect("a `tasks` array");
    assert_eq!(rows.len(), 2, "every session's tasks: {listed}");
    let object = rows
        .iter()
        .find(|row| row["id"] == completed)
        .unwrap_or_else(|| panic!("the completed task is listed: {listed}"));
    assert_eq!(object["session_id"], roots[1].as_str());
    assert_eq!(object["status"], "completed");
    assert_eq!(object["tool"], "shell_execute");
    assert_eq!(object["label"], "cargo test");
    assert_eq!(object["outcome"], "test result: ok");
    for (args, expected) in [
        (vec!["--session", roots[0].as_str()], vec![running]),
        (vec!["--session", &roots[1][..8]], vec![completed]),
        (vec!["--status", "completed"], vec![completed]),
        (
            vec!["--session", roots[0].as_str(), "--status", "completed"],
            vec![],
        ),
    ] {
        let mut command = vec!["task", "list"];
        command.extend(&args);
        assert_eq!(
            listed_ids(&install, &command, "tasks"),
            expected,
            "{args:?} narrows the listing"
        );
    }

    let plain = run_isolated(&install, &["task", "list"]);
    assert!(plain.status.success(), "{:?}", plain.status);
    assert!(
        plain.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    let table = String::from_utf8_lossy(&plain.stdout);
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        ["ID", "Session", "Status", "Tool", "Elapsed", "What"],
        "{table}"
    );
    assert_eq!(lines.len(), 3, "a header and a row per task: {table}");
    // The finished task's, since its elapsed time is its own and the running one's grows.
    let row = lines
        .iter()
        .find(|line| line.starts_with(&completed[..8]))
        .unwrap_or_else(|| panic!("a row for the completed task: {table}"));
    assert_eq!(
        row.split_whitespace().collect::<Vec<_>>().join(" "),
        format!(
            "{} {} completed shell_execute 1m 30s cargo test",
            &completed[..8],
            &roots[1][..8]
        ),
    );

    let shown = run_isolated(&install, &["task", "show", completed]);
    assert!(shown.status.success(), "{:?}", shown.status);
    let shown = String::from_utf8_lossy(&shown.stdout);
    let fields: Vec<Vec<&str>> = shown
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    for field in [
        vec!["id:", completed],
        vec!["session:", roots[1].as_str()],
        vec!["status:", "completed"],
        vec!["result:"],
    ] {
        assert!(fields.contains(&field), "{field:?}: {shown}");
    }
    assert!(shown.contains("\n  test result: ok\n"), "{shown}");
    for id in [completed, &completed[..6]] {
        let shown = json_stdout(run_isolated(&install, &[
            "task", "show", id, "--format", "json",
        ]));
        assert_eq!(shown, *object, "show {id} prints the listing's object");
    }
}

/// An empty `task list` says so on stderr and prints nothing, or the empty envelope under json;
/// `task show` of an id no task has, and of a prefix two sessions' tasks begin, is refused on
/// stderr with the runtime's sentence and exit code 1.
#[test]
fn task_show_refuses_an_unknown_id_and_an_ambiguous_prefix_and_an_empty_list_says_so() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let empty = run_isolated(&install, &["task", "list"]);
    assert_eq!(empty.status.code(), Some(0));
    assert!(
        empty.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&empty.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&empty.stderr),
        "No background tasks.\n"
    );
    let json = run_isolated(&install, &["task", "list", "--format", "json"]);
    assert!(
        json.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    assert_eq!(json_stdout(json), serde_json::json!({ "tasks": [] }));

    for prompt in ["first", "second"] {
        let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", prompt]);
        assert!(
            created.status.success(),
            "{}",
            String::from_utf8_lossy(&created.stderr)
        );
    }
    let roots = root_sessions(&install);
    plant_task(
        &install,
        "abcd1111-0000-4000-8000-000000000000",
        &roots[0],
        "running",
        "a",
    );
    plant_task(
        &install,
        "abcd2222-0000-4000-8000-000000000000",
        &roots[1],
        "failed",
        "b",
    );

    for (id, sentence) in [
        ("deadbeef", "Error: no background task 'deadbeef'"),
        (
            "abcd",
            "Error: task id 'abcd' is ambiguous; it matches 2 tasks",
        ),
    ] {
        for format in ["plain", "json"] {
            let refused = run_isolated(&install, &["task", "show", id, "--format", format]);
            let stderr = String::from_utf8_lossy(&refused.stderr);
            assert_eq!(refused.status.code(), Some(1), "{id} {format}: {stderr}");
            assert!(refused.stdout.is_empty(), "{id} {format}");
            assert_eq!(stderr.trim_end(), sentence, "{id} {format}");
        }
    }
}

/// `meka inbox add` on `session`, answered with the id it printed alone on stdout.
fn add_to_inbox(install: &Install, session: &str, words: &[&str]) -> String {
    let mut arguments = vec!["inbox", "add", session];
    arguments.extend(words);
    let added = run_isolated(install, &arguments);
    assert!(
        added.status.success() && added.stderr.is_empty(),
        "{arguments:?}: {}",
        String::from_utf8_lossy(&added.stderr)
    );
    let printed = String::from_utf8_lossy(&added.stdout);
    let id = printed.strip_suffix('\n').unwrap_or_default();
    assert!(
        uuid::Uuid::parse_str(id).is_ok(),
        "the item's id and nothing else: {printed:?}"
    );
    id.to_string()
}

/// `inbox add` leaves a followup and prints its id; `inbox list` shows it in the table and, under
/// json, as `GET /v1/sessions/{id}/inbox` does, the deadline read out of `[serve]`; `inbox
/// withdraw` takes it back without a word, and the inbox says it is empty. A blank `--source`
/// names nobody.
#[test]
fn inbox_add_list_and_withdraw_an_item_in_both_formats() {
    let install = Install::new();
    install.write_config(&format!(
        "{LISTING_CONFIG}\n[serve]\ninbox_retry_ceiling = \"10m\"\n"
    ));
    let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let session = only_session(&install);
    let item = add_to_inbox(&install, &session[..8], &[
        "look at the build",
        "--source",
        "ci",
    ]);
    let (class, source, body, created_at): (String, String, String, String) = store(&install)
        .query_row(
            "SELECT class, source, body, created_at FROM inbox_items WHERE id = ?1",
            [&item],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("the item's row");
    assert_eq!(
        (class.as_str(), source.as_str(), body.as_str()),
        ("followup", "ci", "look at the build")
    );

    let listed = json_stdout(run_isolated(&install, &[
        "inbox", "list", &session, "--format", "json",
    ]));
    assert_eq!(listed["session_id"], session.as_str(), "{listed}");
    assert_eq!(
        listed["items"].as_array().map(Vec::len),
        Some(1),
        "{listed}"
    );
    let object = &listed["items"][0];
    assert_eq!(object["id"], item.as_str(), "{object}");
    assert_eq!(object["session_id"], session.as_str(), "{object}");
    assert_eq!(object["class"], class.as_str(), "{object}");
    assert_eq!(object["source"], source.as_str(), "{object}");
    assert_eq!(object["state"], "pending", "{object}");
    let at = |field: &str| {
        chrono::DateTime::parse_from_rfc3339(object[field].as_str().unwrap_or_default())
            .unwrap_or_else(|error| panic!("{field}: {error}: {object}"))
    };
    let stored = chrono::DateTime::parse_from_rfc3339(&created_at).expect("the stored stamp");
    assert_eq!(at("created_at"), stored, "{object}");
    assert_eq!(
        (at("retry_until") - stored).num_seconds(),
        600,
        "the enqueue plus `[serve].inbox_retry_ceiling`: {object}"
    );

    let plain = run_isolated(&install, &["inbox", "list", &session]);
    assert!(
        plain.status.success() && plain.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    let table = String::from_utf8_lossy(&plain.stdout);
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines.len(), 2, "a header and the item's row: {table}");
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        ["ID", "Class", "State", "From", "Message"],
        "{table}"
    );
    assert_eq!(
        lines[1].split_whitespace().take(4).collect::<Vec<_>>(),
        [item.as_str(), "followup", "pending", "ci"],
        "{table}"
    );
    assert!(lines[1].ends_with("  look at the build"), "{table}");

    let withdrawn = run_isolated(&install, &["inbox", "withdraw", &session[..8], &item]);
    assert_eq!(withdrawn.status.code(), Some(0), "{withdrawn:?}");
    assert!(
        withdrawn.stdout.is_empty() && withdrawn.stderr.is_empty(),
        "{withdrawn:?}"
    );
    let empty = run_isolated(&install, &["inbox", "list", &session]);
    assert_eq!(empty.status.code(), Some(0));
    assert!(empty.stdout.is_empty(), "{empty:?}");
    assert_eq!(String::from_utf8_lossy(&empty.stderr), "No inbox items.\n");
    let listed = json_stdout(run_isolated(&install, &[
        "inbox", "list", &session, "--format", "json",
    ]));
    assert_eq!(listed["items"], serde_json::json!([]), "{listed}");

    add_to_inbox(&install, &session, &["again", "--source", "  "]);
    let listed = json_stdout(run_isolated(&install, &[
        "inbox", "list", &session, "--format", "json",
    ]));
    assert!(
        listed["items"][0].get("source").is_none(),
        "a blank source names nobody: {listed}"
    );
}

/// What the runtime refuses, `meka inbox` refuses in its words with exit code 1: a session no
/// row has, a blank message, a sub-agent's session, an item not open on the session, and one
/// already in the conversation.
#[test]
fn inbox_refuses_what_the_runtime_refuses_in_its_words() {
    let install = Install::new();
    write_capable_config(&install);
    let work = install.work_dir();
    let delegated = run_scripted_from(
        &install,
        &work,
        r#"[
          [{"type":"tool_use_start","id":"call-1","name":"agent_spawn"},
           {"type":"tool_use_end","input":{"prompt":"say hello"}},
           {"type":"message_end","stop_reason":"tool_use"}],
          [{"type":"text","text":"hello from the worker"},{"type":"message_end","stop_reason":"end_turn"}],
          [{"type":"text","text":"dispatched"},{"type":"message_end","stop_reason":"end_turn"}]
        ]"#,
        &["--oneshot", "-p", "delegate a hello"],
    );
    assert!(
        delegated.status.success(),
        "{}",
        String::from_utf8_lossy(&delegated.stderr)
    );
    let parent = root_sessions(&install).remove(0);
    let worker: String = store(&install)
        .query_row(
            "SELECT id FROM sessions WHERE parent_session_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .expect("the worker's row");
    let appended = add_to_inbox(&install, &parent, &["read this"]);
    store(&install)
        .execute(
            "UPDATE inbox_items SET appended_at = ?2 WHERE id = ?1",
            rusqlite::params![appended, chrono::Utc::now().to_rfc3339()],
        )
        .expect("put the item in the conversation");
    let missing = "00000000-0000-4000-8000-000000000000";
    let stranger = uuid::Uuid::new_v4().to_string();
    let not_found = format!("Error: session '{missing}' not found");

    for (arguments, sentence) in [
        (vec!["inbox", "list", missing], not_found.clone()),
        (vec!["inbox", "add", missing, "hello"], not_found.clone()),
        (vec!["inbox", "withdraw", missing, &stranger], not_found),
        (
            vec!["inbox", "add", &parent, "  "],
            "Error: the prompt must contain non-empty text, or at least one image".to_string(),
        ),
        (
            vec!["inbox", "add", &worker, "hello"],
            format!(
                "Error: session '{worker}' is a sub-agent of '{parent}'; continue it with \
                 `agent_followup` there"
            ),
        ),
        (
            vec!["inbox", "withdraw", &parent, &stranger],
            format!("Error: no inbox item {stranger} is open on this session"),
        ),
        (
            vec!["inbox", "withdraw", &parent, &appended],
            format!(
                "Error: inbox item {appended} is already in the conversation; only a turn can \
                 answer it now"
            ),
        ),
    ] {
        let refused = run_isolated(&install, &arguments);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(1), "{arguments:?}: {stderr}");
        assert!(refused.stdout.is_empty(), "{arguments:?}");
        assert_eq!(stderr.trim_end(), sentence, "{arguments:?}");
    }
}

/// A schedule's fire is listed from its schedule, the id cut as `meka schedule list` cuts one,
/// and under json by its schedule and the occurrences it stands for, with no sender.
#[test]
fn inbox_list_shows_a_schedule_s_fire_from_its_schedule() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let session = only_session(&install);
    let schedule = "7f3a1b2c-0000-4000-8000-000000000000";
    plant_schedule(&install, &session, schedule);
    let fire = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    store(&install)
        .execute(
            "INSERT INTO inbox_items (id, session_id, class, source, body, created_at, \
             schedule_id, occurrences, due_at, fired_at) \
             VALUES (?1, ?2, 'steer', '', 'watch the thing', ?3, ?4, 2, ?3, ?3)",
            rusqlite::params![fire, session, now, schedule],
        )
        .expect("plant a fire");

    let plain = run_isolated(&install, &["inbox", "list", &session]);
    assert!(plain.status.success(), "{plain:?}");
    let table = String::from_utf8_lossy(&plain.stdout);
    let row = table
        .lines()
        .find(|line| line.starts_with(&fire))
        .unwrap_or_else(|| panic!("a row for the fire: {table}"));
    assert_eq!(
        row.split_whitespace().take(5).collect::<Vec<_>>(),
        [
            fire.as_str(),
            "steer",
            "pending",
            "schedule",
            &schedule[..8]
        ],
        "{table}"
    );
    let listed = json_stdout(run_isolated(&install, &[
        "inbox", "list", &session, "--format", "json",
    ]));
    let object = &listed["items"][0];
    assert_eq!(
        (
            &object["schedule_id"],
            &object["occurrences"],
            object.get("source")
        ),
        (&serde_json::json!(schedule), &serde_json::json!(2), None),
        "{object}"
    );
}

/// `inbox list` is refused over a `config.toml` that does not load, in both formats: the deadline
/// it prints is read out of `[serve]`, and one read out of a file that did not load is none.
#[test]
fn inbox_list_over_a_config_that_does_not_load_is_refused() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let created = run_scripted_in_work_dir(&install, &["--oneshot", "-p", "hello"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let session = only_session(&install);
    install.write_config(&format!("stray_unknown_key = 1\n{LISTING_CONFIG}"));
    for format in ["plain", "json"] {
        let refused = run_isolated(&install, &["inbox", "list", &session, "--format", format]);
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(refused.status.code(), Some(1), "{format}: {stderr}");
        assert!(refused.stdout.is_empty(), "{format}");
        assert!(
            stderr.contains("Error: configuration error: failed to parse"),
            "{format} is refused for the file: {stderr}"
        );
        assert!(!stderr.contains("No inbox items."), "{format}: {stderr}");
    }
}

/// `meka skill` over a `config.toml` that does not load is refused with the parse error, a listing
/// and a read alike: `[skills].additional_directories` decides which roots they read, so settings
/// that did not load would answer for a store the running agent does not have.
#[test]
fn skill_commands_over_a_config_that_does_not_load_are_refused() {
    let install = Install::new();
    install.write_config(&format!("stray_unknown_key = 1\n{LISTING_CONFIG}"));
    for args in [&["skill", "list"][..], &["skill", "show", "deploy"]] {
        let output = run_isolated(&install, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            stderr.contains("Error: configuration error: failed to parse"),
            "{args:?} is refused for the file: {stderr}"
        );
        assert!(
            !stderr.contains("No skills.") && !stderr.contains("no skill named"),
            "{args:?} answers nothing of the skills: {stderr}"
        );
    }
}

/// `skill add` of a name a skill has is refused without `--force`, which leaves the skill as it
/// was, and replaces it with `--force`.
#[test]
fn skill_add_of_a_taken_name_is_refused_unless_forced() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let added = run_isolated(&install, &[
        "skill",
        "add",
        "deploy",
        "--description",
        "first",
    ]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let path = install.config_dir().join("skills/deploy/SKILL.md");
    let first = std::fs::read_to_string(&path).expect("the skill as added");
    assert!(first.contains("first"), "{first}");

    let refused = run_isolated(&install, &[
        "skill",
        "add",
        "deploy",
        "--description",
        "second",
    ]);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("skill 'deploy' already exists at")
            && stderr.contains("pass `--force` to overwrite"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("the skill after the refusal"),
        first,
        "a refused add leaves the skill as it was"
    );

    let forced = run_isolated(&install, &[
        "skill",
        "add",
        "deploy",
        "--description",
        "second",
        "--force",
    ]);
    assert!(
        forced.status.success(),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let replaced = std::fs::read_to_string(&path).expect("the skill as replaced");
    assert!(
        replaced.contains("second") && !replaced.contains("first"),
        "{replaced}"
    );
}

/// `skill get` and `skill show` of a skill that loads, beside one in the same root that does not:
/// each walks the roots and warns of the other once.
#[test]
fn skill_get_and_show_beside_a_skill_that_does_not_load() {
    let install = Install::new();
    install.write_config(LISTING_CONFIG);
    let skills = install.config_dir().join("skills");
    for (name, text) in [
        (
            "deploy",
            "---\nname: deploy\ndescription: Steps\n---\n\n# deploy\n",
        ),
        ("broken", "not a skill at all"),
    ] {
        std::fs::create_dir_all(skills.join(name)).expect("a skill directory");
        std::fs::write(skills.join(name).join("SKILL.md"), text).expect("SKILL.md");
    }
    for verb in ["get", "show"] {
        let output = run_isolated(&install, &["skill", verb, "deploy"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "`skill {verb}`: {stderr}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("deploy"),
            "`skill {verb}`"
        );
        let broken = skills.join("broken").join("SKILL.md");
        let warned = format!(
            "skipping skill 'broken' at {}: missing YAML frontmatter",
            broken.display()
        );
        let lines: Vec<&str> = stderr.lines().collect();
        assert!(
            lines.len() == 1 && lines[0].contains(" WARN ") && lines[0].ends_with(&warned),
            "`skill {verb}` warns of the skill that does not load once: {stderr}"
        );
    }
}
