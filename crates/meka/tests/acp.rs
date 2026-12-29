// Every prompt here is answered by the scripted provider, which a release build has only with
// `mock-provider`; without it there is nothing to run.
#![cfg(any(debug_assertions, feature = "mock-provider"))]
// Integration-test files are their own crate, so the `#![cfg_attr(test, allow(...))]` in
// `src/main.rs` doesn't reach here. Mirror it explicitly: tests rely on `.unwrap()` / `.expect()`
// for clear panic-on-failure semantics, and asserting against panics is the standard idiom.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "tests panic on failure by design, and indexing a JSON document is the readable form"
)]

//! End-to-end ACP integration tests. Spawn the real `meka acp` binary with `MEKA_MOCK_PROVIDER=1`
//! so a scripted [`meka_provider::mock::MockProvider`] drives deterministic `session/prompt`
//! round-trips. Tests verify the tool-call lifecycle, permission round-trip, session lifecycle
//! (load / resume / list / close), slash-skill invocation, set_mode flow, and the `fs/*` delegation
//! path.
//!
//! # Test shape
//!
//! Tests should use [`AcpTestHarness`] (and its [`AcpTestHarnessBuilder`] for tests that need to
//! seed the tempdir before spawn). The harness collapses spawn / init / session/new boilerplate to
//! ~3 lines and the [`AcpTestHarnessBuilder::pre_spawn`] hook covers tests whose mock script must
//! reference an on-disk path inside the tempdir.
//!
//! A handful of tests use the inline `tempfile::tempdir + Command::spawn + stdin/stdout pipes +
//! read_until` shape because the harness contract can't model what they need:
//! - **Multi-spawn persistence tests** (`acp_session_load_replays_persisted_turn`,
//!   `acp_session_resume_adopts_without_replay`, `acp_session_list_filters_by_cwd`,
//!   `acp_session_list_paginates_across_cursor_boundary`) seed a second child process against the
//!   same on-disk session store the first child wrote to. The harness owns its tempdir and has no
//!   "respawn against this existing tempdir" hook.
//! - **Pre-initialize protocol tests**
//!   (`acp_initialize_answers_a_version_it_does_not_speak_with_the_latest`) need to send a
//!   non-default `protocolVersion`, which the harness bakes in during `build()`.
//! - **Bespoke timing tests** (`acp_session_cancel_interrupts_running_prompt`,
//!   `acp_multi_session_parallel_prompts_dont_serialize`) rely on precise `Instant::now()`
//!   measurements outside the harness's per-request window.
//!
//! Everything else (the tool-call lifecycle, permission flows, delegation paths, sub-agent
//! forwarding, and per-session isolation) sits on the harness.

use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Stdio},
    time::{Duration, Instant},
};

#[path = "harness/support.rs"]
mod support;

use support::Install;

/// Test harness that owns the child process, stdio pipes, and a per-request window. Wraps the spawn
/// / `initialize` / `session/new` boilerplate so each test stays focused on the behavior it
/// exercises. See the module header for the inline-pattern exceptions.
struct AcpTestHarness {
    install: Install,
    child: Child,
    stdin: ChildStdin,
    reader: support::TimedLines,
    /// Drained by the spawned reader thread and kept alive so that thread can finish cleanly.
    #[allow(dead_code, reason = "held so the reader thread can finish; never read")]
    stderr_handle: std::thread::JoinHandle<String>,
    next_id: u64,
    window: Duration,
}

/// Boxed pre-spawn hook. Type-aliased to keep the builder field declaration readable
/// (clippy::type_complexity).
type PreSpawnHook = Box<dyn FnOnce(&Path) -> serde_json::Value>;

/// Boxed hook that answers the root flags `meka` is started with, ahead of `acp`, from the
/// install's root, where a directory a flag names can be made first.
type FlagsHook = Box<dyn FnOnce(&Path) -> Vec<std::ffi::OsString>>;

/// Fluent builder for [`AcpTestHarness`]. Tests that need to pre-populate files inside the spawned
/// process's tempdir use [`Self::pre_spawn`] to run a closure with the resolved `config_dir`
/// *before* the child starts. The mock script can reference paths set up there.
#[allow(dead_code, reason = "not every test uses every builder field")]
#[derive(Default)]
struct AcpTestHarnessBuilder {
    config: String,
    script: Option<serde_json::Value>,
    capabilities: serde_json::Value,
    pre_spawn: Option<PreSpawnHook>,
    flags: Option<FlagsHook>,
    config_window: Option<Duration>,
    /// Run `meka acp` in the install's root rather than where the tests run.
    in_its_root: bool,
}

#[allow(dead_code, reason = "not every test uses every builder method")]
impl AcpTestHarnessBuilder {
    fn config(mut self, toml: &str) -> Self {
        self.config = toml.to_string();
        self
    }

    fn script(mut self, value: serde_json::Value) -> Self {
        self.script = Some(value);
        self
    }

    fn script_opt(mut self, value: Option<serde_json::Value>) -> Self {
        self.script = value;
        self
    }

    fn capabilities(mut self, value: serde_json::Value) -> Self {
        self.capabilities = value;
        self
    }

    /// Run `f` with the resolved `config_dir` *before* spawn. The returned JSON value replaces the
    /// script (so the closure can reference real paths under the tempdir).
    fn pre_spawn<F>(mut self, f: F) -> Self
    where
        F: FnOnce(&Path) -> serde_json::Value + 'static,
    {
        self.pre_spawn = Some(Box::new(f));
        self
    }

    /// Start `meka` with the root flags `f` answers from the install's root, ahead of `acp`.
    fn flags<F>(mut self, f: F) -> Self
    where
        F: FnOnce(&Path) -> Vec<std::ffi::OsString> + 'static,
    {
        self.flags = Some(Box::new(f));
        self
    }

    /// Run `meka acp` in the install's root, so what it writes where it runs lands there.
    fn in_its_root(mut self) -> Self {
        self.in_its_root = true;
        self
    }

    /// Override the default 15s per-request window.
    fn window(mut self, duration: Duration) -> Self {
        self.config_window = Some(duration);
        self
    }

    fn build(self) -> AcpTestHarness {
        let install = Install::new();
        install.write_config(&self.config);

        let script = if let Some(f) = self.pre_spawn {
            f(&install.config_dir())
        } else {
            self.script
                .unwrap_or_else(|| serde_json::Value::Array(Vec::new()))
        };
        install.write_script(&script);
        let flags = self.flags.map(|f| f(install.root())).unwrap_or_default();

        let mut command = install.meka(&[]);
        if self.in_its_root {
            command.current_dir(install.root());
        }
        let mut child = command
            .args(flags)
            .arg("acp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn meka acp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr_pipe = child.stderr.take().expect("stderr");
        let reader = support::TimedLines::spawn(stdout);
        let stderr_handle = support::drain(stderr_pipe);
        let window = self.config_window.unwrap_or(Duration::from_secs(15));
        let mut harness = AcpTestHarness {
            install,
            child,
            stdin,
            reader,
            stderr_handle,
            next_id: 0,
            window,
        };
        let _ = harness.request(
            "initialize",
            serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": self.capabilities,
            }),
        );
        harness
    }
}

/// A fixture path in the harness's work directory, which sits beside `config_dir`. A file *under*
/// the config dir is inside Meka's own directory, which `file_read` refuses below `unrestricted`.
/// The directory sessions from [`AcpTestHarness::new_session`] work in, from inside a `pre_spawn`
/// closure that is handed the config directory beside it. An approved write at `read` lands only
/// under the workspace roots, so a script that expects its write to succeed targets this.
fn work_dir_beside(config_dir: &Path) -> std::path::PathBuf {
    config_dir
        .parent()
        .expect("the config directory sits under the harness's temp root")
        .join("work")
}

fn fixture_beside(config_dir: &Path, name: &str) -> std::path::PathBuf {
    config_dir
        .parent()
        .expect("the config dir sits under the temp root")
        .join("work")
        .join(name)
}

#[allow(dead_code, reason = "not every test uses every helper")]
impl AcpTestHarness {
    /// Spin up `meka acp` against a fresh tempdir with `config_toml` pre-written and
    /// `MEKA_MOCK_PROVIDER` enabled (with an empty script unless `script` is supplied).
    /// Initialize the connection but don't create a session yet.
    fn spawn(config_toml: &str, script: Option<serde_json::Value>) -> Self {
        Self::spawn_with_capabilities(config_toml, script, serde_json::json!({}))
    }

    /// As [`Self::spawn`], but pass `client_capabilities` to the `initialize` handler. Tests that
    /// exercise the `fs.*` or `terminal` delegation paths flip the relevant capability bits here.
    fn spawn_with_capabilities(
        config_toml: &str,
        script: Option<serde_json::Value>,
        client_capabilities: serde_json::Value,
    ) -> Self {
        Self::builder()
            .config(config_toml)
            .script_opt(script)
            .capabilities(client_capabilities)
            .build()
    }

    fn builder() -> AcpTestHarnessBuilder {
        AcpTestHarnessBuilder::default()
    }

    fn config_dir(&self) -> std::path::PathBuf {
        self.install.config_dir()
    }

    /// The directory sessions from [`Self::new_session`] work in: a project directory, not Meka's
    /// own config directory, which the write fence refuses at `workspace`.
    fn work_dir(&self) -> std::path::PathBuf {
        self.install.work_dir()
    }

    /// The store the spawned process is using, for a test that has to act as a *second* writer of a
    /// row Meka reads. See `tests/multiprocess.rs` for the same reasoning at length.
    fn database(&self) -> std::path::PathBuf {
        self.install.database()
    }

    /// Send a JSON-RPC request and return the parsed response. Uses a monotonically increasing
    /// request id; tests don't need to pick ids themselves. Convenience wrapper over
    /// [`Self::send_request`] + [`Self::await_response`].
    fn request(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.send_request(method, params);
        self.await_response(id)
    }

    /// Fire a JSON-RPC request and return the id without waiting. Use [`Self::await_response`] or
    /// [`Self::collect_updates`] to pick up the response later. Useful when a test fires a prompt,
    /// observes intermediate notifications, then collects the final response.
    fn send_request(&mut self, method: &str, params: serde_json::Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{request}").expect("write request");
        id
    }

    /// Fire a JSON-RPC notification (no id, no response). Used for `session/cancel`.
    fn notify(&mut self, method: &str, params: serde_json::Value) {
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{notification}").expect("write notification");
    }

    /// Block until the response for `id` arrives. Side-channel notifications + Meka-issued requests
    /// on the same connection are silently dropped (the latter is the right call only when the test
    /// isn't expected to provoke any).
    fn await_response(&mut self, id: u64) -> serde_json::Value {
        self.await_response_with_dispatch(id, |_| None)
    }

    /// Block until the response for `id` arrives, dispatching any Meka-issued requests through
    /// `handler`. The handler returns `Some(response)` to answer, or `None` to ignore.
    fn await_response_with_dispatch<F>(&mut self, id: u64, mut handler: F) -> serde_json::Value
    where
        F: FnMut(&serde_json::Value) -> Option<serde_json::Value>,
    {
        let needle = format!("\"id\":{id}");
        let lines = read_until_with_dispatch(
            &mut self.reader,
            &mut self.stdin,
            Instant::now() + self.window,
            |value| handler(value),
            |line| response_matches(line, &needle),
        );
        let line = match lines.iter().find(|line| response_matches(line, &needle)) {
            Some(line) => line.clone(),
            None => {
                let collected = lines.join("");
                panic!("no response for id={id}; transcript:\n{collected}",);
            }
        };
        serde_json::from_str(&line).unwrap_or_else(|error| {
            panic!("response for id={id} was not JSON ({error}): {line}");
        })
    }

    /// Drain every `session/update` for `session_id` that Meka has already emitted, with no prompt
    /// outstanding.
    ///
    /// Every other update helper is keyed to a pending `session/prompt`; a scheduled turn has none,
    /// which is the property under test. Termination comes from a `session/list` sent afterwards:
    /// stdio preserves order, so its response cannot arrive before the notifications queued ahead
    /// of it, and waiting on a reply Meka is guaranteed to send means a regression fails the
    /// test instead of blocking the suite on a `read_line` that never returns.
    fn drain_unsolicited_updates(&mut self, session_id: &str) -> Vec<serde_json::Value> {
        let id = self.send_request("session/list", serde_json::json!({}));
        let needle = format!("\"id\":{id}");
        let session_id_owned = session_id.to_string();
        let lines = read_until_with_dispatch(
            &mut self.reader,
            &mut self.stdin,
            Instant::now() + self.window,
            |_| None,
            |line| response_matches(line, &needle),
        );
        lines
            .iter()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|value| value["method"] == "session/update")
            .filter(|value| value["params"]["sessionId"] == session_id_owned)
            .collect()
    }

    /// Collect every `session/update` notification for `session_id` plus the eventual response for
    /// `id`. Captures everything the agent emits during a prompt turn, which is the single most
    /// reused pattern in the existing test file. Side-channel Meka-issued requests are silently
    /// ignored; if a test expects them, use [`Self::collect_updates_with_dispatch`] instead.
    fn collect_updates(
        &mut self,
        session_id: &str,
        id: u64,
    ) -> (Vec<serde_json::Value>, serde_json::Value) {
        self.collect_updates_with_dispatch(session_id, id, |_| None)
    }

    /// As [`Self::collect_updates`], but dispatch Meka-issued requests via `handler`. Used by tests
    /// that watch the session/update stream *and* answer fs / terminal delegation.
    ///
    /// The free [`read_until_with_dispatch`] only invokes its dispatch closure on JSON-RPC
    /// *requests* (those with both `method` and `id`). Notifications carry `method` but no `id`, so
    /// we can't piggy-back on it; drive a parallel loop here that also captures `session/update`
    /// notifications for the target `session_id`.
    fn collect_updates_with_dispatch<F>(
        &mut self,
        session_id: &str,
        id: u64,
        mut handler: F,
    ) -> (Vec<serde_json::Value>, serde_json::Value)
    where
        F: FnMut(&serde_json::Value) -> Option<serde_json::Value>,
    {
        let needle = format!("\"id\":{id}");
        let mut updates: Vec<serde_json::Value> = Vec::new();
        let mut response: Option<serde_json::Value> = None;
        let mut transcript = String::new();
        let deadline = Instant::now() + self.window;
        while let Some(line) = self.reader.next_line(deadline) {
            transcript.push_str(&line);
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if value["method"] == "session/update"
                && value["params"]["sessionId"].as_str() == Some(session_id)
            {
                updates.push(value.clone());
                continue;
            }
            if value.get("method").is_some()
                && value.get("id").is_some()
                && let Some(reply) = handler(&value)
            {
                let _ = writeln!(self.stdin, "{reply}");
                continue;
            }
            if line.contains(&needle) && response_matches(&line, &needle) {
                response = Some(value);
                break;
            }
        }
        let response = response
            .unwrap_or_else(|| panic!("no response for id={id}; transcript:\n{transcript}",));
        (updates, response)
    }

    /// Create a session in `config_dir` and return its id. Most tests do this once at start of a
    /// scenario.
    fn new_session(&mut self) -> String {
        let cwd = self.install.work_dir();
        let response = self.request(
            "session/new",
            serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
        );
        response["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("session/new did not return a sessionId: {response}"))
            .to_string()
    }

    /// Fire a `session/prompt` against `session_id` and return the request id. Pair with
    /// [`Self::collect_updates`] or [`Self::await_response`] to read the result.
    fn prompt(&mut self, session_id: &str, text: &str) -> u64 {
        self.send_request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": text }],
            }),
        )
    }

    /// Fire a `session/cancel` notification for `session_id`.
    fn cancel(&mut self, session_id: &str) {
        self.notify(
            "session/cancel",
            serde_json::json!({ "sessionId": session_id }),
        );
    }

    /// One-shot `session/set_mode` round-trip.
    fn set_mode(&mut self, session_id: &str, mode: &str) -> serde_json::Value {
        self.request(
            "session/set_mode",
            serde_json::json!({
                "sessionId": session_id,
                "modeId": mode,
            }),
        )
    }

    /// One-shot `session/close` round-trip.
    fn close_session(&mut self, session_id: &str) -> serde_json::Value {
        self.request(
            "session/close",
            serde_json::json!({ "sessionId": session_id }),
        )
    }
}

/// Returns `true` when `line` is the response (or error) message for the given `id` needle. Used by
/// [`AcpTestHarness`] helpers that stop reading once the awaited response arrives. The secondary
/// check on `result` / `error` filters out incoming Meka-issued *requests* that happen to share an
/// id with our response we're awaiting (the dispatch loop renumbers those, but
/// belt-and-suspenders).
fn response_matches(line: &str, needle: &str) -> bool {
    if !line.contains(needle) {
        return false;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    value.get("result").is_some() || value.get("error").is_some()
}

impl Drop for AcpTestHarness {
    fn drop(&mut self) {
        // Best-effort cleanup; we already closed stdin or killed the child in `drain_stderr` for
        // failing tests, but a happy-path test that returns normally still needs the child reaped.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A deadline `seconds` from now, for one wait.
///
/// Each wait gets its own budget rather than a share of one. A single `Instant` computed at the top
/// of a test is a stopwatch, not a timeout: it is checked *before* each `read_line`, so once it
/// passes, every later read returns nothing instantly and the test fails with an empty transcript
/// naming a request the child was never given time to answer. On a loaded runner a slow child start
/// can spend the whole budget during `initialize` and `session/new`, and the first real assertion
/// of a test then fails for a timeout it never actually reached.
fn window(seconds: u64) -> Instant {
    Instant::now() + Duration::from_secs(seconds)
}

/// Read lines until either `f` returns `true`, EOF, or the deadline elapses. Collects every line
/// read so test failures can dump the JSON-RPC stream for diagnosis.
///
/// The deadline bounds each read, not only the gaps between them: a child that goes silent
/// mid-request fails the test at the deadline instead of blocking the suite in `read_line`.
fn read_until<F>(reader: &mut support::TimedLines, deadline: Instant, mut f: F) -> Vec<String>
where
    F: FnMut(&str) -> bool,
{
    let mut lines = Vec::new();
    while let Some(line) = reader.next_line(deadline) {
        let stop = f(&line);
        lines.push(line);
        if stop {
            return lines;
        }
    }
    lines
}

/// Variant of [`read_until`] that also answers incoming JSON-RPC *requests* from Meka. Any line
/// that parses to a JSON object with both a `method` and an `id` field is treated as a Meka-issued
/// request; `dispatch` is invoked with the parsed value and its `Some(response)` return value is
/// written back to Meka's stdin. Tests use this to play the client side of the `fs/*` and
/// `terminal/*` round-trips.
fn read_until_with_dispatch<W, D, F>(
    reader: &mut support::TimedLines,
    stdin: &mut W,
    deadline: Instant,
    mut dispatch: D,
    mut stop: F,
) -> Vec<String>
where
    W: Write,
    D: FnMut(&serde_json::Value) -> Option<serde_json::Value>,
    F: FnMut(&str) -> bool,
{
    let mut lines = Vec::new();
    while let Some(line) = reader.next_line(deadline) {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
            && value.get("method").is_some()
            && value.get("id").is_some()
            && let Some(response) = dispatch(&value)
        {
            // Failure to write to stdin means the child is gone; surface it via the deadline loop
            // rather than panicking from inside the helper.
            let _ = writeln!(stdin, "{response}");
        }
        let should_stop = stop(&line);
        lines.push(line);
        if should_stop {
            return lines;
        }
    }
    lines
}

#[test]
fn acp_tool_call_lifecycle_round_trips_through_mock_provider() {
    // Fake config + credential so a real provider stack is built. The mock provider then stands in
    // for it before any HTTP call is attempted.
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            // Target file for the scripted `file_read` call. Real tool runs against this path, so
            // it must exist. In the work directory beside the config dir: `file_read` refuses
            // Meka's own directory below `unrestricted`.
            let target = fixture_beside(config_dir, "target.txt");
            std::fs::write(&target, "hello from mock test\n").expect("write target");
            serde_json::json!([
                [
                    { "type": "text", "text": "reading the file...\n" },
                    { "type": "tool_use_start", "id": "call_1", "name": "file_read" },
                    { "type": "tool_use_end", "input": { "path": target.to_str().unwrap() } },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done!" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "read the target file");
    let (updates, response) = harness.collect_updates(&session_id, id);

    let saw_tool_call = updates.iter().any(|value| {
        let update = &value["params"]["update"];
        if update["sessionUpdate"] != "tool_call" {
            return false;
        }
        assert_eq!(
            update["kind"], "read",
            "expected tool kind 'read': {update}"
        );
        assert_eq!(
            update["status"], "in_progress",
            "expected tool_call status in_progress: {update}",
        );
        // The title carries the tool's name, then the resolved primary argument (the path): not
        // the bare name alone, and not a second vocabulary.
        let title = update["title"].as_str().unwrap_or("");
        assert!(
            title.starts_with("file_read ") && title.contains("target.txt"),
            "tool_call title should be 'file_read <path>': {update}",
        );
        true
    });
    assert!(
        saw_tool_call,
        "expected a session/update with sessionUpdate=tool_call; updates: {updates:?}",
    );
    assert!(
        updates.iter().any(|value| {
            let update = &value["params"]["update"];
            update["sessionUpdate"] == "tool_call_update" && update["status"] == "completed"
        }),
        "expected a tool_call_update with status=completed; updates: {updates:?}",
    );
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "expected stopReason=end_turn; full response: {response}",
    );
}

/// A `checklist_add` call surfaces as a `plan` session/update with one entry per item.
#[test]
fn acp_checklist_tool_emits_plan_update() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|_dir| {
            serde_json::json!([
                [
                    { "type": "text", "text": "planning...\n" },
                    { "type": "tool_use_start", "id": "call_checklist", "name": "checklist_add" },
                    {
                        "type": "tool_use_end",
                        "input": { "items": ["First", "Second"] }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "make a plan");
    let (updates, response) = harness.collect_updates(&session_id, id);

    let plan = updates
        .iter()
        .find(|value| value["params"]["update"]["sessionUpdate"] == "plan")
        .unwrap_or_else(|| panic!("expected a plan session/update; updates: {updates:?}"));
    let entries = plan["params"]["update"]["entries"]
        .as_array()
        .expect("plan entries array");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["content"], "First");
    assert_eq!(entries[0]["status"], "pending");
    assert_eq!(response["result"]["stopReason"], "end_turn");
}

/// The first turn of a fresh session emits a `session_info_update` carrying the title (the first
/// user message preview: the words, not the agent's context block).
#[test]
fn acp_first_turn_emits_session_info_update_title() {
    let script = serde_json::json!([[
        { "type": "text", "text": "ok" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "explain the build system");
    let (updates, _response) = harness.collect_updates(&session_id, id);

    let info = updates
        .iter()
        .find(|value| value["params"]["update"]["sessionUpdate"] == "session_info_update")
        .unwrap_or_else(|| panic!("expected a session_info_update; updates: {updates:?}"));
    assert_eq!(
        info["params"]["update"]["title"],
        "explain the build system"
    );
}

/// A provider advisory reaches the editor as an assistant-message chunk prefixed `[Meka]`.
///
/// A client that did not advertise `session.notices` has no other door for an advisory, and the
/// prefix is the only thing letting it filter or style one. The degrade-and-retry uses it to
/// say that content was removed from the turn, which makes this the difference between an editor
/// user being told and a tool result quietly changing under them.
#[test]
fn acp_forwards_a_provider_notice_as_a_prefixed_assistant_chunk() {
    let script = serde_json::json!([[
        { "type": "notice", "message": "context is filling up" },
        { "type": "text", "text": "ok" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "hello");
    let (updates, _response) = harness.collect_updates(&session_id, id);

    let chunks: Vec<&str> = updates
        .iter()
        .filter(|value| value["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|value| value["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert!(
        chunks.contains(&"[Meka] context is filling up"),
        "the advisory must reach the client, prefixed: {chunks:?}"
    );
}

/// The same advisory is a `notice` for a client that advertised `session.notices`, at its level's
/// severity and with nothing in the transcript: the protocol lets an agent send one to no other
/// client, and the chunk beside it would say the same thing twice.
#[test]
fn acp_sends_an_advisory_as_a_notice_to_a_client_that_advertises_it() {
    let script = serde_json::json!([[
        { "type": "notice", "message": "context is filling up" },
        { "type": "text", "text": "ok" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        ACP_INVALID_PARAMS_CONFIG,
        Some(script),
        serde_json::json!({"session": {"notices": {}}}),
    );
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "hello");
    let (updates, _response) = harness.collect_updates(&session_id, id);

    let notices: Vec<&serde_json::Value> = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "notice")
        .collect();
    assert_eq!(notices.len(), 1, "{updates:?}");
    assert_eq!(notices[0]["severity"], "info");
    assert_eq!(notices[0]["title"], "context is filling up");
    assert!(
        !updates.iter().any(|value| {
            value["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("[Meka]"))
        }),
        "the notice replaces the chunk rather than doubling it: {updates:?}"
    );
}

/// `session/prompt` reports session-cumulative token usage on the response, alongside the
/// `usage_update` notifications that carry the context gauge.
#[test]
fn acp_prompt_response_carries_token_usage() {
    let script = serde_json::json!([[
        { "type": "text", "text": "ok" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "hello");
    let (_updates, response) = harness.collect_updates(&session_id, id);

    let usage = &response["result"]["usage"];
    assert!(
        usage.is_object(),
        "expected usage on the prompt response; full response: {response}"
    );
    // Every counter is reported, including the cache tiers, rather than left off the wire. The
    // values are all zero because the mock provider emits no token-usage events by design (see
    // `provider::mock`), so this pins the shape and the wiring, not the arithmetic.
    for field in [
        "totalTokens",
        "inputTokens",
        "outputTokens",
        "cachedReadTokens",
        "cachedWriteTokens",
    ] {
        assert!(
            usage[field].is_u64(),
            "expected {field} on the usage object; usage: {usage}"
        );
    }
    // Omitted deliberately: Meka doesn't meter reasoning separately from output.
    assert!(usage["thoughtTokens"].is_null(), "usage: {usage}");
}

/// The ACP config with a window the gauge can be divided by.
const ACP_WINDOWED_CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
context_window = 200000
"#;

/// The `usage_update` pairs among `updates`, as `(used, size)`, in order.
fn usage_updates(updates: &[serde_json::Value]) -> Vec<(u64, u64)> {
    updates
        .iter()
        .map(|value| &value["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "usage_update")
        .map(|update| {
            (
                update["used"].as_u64().unwrap_or(0),
                update["size"].as_u64().unwrap_or(0),
            )
        })
        .collect()
}

/// The context gauge follows the provider's measurement rather than the turn's end: a tool loop
/// moves an editor's gauge once per accepted round, against the profile's window.
#[test]
fn acp_usage_update_follows_every_provider_round() {
    let mut harness = AcpTestHarness::builder()
        .config(ACP_WINDOWED_CONFIG)
        .pre_spawn(|config_dir| {
            // A real tool round, and one that leaves nothing open: a checklist item would draw
            // nudge rounds the script has no usage for.
            let target = fixture_beside(config_dir, "target.txt");
            std::fs::write(&target, "hello\n").expect("write target");
            serde_json::json!([
                [
                    { "type": "usage", "input_tokens": 1000 },
                    { "type": "tool_use_start", "id": "call_1", "name": "file_read" },
                    { "type": "tool_use_end", "input": { "path": target.to_str().unwrap() } },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "usage", "input_tokens": 2000 },
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "read the target file");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    // The empty gauge first: `session/new` says it after its response, which is where the
    // client first learns the id, so it is read with the prompt's updates.
    assert_eq!(
        usage_updates(&updates),
        vec![(0, 200_000), (1000, 200_000), (2000, 200_000)],
        "the new session's seed, then one usage_update per accepted round; updates:\n{updates:#?}"
    );
}

/// A reopened session says the occupancy its row recorded ahead of any turn, so an editor's gauge
/// is not empty until the first reply.
#[test]
fn a_loaded_session_says_its_recorded_occupancy_ahead_of_any_turn() {
    let script = serde_json::json!([[
        { "type": "usage", "input_tokens": 1234 },
        { "type": "text", "text": "ok" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_WINDOWED_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "hello");
    let (_updates, _response) = harness.collect_updates(&session_id, id);
    harness.close_session(&session_id);

    let cwd = harness.work_dir();
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(response["result"].is_object(), "{response}");
    assert_eq!(
        usage_updates(&updates),
        vec![(1234, 200_000)],
        "the load says the recorded occupancy once; updates:\n{updates:#?}"
    );
}

/// A turn that reports `tool_use` but carries no tool-call block leaves the agent with nothing to
/// run and nothing to show. It happens for real: an OpenAI-compatible endpoint that coalesces its
/// final delta into the `finish_reason` chunk can have that delta dropped, so the tool call
/// vanishes and only the stop reason survives. The client gets a terminal stop reason rather than
/// a silent turn it waits on forever, and no words Meka would put in the model's mouth.
#[test]
fn acp_turn_with_tool_use_stop_but_no_tool_call_still_reports_to_the_client() {
    let script = serde_json::json!([[
        { "type": "message_end", "stop_reason": "tool_use" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "search the web");
    let (updates, response) = harness.collect_updates(&session_id, id);

    assert!(
        !updates
            .iter()
            .any(|value| value["params"]["update"]["sessionUpdate"] == "agent_message_chunk"),
        "an empty reply has no words to relay; updates: {updates:?}"
    );

    // No tool call was made, so the turn ends normally. A client that saw `tool_use` with no
    // `tool_call` update and no terminal stop reason would sit waiting on a call that never came.
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "full response: {response}"
    );
    assert!(
        !updates
            .iter()
            .any(|value| value["params"]["update"]["sessionUpdate"] == "tool_call"),
        "no tool call was made, so none must be announced; updates: {updates:?}"
    );
}

/// Outcome the test wants the synthetic ACP client to send back when the agent issues
/// `session/request_permission`.
#[derive(Debug, Clone, Copy)]
enum PermissionAnswer {
    AllowOnce,
    RejectOnce,
}

/// An ACP session at `workspace` writes inside its cwd and is refused outside it.
///
/// Without it, the fence could stop being applied to a session `session/new` created and nothing
/// on this surface would notice.
///
/// Asserts disk state rather than the tool-call status, because a tool that never ran and one the
/// fence refused report the same way.
#[test]
fn an_acp_session_at_workspace_is_fenced_to_its_cwd() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "workspace"
enabled = ["read", "workspace", "unrestricted"]
"#;
    let outside_dir = tempfile::tempdir().expect("tempdir");
    let outside = outside_dir.path().join("escaped.txt");
    let outside_for_script = outside.clone();

    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(move |config_dir| {
            // The session's cwd is the harness's work directory beside the config dir, so this one
            // is inside the boundary. Not the config dir itself: Meka's own directories are
            // refused at `workspace` whatever the roots are.
            let inside = config_dir
                .parent()
                .expect("the config dir sits under the tempdir")
                .join("work")
                .join("inside.txt");
            serde_json::json!([
                [
                    { "type": "tool_use_start", "id": "call_in", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": inside.to_str().unwrap(), "content": "in" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "tool_use_start", "id": "call_out", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": {
                            "path": outside_for_script.to_str().unwrap(),
                            "content": "out"
                        }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();

    let inside = harness.work_dir().join("inside.txt");
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "write both");
    let _ = harness.await_response(id);

    assert!(
        inside.exists(),
        "a write inside the session cwd must land at workspace"
    );
    assert_eq!(std::fs::read_to_string(&inside).expect("read back"), "in");
    assert!(
        !outside.exists(),
        "a write outside every root must be refused at workspace"
    );
}

/// Drive a full `meka acp` permission round-trip with the mock provider. The scripted turn calls
/// `file_write` (which, above `read` with approvals on, triggers a `session/request_permission`);
/// the test auto-responds with the configured outcome and asserts the resulting tool-call status.
fn run_permission_scenario(answer: PermissionAnswer) {
    // `read` with approvals on: a write is above the level, so it triggers the round-trip we want
    // to exercise.
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
approvals = true
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            let target = work_dir_beside(config_dir).join("out.txt");
            serde_json::json!([
                [
                    { "type": "text", "text": "writing the file...\n" },
                    { "type": "tool_use_start", "id": "call_write", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": target.to_str().unwrap(), "content": "hello" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done!" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "write the file");

    let option_id = match answer {
        PermissionAnswer::AllowOnce => "allow_once",
        PermissionAnswer::RejectOnce => "reject_once",
    };
    let mut saw_permission_request = false;
    let (updates, response) = harness.collect_updates_with_dispatch(&session_id, id, |value| {
        match value["method"].as_str() {
            Some("session/request_permission") => {
                saw_permission_request = true;
                // What the editor is asked to approve: the tool's name, every argument (so the
                // write's content is on screen, not only its path), and sticky options that name
                // the tool in the same words as the title.
                let tool_call = &value["params"]["toolCall"];
                assert!(
                    tool_call["title"]
                        .as_str()
                        .is_some_and(|title| title.starts_with("file_write ")),
                    "the permission title opens with the tool's name: {value}"
                );
                assert_eq!(
                    tool_call["rawInput"]["content"], "hello",
                    "rawInput carries the call's arguments: {value}"
                );
                assert_eq!(
                    tool_call["toolCallId"], "call_write",
                    "the prompt names the call the editor already shows, not a card of its own: \
                     {value}"
                );
                let content_text = tool_call["content"][0]["content"]["text"]
                    .as_str()
                    .unwrap_or_default();
                assert!(
                    content_text.contains("\"content\": \"hello\""),
                    "the content block shows the arguments to a client that renders content \
                     rather than rawInput: {value}"
                );
                let option_names: Vec<&str> = value["params"]["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|option| option["name"].as_str())
                    .collect();
                assert!(
                    option_names.contains(&"Always allow any file_write")
                        && option_names.contains(&"Always deny any file_write"),
                    "the sticky options name the tool the way the title does: {option_names:?}"
                );
                Some(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": value["id"].clone(),
                    "result": {
                        "outcome": { "outcome": "selected", "optionId": option_id }
                    }
                }))
            }
            _ => None,
        }
    });

    assert!(
        saw_permission_request,
        "expected a session/request_permission from the agent; updates: {updates:?}",
    );

    let status = updates
        .iter()
        .filter_map(|value| {
            let update = &value["params"]["update"];
            if update["sessionUpdate"] != "tool_call_update" {
                return None;
            }
            update["status"].as_str().map(str::to_string)
        })
        .next_back()
        .unwrap_or_else(|| {
            panic!("expected a tool_call_update with a status; updates: {updates:?}",)
        });
    match answer {
        PermissionAnswer::AllowOnce => assert_eq!(
            status, "completed",
            "allow_once should let file_write complete; updates: {updates:?}",
        ),
        PermissionAnswer::RejectOnce => assert_eq!(
            status, "failed",
            "reject_once should fail the tool call; updates: {updates:?}",
        ),
    }
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "expected stopReason=end_turn after permission outcome was handled; full response: {response}",
    );
}

#[test]
fn acp_permission_allow_once_runs_tool_and_completes_turn() {
    // A session with approvals on where the client answers `allow_once` must actually run the
    // gated tool.
    run_permission_scenario(PermissionAnswer::AllowOnce);
}

#[test]
fn acp_permission_reject_once_fails_tool_but_completes_turn() {
    run_permission_scenario(PermissionAnswer::RejectOnce);
}

/// a session that ran one prompt + tool round-trip is closed and then loaded by id; the load
/// handler must replay `user_message_chunk`, `agent_message_chunk`, `tool_call` (read kind), and a
/// `tool_call_update` with `status=completed` before responding with `LoadSessionResponse`.
#[test]
fn acp_session_load_replays_persisted_turn() {
    let install = Install::new();
    let config_dir = install.config_dir();

    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    install.write_config(config_toml);

    // Beside the config dir, not in it: `file_read` refuses Meka's own directory below
    // `unrestricted`.
    let target = install.root().join("target.txt");
    std::fs::write(&target, "hello from reload test\n").expect("write target");

    let script = serde_json::json!([
        [
            { "type": "text", "text": "reading the file...\n" },
            { "type": "tool_use_start", "id": "call_1", "name": "file_read" },
            { "type": "tool_use_end", "input": { "path": target.to_str().unwrap() } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "tool_use_start", "id": "call_2", "name": "checklist_add" },
            { "type": "tool_use_end", "input": { "items": ["write the tests"] } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "I have planned it." },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "tool_use_start", "id": "call_3", "name": "checklist_edit" },
            { "type": "tool_use_end", "input": { "id": 1, "status": "completed" } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "done!" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    install.write_script(&script);

    // First run: drive one prompt to populate the session, capture sessionId, then exit cleanly.
    // The turn is nudged once on the way (the reply after `checklist_add` leaves the item open),
    // so the persisted conversation holds a nudge for the replay below to account for.
    let session_id = {
        let mut child = install
            .meka(&["acp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn meka acp");
        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr_pipe = child.stderr.take().expect("stderr");
        let mut reader = support::TimedLines::spawn(stdout);
        let stderr_handle = std::thread::spawn(move || {
            let mut buffer = String::new();
            let mut stderr_reader = BufReader::new(stderr_pipe);
            while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
            buffer
        });

        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
        )
        .expect("initialize");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

        let new_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": config_dir, "mcpServers": [] }
        });
        writeln!(stdin, "{new_request}").expect("session/new");
        let new_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":2"));
        let new_line = new_lines
            .iter()
            .find(|line| line.contains("\"id\":2"))
            .expect("session/new response");
        let new_response: serde_json::Value =
            serde_json::from_str(new_line).expect("session/new JSON parses");
        let session_id = new_response["result"]["sessionId"]
            .as_str()
            .expect("sessionId is a string")
            .to_string();

        let prompt_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "read the target file" }]
            }
        });
        writeln!(stdin, "{prompt_request}").expect("write session/prompt");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":3"));

        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        let _ = stderr_handle.join();
        session_id
    };

    // Second run: load the persisted session and assert the replay stream.
    let mut child = install
        .meka(&["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn meka acp #2");

    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let stderr_pipe = child.stderr.take().expect("stderr");
    let mut reader = support::TimedLines::spawn(stdout);
    let stderr_handle = std::thread::spawn(move || {
        let mut buffer = String::new();
        let mut stderr_reader = BufReader::new(stderr_pipe);
        while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
        buffer
    });

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
    )
    .expect("initialize");
    let init_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));
    // Confirm session-management capabilities were advertised.
    let init_response: serde_json::Value = serde_json::from_str(
        init_lines
            .iter()
            .find(|line| line.contains("\"id\":1"))
            .expect("init response"),
    )
    .expect("init parses");
    assert_eq!(
        init_response["result"]["agentCapabilities"]["loadSession"],
        true,
    );
    assert!(
        init_response["result"]["agentCapabilities"]["sessionCapabilities"]["list"].is_object(),
        "expected sessionCapabilities.list to be advertised; got: {init_response}",
    );

    let load_request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session/load",
        "params": {
            "sessionId": session_id,
            "cwd": config_dir,
            "mcpServers": []
        }
    });
    writeln!(stdin, "{load_request}").expect("session/load");
    let load_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":4"));

    let mut saw_user_chunk = false;
    let mut saw_agent_chunk = false;
    let mut saw_nudge_direction = false;
    let mut saw_tool_call = false;
    let mut saw_tool_call_update_completed = false;
    let mut load_response: Option<serde_json::Value> = None;
    for line in &load_lines {
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(error) => panic!("stdout line is not valid JSON-RPC: {line} ({error})",),
        };
        if value["method"] == "session/update" {
            let update = &value["params"]["update"];
            match update["sessionUpdate"].as_str() {
                Some("user_message_chunk") => {
                    saw_user_chunk = true;
                    let text = update["content"]["text"].as_str().unwrap_or_default();
                    assert!(
                        !text.starts_with("[Checklist:"),
                        "the nudge is Meka's words, never replayed as the user's: {line}"
                    );
                }
                Some("agent_message_chunk") => {
                    saw_agent_chunk = true;
                    if update["content"]["text"].as_str().is_some_and(|text| {
                        text.contains("(Checklist: items still open, continuing)")
                    }) {
                        saw_nudge_direction = true;
                    }
                }
                Some("tool_call") => {
                    if update["title"]
                        .as_str()
                        .is_some_and(|title| title.starts_with("file_read"))
                    {
                        assert_eq!(update["kind"], "read");
                    }
                    saw_tool_call = true;
                }
                Some("tool_call_update") if update["status"] == "completed" => {
                    saw_tool_call_update_completed = true;
                }
                _ => {}
            }
        }
        if value["id"] == 4 {
            load_response = Some(value);
        }
    }

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    let dump = || load_lines.join("");

    assert!(
        saw_user_chunk,
        "replay must emit user_message_chunk; stream:\n{}\nSTDERR:\n{}",
        dump(),
        stderr_handle.join().unwrap_or_default(),
    );
    assert!(
        saw_agent_chunk,
        "replay must emit agent_message_chunk; stream:\n{}",
        dump()
    );
    assert!(
        saw_nudge_direction,
        "the replayed nudge is the stage direction the live run showed; stream:\n{}",
        dump()
    );
    assert!(
        saw_tool_call,
        "replay must emit tool_call; stream:\n{}",
        dump()
    );
    assert!(
        saw_tool_call_update_completed,
        "replay must emit tool_call_update completed; stream:\n{}",
        dump(),
    );

    let response =
        load_response.unwrap_or_else(|| panic!("no LoadSessionResponse; stream:\n{}", dump()));
    assert!(
        response["result"].is_object(),
        "expected an object result for session/load: {response}",
    );
}

/// Poll `child.try_wait()` until the process exits or `timeout` elapses. Returns the exit status,
/// or `None` on timeout (the caller decides whether that's a failure and is responsible for killing
/// the child).
fn wait_for_exit(child: &mut Child, timeout: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => return None,
        }
    }
}

/// `meka acp` must exit (releasing its session `flock`) when the client disconnects (stdin EOF),
/// instead of lingering as an orphan that pins the lock. Run 1 takes the lock via
/// `session/new` + a prompt, then drops stdin WITHOUT `session/close` or `kill`; the process must
/// exit on its own. Run 2 then loads the same session from a fresh process and must succeed (not
/// `SessionLocked`), proving run 1 released the lock by exiting.
#[test]
fn acp_exits_and_releases_lock_on_stdin_eof() {
    let install = Install::new();
    let config_dir = install.config_dir();

    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    install.write_config(config_toml);

    let script = serde_json::json!([
        [
            { "type": "text", "text": "done!" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    install.write_script(&script);

    // Run 1: take the session lock, then disconnect by dropping stdin (no session/close, no kill).
    let session_id = {
        let mut child = install
            .meka(&["acp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn meka acp");
        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr_pipe = child.stderr.take().expect("stderr");
        let stderr_handle = std::thread::spawn(move || {
            let mut buffer = String::new();
            let mut stderr_reader = BufReader::new(stderr_pipe);
            while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
            buffer
        });
        let mut reader = support::TimedLines::spawn(stdout);

        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
        )
        .expect("initialize");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

        let new_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": config_dir, "mcpServers": [] }
        });
        writeln!(stdin, "{new_request}").expect("session/new");
        let new_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":2"));
        let session_id = serde_json::from_str::<serde_json::Value>(
            new_lines
                .iter()
                .find(|line| line.contains("\"id\":2"))
                .expect("session/new response"),
        )
        .expect("parse")["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        // One prompt so the session lock is definitely held.
        let prompt_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": { "sessionId": session_id, "prompt": [{ "type": "text", "text": "hello" }] }
        });
        writeln!(stdin, "{prompt_request}").expect("session/prompt");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":3"));

        // The thread behind `reader` keeps draining stdout, so a shutdown-time write cannot block
        // the child; `reader` stays alive to the end of the test for that reason. Disconnect by
        // closing stdin. Crucially: NO `child.kill()` -- the process must exit itself.
        drop(stdin);

        let exited = wait_for_exit(&mut child, Duration::from_secs(10)).is_some();
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
        }
        drop(reader);
        assert!(
            exited,
            "meka acp did not exit within 10s of stdin EOF (orphaned, lock still held).\nSTDERR:\n{}",
            stderr_handle.join().unwrap_or_default(),
        );
        session_id
    };

    // Run 2: a fresh process must be able to lock + load the same session.
    let mut child = install
        .meka(&["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn meka acp #2");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let stderr_pipe = child.stderr.take().expect("stderr");
    let stderr_handle = std::thread::spawn(move || {
        let mut buffer = String::new();
        let mut stderr_reader = BufReader::new(stderr_pipe);
        while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
        buffer
    });
    let mut reader = support::TimedLines::spawn(stdout);

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
    )
    .expect("initialize");
    let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

    let load_request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session/load",
        "params": { "sessionId": session_id, "cwd": config_dir, "mcpServers": [] }
    });
    writeln!(stdin, "{load_request}").expect("session/load");
    let load_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":4"));

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    let response_line = load_lines
        .iter()
        .find(|line| line.contains("\"id\":4"))
        .unwrap_or_else(|| {
            panic!(
                "no session/load response; run 1 may not have released the lock.\nSTDERR:\n{}",
                stderr_handle.join().unwrap_or_default(),
            )
        });
    let response: serde_json::Value =
        serde_json::from_str(response_line).expect("parse session/load response");
    assert!(
        response.get("error").is_none(),
        "session/load must succeed after run 1 exited; got error (lock not released?): {response}",
    );
}

/// a `session/list` with a `cwd` filter must only return sessions whose persisted cwd matches.
#[test]
fn acp_session_list_filters_by_cwd() {
    let install = Install::new();

    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    install.write_config(config_toml);

    // Two distinct cwds that both physically exist (ACP server only stores the path; existence
    // doesn't matter for the filter, but tools later resolved against it would fail if absent).
    let cwd_a = install.root().join("proj-a");
    let cwd_b = install.root().join("proj-b");
    std::fs::create_dir_all(&cwd_a).expect("mkdir cwd_a");
    std::fs::create_dir_all(&cwd_b).expect("mkdir cwd_b");

    let script = serde_json::json!([
        [
            { "type": "text", "text": "ack" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    install.write_script(&script);

    // Helper: launch one `meka acp`, send initialize + session/new (with the given cwd) +
    // session/prompt, return the sessionId.
    let create_one = |session_cwd: &std::path::Path| -> String {
        let mut child = install
            .meka(&["acp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr_pipe = child.stderr.take().expect("stderr");
        let mut reader = support::TimedLines::spawn(stdout);
        let _stderr_handle = std::thread::spawn(move || {
            let mut buffer = String::new();
            let mut stderr_reader = BufReader::new(stderr_pipe);
            while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
            buffer
        });
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
        )
        .expect("init");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

        let new_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": session_cwd, "mcpServers": [] }
        });
        writeln!(stdin, "{new_request}").expect("session/new");
        let new_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":2"));
        let new_line = new_lines
            .iter()
            .find(|line| line.contains("\"id\":2"))
            .expect("session/new response");
        let new_response: serde_json::Value =
            serde_json::from_str(new_line).expect("parse session/new");
        let session_id = new_response["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        // Drive a no-op prompt so the session is persisted with a message (otherwise the title
        // would be empty; not required by the assertion but matches the realistic shape).
        let prompt_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "ping" }]
            }
        });
        writeln!(stdin, "{prompt_request}").expect("prompt");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":3"));

        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        session_id
    };

    let id_a = create_one(&cwd_a);
    let _id_b = create_one(&cwd_b);

    // Second invocation issues session/list filtered to cwd_a.
    let mut child = install
        .meka(&["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn list child");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let stderr_pipe = child.stderr.take().expect("stderr");
    let mut reader = support::TimedLines::spawn(stdout);
    let _stderr_handle = std::thread::spawn(move || {
        let mut buffer = String::new();
        let mut stderr_reader = BufReader::new(stderr_pipe);
        while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
        buffer
    });

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
    )
    .expect("init");
    let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

    let list_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "session/list",
        "params": { "cwd": cwd_a }
    });
    writeln!(stdin, "{list_req}").expect("session/list");
    let list_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":5"));

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    let list_line = list_lines
        .iter()
        .find(|line| line.contains("\"id\":5"))
        .expect("session/list response");
    let list_response: serde_json::Value =
        serde_json::from_str(list_line).expect("parse session/list");
    let sessions = list_response["result"]["sessions"]
        .as_array()
        .expect("sessions array");
    assert_eq!(
        sessions.len(),
        1,
        "expected exactly one session matching cwd_a; got: {list_response}",
    );
    assert_eq!(sessions[0]["sessionId"], id_a);
}

/// `session/resume` adopts an existing session id without replaying. The handler should not emit
/// any `session/update` notifications, but should leave the slot populated so subsequent prompts
/// can proceed (smoke test: a follow-up prompt succeeds).
#[test]
fn acp_session_resume_adopts_without_replay() {
    let install = Install::new();
    let config_dir = install.config_dir();

    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    install.write_config(config_toml);

    // The script must serve two prompts: one for the first run, one for the follow-up after resume.
    let script = serde_json::json!([
        [
            { "type": "text", "text": "first response" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "follow up" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    install.write_script(&script);

    // First run: create a session, run one prompt, capture the id.
    let session_id = {
        let mut child = install
            .meka(&["acp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn first");
        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr_pipe = child.stderr.take().expect("stderr");
        let mut reader = support::TimedLines::spawn(stdout);
        let _stderr_handle = std::thread::spawn(move || {
            let mut buffer = String::new();
            let mut stderr_reader = BufReader::new(stderr_pipe);
            while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
            buffer
        });
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
        )
        .expect("init");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

        let new_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": config_dir, "mcpServers": [] }
        });
        writeln!(stdin, "{new_request}").expect("session/new");
        let new_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":2"));
        let session_id = serde_json::from_str::<serde_json::Value>(
            new_lines
                .iter()
                .find(|line| line.contains("\"id\":2"))
                .expect("session/new response"),
        )
        .expect("parse")["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        let prompt_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "first" }]
            }
        });
        writeln!(stdin, "{prompt_request}").expect("first prompt");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":3"));

        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        session_id
    };

    // Second run: resume + a follow-up prompt.
    let mut child = install
        .meka(&["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn resume");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let stderr_pipe = child.stderr.take().expect("stderr");
    let mut reader = support::TimedLines::spawn(stdout);
    let stderr_handle = std::thread::spawn(move || {
        let mut buffer = String::new();
        let mut stderr_reader = BufReader::new(stderr_pipe);
        while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
        buffer
    });

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
    )
    .expect("init");
    let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

    let resume_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "session/resume",
        "params": {
            "sessionId": session_id,
            "cwd": config_dir,
            "mcpServers": []
        }
    });
    writeln!(stdin, "{resume_req}").expect("session/resume");
    let resume_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":6"));

    // The `available_commands_update` push is allowed (and expected) on resume. What must NOT
    // appear is a replay update: `user_message_chunk`, `agent_message_chunk`, `tool_call`, or
    // `tool_call_update`.
    let mut saw_replay_update = false;
    let mut resume_response: Option<serde_json::Value> = None;
    for line in &resume_lines {
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if value["method"] == "session/update" {
            let kind = value["params"]["update"]["sessionUpdate"]
                .as_str()
                .unwrap_or_default();
            if matches!(
                kind,
                "user_message_chunk"
                    | "agent_message_chunk"
                    | "agent_thought_chunk"
                    | "tool_call"
                    | "tool_call_update"
            ) {
                saw_replay_update = true;
            }
        }
        if value["id"] == 6 {
            resume_response = Some(value);
        }
    }
    assert!(
        !saw_replay_update,
        "session/resume must NOT emit replay updates; stream:\n{}",
        resume_lines.join(""),
    );
    let resume_response = resume_response.unwrap_or_else(|| {
        panic!(
            "no ResumeSessionResponse; stream:\n{}",
            resume_lines.join(""),
        )
    });
    assert!(
        resume_response["result"].is_object(),
        "resume must succeed: {resume_response}",
    );

    // Follow-up prompt confirms the slot is active.
    let prompt_request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "follow up" }]
        }
    });
    writeln!(stdin, "{prompt_request}").expect("follow-up prompt");
    let prompt_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":7"));

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    let prompt_response: serde_json::Value = serde_json::from_str(
        prompt_lines
            .iter()
            .find(|line| line.contains("\"id\":7"))
            .unwrap_or_else(|| {
                panic!(
                    "no follow-up prompt response; STDERR:\n{}",
                    stderr_handle.join().unwrap_or_default(),
                )
            }),
    )
    .expect("parse follow-up");
    assert_eq!(prompt_response["result"]["stopReason"], "end_turn");
}

/// `session/close` clears the active slot so a subsequent `session/new` succeeds within the same
/// process.
#[test]
fn acp_session_close_clears_slot_for_subsequent_new() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    let first_id = harness.new_session();

    // Second session/new without close: must succeed (multi-session ACP allows N concurrent
    // sessions per process).
    let second_id = harness.new_session();
    assert_ne!(
        second_id, first_id,
        "second session/new must mint a fresh sessionId",
    );

    // Close the first session.
    let close_response = harness.close_session(&first_id);
    assert!(
        close_response["result"].is_object(),
        "expected ok result for session/close: {close_response}",
    );

    // Closing is idempotent in the protocol: a second close is answered as the first was.
    let reclose = harness.close_session(&first_id);
    assert_eq!(
        reclose["result"],
        serde_json::json!({}),
        "re-closing a closed session answers the same empty result: {reclose}",
    );
}

/// a skill installed under `$MEKA_CONFIG_DIR/skills/` shows up in the `available_commands_update`
/// push that follows `session/new`, AND the `NewSessionResponse` carries the configured mode
/// picker.
#[test]
fn acp_session_new_advertises_skills_and_modes() {
    // Provider stub + a non-default enabled set so we can assert exactly which modes get
    // advertised.
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            let skill_dir = config_dir.join("skills").join("demo-skill");
            std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                "---\ndescription: a demo skill\n---\ndo stuff\n",
            )
            .expect("write SKILL.md");
            // Empty script; we never run a turn.
            serde_json::json!([])
        })
        .build();

    // The palette follows the response: a client registers the session only once the response
    // names its id, and drops a notification for an id it does not know yet. Send the request
    // manually, then walk the stream for the response and the `available_commands_update` after it.
    let cwd = harness.config_dir();
    let id = harness.send_request(
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
    );
    let needle = format!("\"id\":{id}");
    let mut saw_skill_before_response = false;
    let mut saw_skill = false;
    let mut new_response: Option<serde_json::Value> = None;
    let mut transcript = String::new();
    let deadline = Instant::now() + harness.window;
    while Instant::now() < deadline {
        let mut line = String::new();
        match harness.reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        transcript.push_str(&line);
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if value["method"] == "session/update" {
            let update = &value["params"]["update"];
            if update["sessionUpdate"] == "available_commands_update"
                && let Some(cmds) = update["availableCommands"].as_array()
                && cmds.iter().any(|c| c["name"] == "demo-skill")
            {
                if new_response.is_none() {
                    saw_skill_before_response = true;
                }
                saw_skill = true;
            }
        }
        if line.contains(&needle) && response_matches(&line, &needle) {
            new_response = Some(value);
        }
        if saw_skill && new_response.is_some() {
            break;
        }
    }
    assert!(
        saw_skill && !saw_skill_before_response,
        "expected available_commands_update with demo-skill after the response; \
         transcript:\n{transcript}",
    );
    let response = new_response.unwrap_or_else(|| {
        panic!("no session/new response; transcript:\n{transcript}");
    });
    let modes = &response["result"]["modes"];
    let ids: Vec<String> = modes["availableModes"]
        .as_array()
        .expect("availableModes")
        .iter()
        .map(|m| m["id"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(ids, vec!["read", "unrestricted"]);
    assert_eq!(modes["currentModeId"], "read");
}

/// a `session/prompt` whose text is `/<skill-name>` resolves to the rendered skill body before
/// being handed to the agent. Asserts the prompt completes successfully (the alternative, the
/// helper returning an error from an unknown skill, would surface as a JSON-RPC error response
/// instead of `stopReason=end_turn`).
#[test]
fn acp_session_prompt_invokes_skill_by_slash_name() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            let skill_dir = config_dir.join("skills").join("hello");
            std::fs::create_dir_all(&skill_dir).expect("mkdir");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                "---\ndescription: say hi\n---\nrespond with a greeting\n",
            )
            .expect("write SKILL.md");
            serde_json::json!([[
                { "type": "text", "text": "hello from agent" },
                { "type": "message_end", "stop_reason": "end_turn" }
            ]])
        })
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "/hello but be brief");
    let response = harness.await_response(id);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "skill invocation should run a normal turn: {response}",
    );
}

/// `[skills] enabled = false` keeps skills from the model alone: the editor's palette still lists
/// an installed skill, and `/<name>` still invokes it.
#[test]
fn the_palette_lists_and_invokes_a_skill_with_skills_off() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[skills]
enabled = false
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            let skill_dir = config_dir.join("skills").join("hello");
            std::fs::create_dir_all(&skill_dir).expect("mkdir");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                "---\ndescription: say hi\n---\nrespond with SKILL_BODY_WORDS\n",
            )
            .expect("write SKILL.md");
            serde_json::json!([[
                { "type": "text", "text": "hello from agent" },
                { "type": "message_end", "stop_reason": "end_turn" }
            ]])
        })
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "/hello but be brief");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert!(
        updates.iter().any(|update| {
            update["params"]["update"]["sessionUpdate"] == "available_commands_update"
                && update["params"]["update"]["availableCommands"]
                    .as_array()
                    .is_some_and(|commands| commands.iter().any(|c| c["name"] == "hello"))
        }),
        "the palette lists the skill: {updates:?}"
    );
    let invoked: i64 = rusqlite::Connection::open(harness.database())
        .expect("open the store")
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1 AND content LIKE \
             '%SKILL_BODY_WORDS%'",
            [&session_id],
            |row| row.get(0),
        )
        .expect("count");
    assert!(invoked > 0, "`/hello` ran the skill's body");
}

/// An editor's prompt keeps the files attached among its words in place: the model reads each
/// where it sat, and a reload says the words with each file as the link it was sent as. One that
/// invokes a skill is the invocation of all of it, the request read ahead of the skill's body, and
/// a reload says the command and the words, each file as its mention, never the body or a file's
/// contents.
#[test]
fn an_editor_prompt_keeps_its_files_in_place_and_an_invocation_takes_them() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    let reply = serde_json::json!([
        { "type": "text", "text": "ok" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]);
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(move |config_dir| {
            let skill_dir = config_dir.join("skills").join("hello");
            std::fs::create_dir_all(&skill_dir).expect("mkdir");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                "---\ndescription: say hi\n---\nrespond with a greeting\n",
            )
            .expect("write SKILL.md");
            serde_json::json!([reply.clone(), reply])
        })
        .build();
    let session_id = harness.new_session();
    let attached = serde_json::json!({
        "type": "resource",
        "resource": { "uri": "file:///proj/src/a.rs", "text": "fn a() {}" }
    });
    for opening in ["compare ", "/hello compare "] {
        let id = harness.send_request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session_id,
                "prompt": [
                    { "type": "text", "text": opening },
                    attached,
                    { "type": "text", "text": " with the old one" }
                ],
            }),
        );
        let (_updates, response) = harness.collect_updates(&session_id, id);
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    }

    let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
    let openings: Vec<Vec<serde_json::Value>> = connection
        .prepare(
            "SELECT content FROM messages WHERE session_id = ?1 AND kind = 'user_blocks' \
             ORDER BY id",
        )
        .expect("prepare")
        .query_map([&session_id], |row| row.get::<_, String>(0))
        .expect("query")
        .map(|content| serde_json::from_str(&content.expect("row")).expect("json"))
        .collect();
    drop(connection);
    let kinds = |blocks: &[serde_json::Value]| -> Vec<String> {
        blocks
            .iter()
            .filter_map(|block| block["type"].as_str().map(str::to_string))
            .collect()
    };
    assert_eq!(kinds(&openings[0]), [
        "turn_context",
        "text",
        "resource",
        "text"
    ]);
    assert_eq!(openings[0][2]["name"], "a.rs");
    assert!(
        openings[0][2]["text"]
            .as_str()
            .is_some_and(|text| text.contains("fn a() {}")),
        "the model reads the file: {:?}",
        openings[0]
    );
    assert_eq!(kinds(&openings[1]), ["turn_context", "invocation"]);
    let invocation = &openings[1][1];
    assert_eq!(invocation["name"], "hello");
    assert_eq!(invocation["directive"], "compare @a.rs with the old one");
    let read = invocation["text"].as_str().unwrap_or_default();
    let request = read.find("with the old one").expect("the request");
    assert!(
        read.find("fn a() {}").expect("the file") < request,
        "{read}"
    );
    assert!(
        request < read.find("respond with a greeting").expect("the body"),
        "{read}"
    );

    harness.close_session(&session_id);
    let cwd = harness.work_dir();
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(response["result"].is_object(), "{response}");
    let said: Vec<serde_json::Value> = updates
        .iter()
        .map(|update| &update["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "user_message_chunk")
        .map(|update| update["content"].clone())
        .collect();
    assert_eq!(
        said,
        [
            serde_json::json!({ "type": "text", "text": "compare " }),
            serde_json::json!({
                "type": "resource_link",
                "name": "a.rs",
                "uri": "file:///proj/src/a.rs"
            }),
            serde_json::json!({ "type": "text", "text": " with the old one" }),
            serde_json::json!({
                "type": "text",
                "text": "/hello compare @a.rs with the old one"
            }),
        ],
        "updates:\n{updates:#?}"
    );
}

/// A `session/prompt` whose first text token *looks* like a skill invocation but doesn't match an
/// installed skill must pass through to the model rather than erroring. A rejection would break
/// paste UX: pasted text like `/usr local lib` or the start of a sentence like `/etc and so on`
/// would be parsed as `name="usr"` / `name="etc"`, validated as a syntactically-OK skill name,
/// then rejected with `InvalidParams "unknown skill"`. The model can respond with "I don't know
/// that command" if the user genuinely meant `/skill-name`.
#[test]
fn acp_session_prompt_passes_through_unknown_skill_name() {
    let script = serde_json::json!([[
        { "type": "text", "text": "ok" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "/unknown-skill but otherwise valid text");
    let response = harness.await_response(id);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "unknown skill name must pass through to the model, not error: {response}",
    );
}

/// A `/<skill>` invocation that resolves to an installed skill but whose body file becomes
/// unreadable between scan and invocation must surface as JSON-RPC `InternalError` (-32603), not
/// `InvalidParams` (-32602). The client's request was syntactically valid and named a real
/// skill; the failure is a server-side disk problem.
///
/// We trigger this by chmod-ing SKILL.md to 0 after the skills cache has registered it. The cache's
/// disk-snapshot key is the file's mtime (see `disk_snapshot` in `src/skills.rs`), which `chmod`
/// doesn't touch, so the cache happily serves the stale entry while `load_skill_body` fails with
/// EACCES.
#[cfg(unix)]
#[test]
fn acp_session_prompt_skill_body_unreadable_is_internal_error() {
    use std::os::unix::fs::PermissionsExt;

    let mut harness = AcpTestHarness::builder()
        .config(ACP_INVALID_PARAMS_CONFIG)
        .pre_spawn(|config_dir| {
            let skill_dir = config_dir.join("skills").join("doomed");
            std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
            std::fs::write(
                skill_dir.join("SKILL.md"),
                "---\ndescription: will become unreadable\n---\nbody\n",
            )
            .expect("write SKILL.md");
            serde_json::json!([])
        })
        .build();
    let session_id = harness.new_session();
    let skill_md = harness
        .config_dir()
        .join("skills")
        .join("doomed")
        .join("SKILL.md");
    // chmod 0 after the in-process cache has already scanned the file during `session/new`. Since
    // mtime is unchanged, the cache's snapshot-equality check serves the stale skill list and
    // load_skill_body hits EACCES.
    std::fs::set_permissions(&skill_md, std::fs::Permissions::from_mode(0o000))
        .expect("chmod 0 SKILL.md");

    let id = harness.prompt(&session_id, "/doomed");
    let response = harness.await_response(id);

    // Restore permissions before assertions so a panic doesn't break tempdir cleanup.
    let _ = std::fs::set_permissions(&skill_md, std::fs::Permissions::from_mode(0o644));

    let error = response["error"]
        .as_object()
        .unwrap_or_else(|| panic!("expected JSON-RPC error: {response}"));
    assert_eq!(
        error["code"].as_i64(),
        Some(-32603),
        "skill body load failure must map to InternalError (-32603), not InvalidParams; got: {response}",
    );
    let data = error["data"]
        .as_str()
        .unwrap_or_else(|| panic!("expected error.data to carry the detail string: {response}"));
    assert!(
        data.contains("failed to load skill 'doomed'"),
        "error.data should mention the doomed skill name and load failure; got: {data}",
    );
}

/// `session/set_mode` flips the active permission level and emits `current_mode_update`. A request
/// for a mode outside the enabled set returns a JSON-RPC error.
#[test]
fn acp_session_set_mode_flips_permission_and_emits_update() {
    const CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
enabled = ["read", "workspace"]
"#;
    let mut harness = AcpTestHarness::spawn(CONFIG, None);

    // Confirm advertised modes match the enabled set.
    let new_response = harness.request(
        "session/new",
        serde_json::json!({
            "cwd": harness.config_dir(),
            "mcpServers": []
        }),
    );
    let ids: Vec<String> = new_response["result"]["modes"]["availableModes"]
        .as_array()
        .expect("availableModes")
        .iter()
        .map(|m| m["id"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(ids, vec!["read", "workspace"]);
    let session_id = new_response["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();

    // Valid set_mode: read → workspace. The `current_mode_update` notification arrives via the same
    // session/update channel, which `request` discards; collect it via a small ad-hoc loop instead
    // by issuing the request and watching for the notification before the response.
    let set_id = harness.send_request(
        "session/set_mode",
        serde_json::json!({ "sessionId": session_id, "modeId": "workspace" }),
    );
    let (updates, set_response) = harness.collect_updates(&session_id, set_id);
    assert!(
        updates.iter().any(|u| {
            u["params"]["update"]["sessionUpdate"] == "current_mode_update"
                && u["params"]["update"]["currentModeId"] == "workspace"
        }),
        "expected current_mode_update with currentModeId=workspace; updates: {updates:?}",
    );
    assert!(
        set_response["result"].is_object(),
        "set_mode must succeed: {set_response}",
    );

    // Invalid set_mode: unrestricted is not in the enabled set.
    let bad_response = harness.set_mode(&session_id, "unrestricted");
    assert!(
        bad_response["error"].is_object(),
        "set_mode for a disabled mode must error: {bad_response}",
    );
}

/// With `[acp].client_filesystem` on, when the client advertises `fs.read_text_file` and takes
/// writes, a `file_read` tool call delegates to `fs/read_text_file` rather than touching the disk.
/// The mock provider scripts the tool use; the test harness intercepts the outgoing fs request and
/// answers with canned content.
#[test]
fn acp_fs_read_text_file_is_delegated_when_capability_offered() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[acp]
client_filesystem = true
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .capabilities(serde_json::json!({
            "fs": { "readTextFile": true, "writeTextFile": true },
            "terminal": false
        }))
        .pre_spawn(|config_dir| {
            // Real on-disk file with one content; the delegate returns *different* content, so the
            // assertion proves the delegate path was used.
            let target = fixture_beside(config_dir, "delegated.txt");
            std::fs::write(&target, "ON DISK\n").expect("write target");
            serde_json::json!([
                [
                    { "type": "text", "text": "reading..." },
                    { "type": "tool_use_start", "id": "call_read", "name": "file_read" },
                    { "type": "tool_use_end", "input": { "path": target.to_str().unwrap() } },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let target = harness.work_dir().join("delegated.txt");
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "read it");

    let mut saw_fs_read_request = false;
    let _ = harness.await_response_with_dispatch(id, |value| {
        if value["method"] == "fs/read_text_file" {
            saw_fs_read_request = true;
            Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": value["id"].clone(),
                "result": { "content": "FROM EDITOR BUFFER\n" }
            }))
        } else {
            None
        }
    });

    assert!(
        saw_fs_read_request,
        "expected a fs/read_text_file request from Meka",
    );

    // The on-disk file is untouched (we only wrote `ON DISK` once before the test). The delegate
    // returned different content, proving the tool used the delegate result rather than reading the
    // disk.
    assert_eq!(std::fs::read_to_string(&target).expect("read"), "ON DISK\n");
}

/// With `[acp].client_filesystem` on, when the client advertises `fs.write_text_file`, a
/// `file_write` tool call delegates to `fs/write_text_file` and does NOT touch the local disk. The
/// test harness intercepts the request, replies ok, and asserts no local file was created.
#[test]
fn acp_fs_write_text_file_is_delegated_when_capability_offered() {
    let content_to_write = "hello from delegated write";
    // `unrestricted` so the agent's permission gate doesn't refuse `file_write` before we even
    // reach the delegation seam.
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "unrestricted"
enabled = ["read", "unrestricted"]

[acp]
client_filesystem = true
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .capabilities(serde_json::json!({
            "fs": { "readTextFile": true, "writeTextFile": true },
            "terminal": false
        }))
        .pre_spawn(move |config_dir| {
            let target = config_dir.join("delegated-write.txt");
            serde_json::json!([
                [
                    { "type": "text", "text": "writing..." },
                    { "type": "tool_use_start", "id": "call_write", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": target.to_str().unwrap(), "content": content_to_write }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    // `file_write` canonicalizes the parent directory before handing the path to the delegate, so
    // the expected path matches `/private/var/...` on macOS rather than the `/var/...` tempdir
    // returns from `config_dir()`. Stripped of the `\\?\` prefix the way Meka strips it, because
    // this is compared against a path Meka reports rather than one the test constructs.
    // `canonicalize` alone yields the verbatim spelling, which is the one Meka never emits, so the
    // mismatch is Windows-only.
    let target_dir = canonical_spelling(&harness.config_dir());
    let target = target_dir.join("delegated-write.txt");
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "write it");

    let mut saw_fs_write = false;
    let mut delegated_path: Option<String> = None;
    let mut delegated_content: Option<String> = None;
    let _ = harness.await_response_with_dispatch(id, |value| match value["method"].as_str() {
        Some("fs/read_text_file") => {
            // Pre-read for diff metadata: return file-not-found shaped error so file_write falls
            // back to None old_text.
            Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": value["id"].clone(),
                "error": { "code": -32603, "message": "file not open" }
            }))
        }
        Some("fs/write_text_file") => {
            saw_fs_write = true;
            delegated_path = value["params"]["path"].as_str().map(String::from);
            delegated_content = value["params"]["content"].as_str().map(String::from);
            Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": value["id"].clone(),
                "result": {}
            }))
        }
        _ => None,
    });

    assert!(saw_fs_write, "expected a fs/write_text_file request");
    assert_eq!(
        delegated_path.as_deref(),
        Some(target.to_str().unwrap()),
        "delegate received wrong path"
    );
    assert_eq!(
        delegated_content.as_deref(),
        Some(content_to_write),
        "delegate received wrong content"
    );
    // No local file on disk; the delegate handled the write.
    assert!(
        !target.exists(),
        "Meka wrote a local file despite delegating: {}",
        target.display(),
    );
}

/// when the client does NOT advertise `fs.write_text_file`, `file_write` falls back to a local disk
/// write. No `fs/write_text_file` request should appear.
#[test]
fn acp_write_file_falls_back_to_local_when_no_capability() {
    let content_to_write = "wrote locally";
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "unrestricted"
enabled = ["read", "unrestricted"]
"#;
    // No capabilities advertised; the harness default is `{}`.
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(move |config_dir| {
            let target = config_dir.join("local-write.txt");
            serde_json::json!([
                [
                    { "type": "text", "text": "writing..." },
                    { "type": "tool_use_start", "id": "call_write", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": target.to_str().unwrap(), "content": content_to_write }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let target = harness.config_dir().join("local-write.txt");
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "write it");

    let mut saw_fs_write = false;
    let _ = harness.await_response_with_dispatch(id, |value| {
        if value["method"] == "fs/write_text_file" {
            saw_fs_write = true;
        }
        None
    });

    assert!(
        !saw_fs_write,
        "fs/write_text_file must NOT be issued without capability"
    );
    let written = std::fs::read_to_string(&target).expect("local write should have happened");
    assert_eq!(written, content_to_write);
}

/// The capabilities Zed advertises, in the shape that matters here: `terminal` says it implements
/// `terminal/*` requests, and the separate `_meta.terminal_output` key says it renders agent-owned
/// terminals from Meka's `_meta` frames. Only the latter gates the terminal rendering.
fn zed_shaped_capabilities() -> serde_json::Value {
    serde_json::json!({
        "terminal": true,
        "_meta": { "terminal_output": true },
    })
}

/// `shell_execute` always runs in Meka's own (sandboxed) child process, never in the client's
/// terminal, whatever the permission level and whatever the client advertises. `unrestricted` is
/// the level where delegating would be tempting, and `read` is the level where it would be a
/// sandbox bypass. Guards both by asserting no `terminal/*` traffic and that the output is the
/// local shell's, not the client's.
#[test]
fn acp_execute_command_never_leaves_meka() {
    for level in ["unrestricted", "read"] {
        let config_toml = format!(
            r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "{level}"
enabled = ["read", "unrestricted"]
"#
        );
        let script = serde_json::json!([
            [
                { "type": "text", "text": "running..." },
                { "type": "tool_use_start", "id": "call_exec", "name": "shell_execute" },
                { "type": "tool_use_end", "input": { "command": "echo ran-inside-meka" } },
                { "type": "message_end", "stop_reason": "tool_use" }
            ],
            [
                { "type": "text", "text": "done" },
                { "type": "message_end", "stop_reason": "end_turn" }
            ]
        ]);
        let mut harness = AcpTestHarness::spawn_with_capabilities(
            &config_toml,
            Some(script),
            zed_shaped_capabilities(),
        );
        let session_id = harness.new_session();
        let id = harness.prompt(&session_id, "run it");

        let mut terminal_methods: Vec<String> = Vec::new();
        let (updates, _response) =
            harness.collect_updates_with_dispatch(&session_id, id, |value| {
                if let Some(method) = value["method"].as_str()
                    && method.starts_with("terminal/")
                {
                    terminal_methods.push(method.to_string());
                }
                // Approve anything the agent asks about, so the tool actually runs.
                if value["method"] == "session/request_permission" {
                    return Some(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": value["id"].clone(),
                        "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } }
                    }));
                }
                None
            });

        assert!(
            terminal_methods.is_empty(),
            "{level} level must run shell_execute inside Meka; saw {terminal_methods:?}",
        );
        // Either terminal status will do. Whether the command *succeeds* is a property of the
        // host's sandbox, not of this test: on a runner where the platform sandbox rejects the
        // profile, a run at `read` legitimately reports `failed`. What must hold everywhere
        // is that the call reached a terminal state without leaving Meka.
        let status = updates
            .iter()
            .map(|u| &u["params"]["update"])
            .filter(|u| u["sessionUpdate"] == "tool_call_update")
            .filter_map(|u| u["status"].as_str())
            .next_back()
            .unwrap_or_else(|| {
                panic!("{level}: no tool_call_update carried a status: {updates:#?}")
            });
        assert!(
            status == "completed" || status == "failed",
            "{level}: unexpected terminal status {status:?}",
        );

        // When it did run, the output must be Meka's own shell rather than a delegated one.
        if status == "completed" {
            let streamed: String = updates
                .iter()
                .filter_map(|u| {
                    u["params"]["update"]["_meta"]["terminal_output"]["data"]
                        .as_str()
                        .map(str::to_string)
                })
                .collect();
            assert!(
                streamed.contains("ran-inside-meka"),
                "{level}: expected the local shell's output; got {streamed:?}",
            );
        }
    }
}

/// `unrestricted`, so `shell_execute` is not subject to the sandbox's availability on the test
/// host.
const ACP_UNRESTRICTED_CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "unrestricted"
enabled = ["read", "unrestricted"]
"#;

/// A command's output reaches the client while it is still running, not only when it exits. The
/// scripted command prints, sleeps past the throttle interval, then prints again, so a correct
/// implementation emits at least one `tool_call_update` carrying `first` but not yet `second`.
/// Without live output, the only update for a tool call would be the one at completion, and a
/// long build would show a bare spinner for its whole duration.
#[test]
fn acp_execute_command_streams_output_while_running() {
    let script = serde_json::json!([
        [
            { "type": "text", "text": "running..." },
            { "type": "tool_use_start", "id": "call_exec", "name": "shell_execute" },
            {
                "type": "tool_use_end",
                "input": { "command": "echo first; sleep 0.5; echo second" }
            },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_UNRESTRICTED_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "run it");
    let (updates, response) = harness.collect_updates_with_dispatch(&session_id, id, |_value| None);

    assert_eq!(response["result"]["stopReason"], "end_turn");

    let exec_updates: Vec<&serde_json::Value> = updates
        .iter()
        .map(|u| &u["params"]["update"])
        .filter(|u| u["sessionUpdate"] == "tool_call_update" && u["toolCallId"] == "call_exec")
        .collect();

    let partial = exec_updates.iter().find(|u| {
        let rendered = u["content"].to_string();
        rendered.contains("first") && !rendered.contains("second")
    });
    assert!(
        partial.is_some(),
        "expected an in-progress update carrying only the first line; got: {exec_updates:#?}",
    );
    assert!(
        partial.expect("checked above")["status"].is_null(),
        "a live-output update must not claim the call finished",
    );

    let completed = exec_updates
        .iter()
        .find(|u| u["status"] == "completed")
        .unwrap_or_else(|| panic!("expected a completed update; got: {exec_updates:#?}"));
    let rendered = completed["content"].to_string();
    assert!(
        rendered.contains("first") && rendered.contains("second"),
        "the final update must carry the whole output; got {rendered}",
    );
}

/// A terminal-capable client gets the agent-owned terminal channel: the call announces a terminal
/// so the client can register it, each update carries only the *new* bytes (the client owns the
/// scrollback, so re-sending would duplicate), and the call ends with a real exit status.
///
/// This is what makes output visible in Zed. A `kind: execute` tool call whose content is a text
/// block renders with no expansion affordance at all, so the output is sent but never shown.
#[test]
fn acp_terminal_capable_client_gets_an_agent_owned_terminal() {
    // Two lines, so the title assertion below can tell a verbatim command from a collapsed one.
    let command = "echo alpha; sleep 0.4\necho beta; exit 7";
    let script = serde_json::json!([
        [
            { "type": "text", "text": "running..." },
            { "type": "tool_use_start", "id": "call_exec", "name": "shell_execute" },
            { "type": "tool_use_end", "input": { "command": command } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        ACP_UNRESTRICTED_CONFIG,
        Some(script),
        zed_shaped_capabilities(),
    );
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "run it");
    let (updates, _response) =
        harness.collect_updates_with_dispatch(&session_id, id, |_value| None);

    let for_call = |kind: &str| -> Vec<serde_json::Value> {
        updates
            .iter()
            .map(|u| &u["params"]["update"])
            .filter(|u| u["toolCallId"] == "call_exec")
            .filter(|u| !u["_meta"][kind].is_null())
            .cloned()
            .collect()
    };

    // The terminal has to be announced before anything references it; without a matching create,
    // clients park the output against an id they were never told about and show an empty terminal.
    let announced = for_call("terminal_info");
    assert_eq!(
        announced.len(),
        1,
        "expected exactly one terminal_info; got {announced:#?}",
    );
    assert_eq!(announced[0]["sessionUpdate"], "tool_call");
    assert_eq!(announced[0]["content"][0]["type"], "terminal");
    assert_eq!(announced[0]["content"][0]["terminalId"], "call_exec");
    // Zed renders an execute call's title as the command: it is what the terminal card shows and
    // what its copy button copies, and `rawInput` is not shown for the kind. So the title is the
    // command verbatim, with no tool name in front of it and its line break kept.
    assert_eq!(
        announced[0]["title"], command,
        "the title of an execute call is the command itself",
    );

    // Output is appended, so no chunk may repeat what an earlier one already delivered.
    let output_frames = for_call("terminal_output");
    let chunks: Vec<&str> = output_frames
        .iter()
        .filter_map(|u| u["_meta"]["terminal_output"]["data"].as_str())
        .collect();
    assert!(
        chunks.len() >= 2,
        "expected the output to arrive in pieces while the command ran; got {chunks:?}",
    );
    assert_eq!(
        // The shell is PowerShell on Windows and `sh` elsewhere, and the two disagree about line
        // endings. What is being asserted is that the appended chunks reassemble to the command's
        // output exactly once, which is independent of that.
        chunks.concat().replace("\r\n", "\n"),
        "alpha\nbeta\n",
        "appended chunks must reassemble to the command's output exactly once",
    );
    assert!(
        chunks.iter().all(|chunk| !chunk.is_empty()),
        "an empty append is a wasted notification; got {chunks:?}",
    );

    // The real exit code, not a synthesized 1: a terminal shows the status, and 7 is only
    // available because the shell tool reports it structurally.
    let exits = for_call("terminal_exit");
    assert_eq!(exits.len(), 1, "expected exactly one terminal_exit");
    assert_eq!(exits[0]["_meta"]["terminal_exit"]["exit_code"], 7);
    assert_eq!(exits[0]["status"], "failed");
    assert_eq!(
        exits[0]["content"][0]["type"], "terminal",
        "the completed call must keep the terminal, not swap in a flattened copy",
    );
}

/// `terminal: true` alone must not trigger terminal rendering. That capability means "I implement
/// `terminal/*` requests", which is about running commands *in the client*; a client can offer it
/// and have no idea what Meka's `_meta` terminal frames mean. Sending a terminal content block to
/// such a client resolves to nothing and displays no output at all, which is the exact failure the
/// terminal path exists to fix. Only `_meta.terminal_output` licenses it.
#[test]
fn acp_terminal_capability_alone_does_not_enable_terminal_rendering() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_exec", "name": "shell_execute" },
            { "type": "tool_use_end", "input": { "command": "echo capability-check" } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        ACP_UNRESTRICTED_CONFIG,
        Some(script),
        // `terminal/*` implemented, agent-owned terminal frames not understood.
        serde_json::json!({ "terminal": true }),
    );
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "run it");
    let (updates, _response) =
        harness.collect_updates_with_dispatch(&session_id, id, |_value| None);

    let call_updates: Vec<&serde_json::Value> = updates
        .iter()
        .map(|u| &u["params"]["update"])
        .filter(|u| u["toolCallId"] == "call_exec")
        .collect();
    assert!(
        call_updates
            .iter()
            .all(|u| u["content"][0]["type"] != "terminal"),
        "a terminal block here would render as nothing; got {call_updates:#?}",
    );
    assert!(
        call_updates.iter().any(|u| {
            u["content"][0]["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("capability-check"))
        }),
        "expected the console text fallback; got {call_updates:#?}",
    );
}

/// A client that never advertised `terminal` keeps the text rendering, because a terminal block it
/// cannot resolve renders as nothing at all.
#[test]
fn acp_client_without_terminal_capability_gets_console_text() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_exec", "name": "shell_execute" },
            { "type": "tool_use_end", "input": { "command": "echo plain-text-path" } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        ACP_UNRESTRICTED_CONFIG,
        Some(script),
        serde_json::json!({ "terminal": false }),
    );
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "run it");
    let (updates, _response) =
        harness.collect_updates_with_dispatch(&session_id, id, |_value| None);

    let call_updates: Vec<&serde_json::Value> = updates
        .iter()
        .map(|u| &u["params"]["update"])
        .filter(|u| u["toolCallId"] == "call_exec")
        .collect();
    assert!(
        call_updates.iter().all(|u| u["_meta"].is_null()),
        "no terminal _meta may be sent to a client that can't resolve a terminal; got \
         {call_updates:#?}",
    );
    assert!(
        call_updates
            .iter()
            .all(|u| u["content"][0]["type"] != "terminal"),
        "no terminal content block either; got {call_updates:#?}",
    );
    let completed = call_updates
        .iter()
        .find(|u| u["status"] == "completed")
        .unwrap_or_else(|| panic!("expected a completed update; got {call_updates:#?}"));
    assert!(
        completed["content"][0]["content"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("plain-text-path")),
        "expected a console text block carrying the output; got {completed:#?}",
    );
}

/// A command whose output is too large to keep inline is closed, for a client drawing it as text,
/// on the window it was showing, which is how the output ends, and on the code it exited with,
/// which no window holds; `rawOutput` is the result as the log records it: a large output naming
/// its entry. A replay has no window and shows the opening, with the same `rawOutput`.
#[test]
fn a_large_output_drawn_as_text_closes_on_its_window_and_replays_as_recorded() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_exec", "name": "shell_execute" },
            { "type": "tool_use_end", "input": { "command": "cat numbered.txt; exit 3" } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        ACP_UNRESTRICTED_CONFIG,
        Some(script),
        serde_json::json!({ "terminal": false }),
    );
    let cwd = harness.work_dir();
    let lines: String = (1..=2000)
        .map(|line| format!("line {line:05} {}\n", "x".repeat(50)))
        .collect();
    std::fs::write(cwd.join("numbered.txt"), lines).expect("write the file");
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "run it");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let completion = |updates: &[serde_json::Value]| -> serde_json::Value {
        updates
            .iter()
            .map(|value| &value["params"]["update"])
            .find(|update| {
                update["sessionUpdate"] == "tool_call_update"
                    && update["toolCallId"] == "call_exec"
                    && !update["status"].is_null()
            })
            .cloned()
            .unwrap_or_else(|| panic!("the command must complete: {updates:?}"))
    };
    let live = completion(&updates);
    assert_eq!(live["status"], "failed", "{live}");
    let shown = live["content"][0]["content"]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("a text block: {live}"));
    assert!(
        shown.contains("line 02000") && !shown.contains("line 00001"),
        "{shown}"
    );
    assert!(
        shown.trim_end().ends_with("Exit code: 3\n```"),
        "the close says how the command ended: {shown}"
    );
    assert_eq!(live["rawOutput"][0]["type"], "large_output", "{live}");

    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert!(closed["result"].is_object(), "close must succeed: {closed}");
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(
        response["result"].is_object(),
        "load must succeed: {response}"
    );
    let replayed = completion(&updates);
    assert_eq!(replayed["rawOutput"], live["rawOutput"], "{replayed}");
    let opening = replayed["content"][0]["content"]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("a text block: {replayed}"));
    assert!(opening.contains("line 00001"), "{opening}");
}

/// Build a JSON-RPC error response for a request the dispatch closure wants to fail.
fn jsonrpc_error(id: serde_json::Value, message: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32603, "message": message }
    })
}

/// Spec: `session/cancel` MUST resolve the in-flight prompt with `stopReason: "cancelled"`. The
/// mock provider stalls mid-turn via a `Sleep` event so the test can fire the cancel notification
/// while the agent loop is parked inside `provider.stream`. A cancel that waited behind the prompt
/// it stops would make cancellation useless.
#[test]
fn acp_session_cancel_interrupts_running_prompt() {
    let install = Install::new();
    let config_dir = install.config_dir();

    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    install.write_config(config_toml);

    // Round 1: a short "starting" delta so the test knows the turn started, then a 5s sleep that
    // races against cancel. If cancel arrives in time the mock returns early; the agent loop's
    // post-stream cancellation check breaks with Interrupted. If cancel is starved, the sleep
    // finishes, the text "done" + end_turn fires, and the response carries `end_turn`.
    // The assertion below catches that.
    let script = serde_json::json!([
        [
            { "type": "text", "text": "starting..." },
            { "type": "sleep", "ms": 5000 },
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    install.write_script(&script);

    let mut child = install
        .meka(&["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let stderr_pipe = child.stderr.take().expect("stderr");
    let mut reader = support::TimedLines::spawn(stdout);
    let stderr_handle = std::thread::spawn(move || {
        let mut buffer = String::new();
        let mut stderr_reader = BufReader::new(stderr_pipe);
        while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
        buffer
    });

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
    )
    .expect("init");
    let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

    let new_request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": { "cwd": config_dir, "mcpServers": [] }
    });
    writeln!(stdin, "{new_request}").expect("session/new");
    let new_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":2"));
    let session_id = serde_json::from_str::<serde_json::Value>(
        new_lines
            .iter()
            .find(|line| line.contains("\"id\":2"))
            .expect("session/new"),
    )
    .expect("parse")["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();

    let prompt_request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "stall then cancel" }]
        }
    });
    writeln!(stdin, "{prompt_request}").expect("prompt");

    // Wait until we've seen the "starting..." chunk so we know the turn is actually parked inside
    // the mock's sleep; firing cancel any earlier might race the prompt setup.
    let start_deadline = Instant::now() + Duration::from_secs(5);
    let _ = read_until(&mut reader, start_deadline, |line| {
        line.contains("starting...")
    });

    // Fire session/cancel. Were cancel starved, this notification would queue behind the state
    // mutex; the assertion below would see stopReason=end_turn after the 5s sleep finishes.
    let cancel_notif = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id }
    });
    writeln!(stdin, "{cancel_notif}").expect("cancel");

    // Tight deadline: cancel should resolve well before the 5s sleep would have completed
    // naturally. Allow generous slack for CI variance but well short of 5s.
    let response_deadline = Instant::now() + Duration::from_secs(3);
    let lines = read_until(&mut reader, response_deadline, |line| {
        line.contains("\"id\":3")
    });

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    let response_line = lines
        .iter()
        .find(|line| line.contains("\"id\":3"))
        .unwrap_or_else(|| {
            panic!(
                "no PromptResponse before deadline, cancel was likely starved.\nSTDERR:\n{}\nstream:\n{}",
                stderr_handle.join().unwrap_or_default(),
                lines.join(""),
            )
        });
    let response: serde_json::Value =
        serde_json::from_str(response_line).expect("parse PromptResponse");
    assert_eq!(
        response["result"]["stopReason"], "cancelled",
        "session/cancel must resolve the in-flight prompt with canceled; got: {response}",
    );
}

/// A turn interrupted mid-stream persists the partial assistant text so it survives a resume, and
/// the replay says of the cut reply what the live run sent: its words and the thought that had
/// streamed, and not the call the stream had not finished, which an editor only ever gets whole.
/// Round 1 streams a partial answer, opens a thought and a call, then stalls in a `sleep`; the
/// test fires `session/cancel` once the thought has streamed. Round 2 loads the session and asserts
/// the replay carries the partial answer and the thought (and not the post-interrupt text, which
/// never streamed).
#[test]
fn acp_interrupted_turn_persists_partial_assistant_text() {
    let install = Install::new();
    let config_dir = install.config_dir();

    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    install.write_config(config_toml);

    // A partial answer streams, then the turn stalls in a 5s sleep that races cancellation. The
    // text after the sleep must never stream once cancel fires, and so must never be persisted.
    let script = serde_json::json!([
        [
            { "type": "text", "text": "partial answer before interrupt" },
            { "type": "thinking_delta", "text": "UNFINISHED-THOUGHT" },
            { "type": "tool_use_start", "id": "call-open", "name": "file_write" },
            { "type": "sleep", "ms": 5000 },
            { "type": "text", "text": "TEXT-AFTER-INTERRUPT-MUST-NOT-PERSIST" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    install.write_script(&script);

    // Round 1: prompt, wait for the partial to stream, fire cancel, capture sessionId, exit
    // cleanly.
    let session_id = {
        let mut child = install
            .meka(&["acp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn meka acp");
        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr_pipe = child.stderr.take().expect("stderr");
        let mut reader = support::TimedLines::spawn(stdout);
        let stderr_handle = std::thread::spawn(move || {
            let mut buffer = String::new();
            let mut stderr_reader = BufReader::new(stderr_pipe);
            while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
            buffer
        });

        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
        )
        .expect("initialize");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

        let new_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": config_dir, "mcpServers": [] }
        });
        writeln!(stdin, "{new_request}").expect("session/new");
        let new_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":2"));
        let session_id = serde_json::from_str::<serde_json::Value>(
            new_lines
                .iter()
                .find(|line| line.contains("\"id\":2"))
                .expect("session/new response"),
        )
        .expect("parse")["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        let prompt_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "interrupt me mid-turn" }]
            }
        });
        writeln!(stdin, "{prompt_request}").expect("session/prompt");

        // Wait until the thought behind the partial answer has streamed, so the agent has both
        // buffered, then cancel.
        let start_deadline = Instant::now() + Duration::from_secs(5);
        let _ = read_until(&mut reader, start_deadline, |line| {
            line.contains("UNFINISHED-THOUGHT")
        });
        let cancel_notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session_id }
        });
        writeln!(stdin, "{cancel_notif}").expect("cancel");

        // The prompt should resolve (canceled) well before the 5s sleep would finish.
        let response_deadline = Instant::now() + Duration::from_secs(3);
        let lines = read_until(&mut reader, response_deadline, |line| {
            line.contains("\"id\":3")
        });
        let response: serde_json::Value = serde_json::from_str(
            lines
                .iter()
                .find(|line| line.contains("\"id\":3"))
                .unwrap_or_else(|| {
                    panic!(
                        "no PromptResponse before deadline; cancel was likely starved.\nSTDERR:\n{}",
                        stderr_handle.join().unwrap_or_default(),
                    )
                }),
        )
        .expect("parse PromptResponse");
        assert_eq!(
            response["result"]["stopReason"], "cancelled",
            "prompt must resolve as canceled; got: {response}",
        );

        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        session_id
    };

    // Round 2: load the persisted session; the replay must carry the partial answer.
    let mut child = install
        .meka(&["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn meka acp #2");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let stderr_pipe = child.stderr.take().expect("stderr");
    let mut reader = support::TimedLines::spawn(stdout);
    let stderr_handle = std::thread::spawn(move || {
        let mut buffer = String::new();
        let mut stderr_reader = BufReader::new(stderr_pipe);
        while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
        buffer
    });

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
    )
    .expect("initialize");
    let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

    let load_request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session/load",
        "params": {
            "sessionId": session_id,
            "cwd": config_dir,
            "mcpServers": []
        }
    });
    writeln!(stdin, "{load_request}").expect("session/load");
    let load_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":4"));

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    let replay = load_lines.join("");
    assert!(
        replay.contains("partial answer before interrupt"),
        "session/load replay must carry the interrupted turn's partial answer; stream:\n{}\nSTDERR:\n{}",
        replay,
        stderr_handle.join().unwrap_or_default(),
    );
    assert!(
        !replay.contains("TEXT-AFTER-INTERRUPT-MUST-NOT-PERSIST"),
        "post-interrupt text must not be persisted; stream:\n{replay}",
    );
    assert!(
        replay.contains("UNFINISHED-THOUGHT") && !replay.contains("file_write"),
        "the replay sends what the live run did and no more; stream:\n{replay}",
    );
}

/// With `[acp].client_filesystem` on, when the client advertises both `fs.readTextFile` and
/// `fs.writeTextFile`, `file_edit` delegates both halves and does not touch the local disk: the
/// delegated read+write composition.
#[test]
fn acp_edit_file_delegates_when_both_fs_capabilities_offered() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "unrestricted"
enabled = ["read", "unrestricted"]

[acp]
client_filesystem = true
"#;
    // file_edit canonicalizes the target before reaching the delegation seam, so the path must
    // exist on disk. Seed it with a *different* content from what the delegate will serve; this
    // proves the editor's in-buffer view (via fs/read_text_file) wins over the on-disk bytes.
    // `force=true` skips the read-before-edit gate (we're not testing that path).
    let disk_content = "this should NOT be edited\n";
    let editor_content = "alpha\nbeta\n";
    let expected_new_content = "alpha\nGAMMA\n";

    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .capabilities(serde_json::json!({
            "fs": { "readTextFile": true, "writeTextFile": true }
        }))
        .pre_spawn(move |config_dir| {
            let target = config_dir.join("delegated-edit.txt");
            std::fs::write(&target, disk_content).expect("seed local file");
            serde_json::json!([
                [
                    { "type": "text", "text": "editing..." },
                    { "type": "tool_use_start", "id": "call_edit", "name": "file_edit" },
                    {
                        "type": "tool_use_end",
                        "input": {
                            "path": target.to_str().unwrap(),
                            "old_string": "beta",
                            "new_string": "GAMMA",
                            "force": true
                        }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let target = harness.config_dir().join("delegated-edit.txt");
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "edit it");

    let mut saw_fs_read = false;
    let mut saw_fs_write = false;
    let mut delegated_content: Option<String> = None;
    let _ = harness.await_response_with_dispatch(id, |value| match value["method"].as_str() {
        Some("fs/read_text_file") => {
            saw_fs_read = true;
            Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": value["id"].clone(),
                "result": { "content": editor_content }
            }))
        }
        Some("fs/write_text_file") => {
            saw_fs_write = true;
            delegated_content = value["params"]["content"].as_str().map(String::from);
            Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": value["id"].clone(),
                "result": {}
            }))
        }
        _ => None,
    });

    assert!(saw_fs_read, "file_edit must delegate the read half");
    assert!(saw_fs_write, "file_edit must delegate the write half");
    assert_eq!(
        delegated_content.as_deref(),
        Some(expected_new_content),
        "delegated write content didn't reflect the edit \
         applied to the editor's in-buffer view"
    );
    // On-disk content must be untouched; delegation bypassed the local filesystem.
    let on_disk = std::fs::read_to_string(&target).expect("read seeded file");
    assert_eq!(
        on_disk, disk_content,
        "file_edit modified the local file despite delegating to fs/write_text_file"
    );
}

/// Without `[acp].client_filesystem`, a client that offers both `fs/*` methods is asked for
/// neither: `file_read` and `file_edit` work on the disk, as they do on every other host.
#[test]
fn the_file_tools_stay_on_the_disk_unless_client_filesystem_is_on() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "unrestricted"
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .capabilities(serde_json::json!({
            "fs": { "readTextFile": true, "writeTextFile": true }
        }))
        .pre_spawn(|config_dir| {
            let target = fixture_beside(config_dir, "on-disk.txt");
            std::fs::write(&target, "alpha\nbeta\n").expect("seed the file");
            let path = target.to_str().unwrap();
            serde_json::json!([
                [
                    { "type": "tool_use_start", "id": "call_read", "name": "file_read" },
                    { "type": "tool_use_end", "input": { "path": path } },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "tool_use_start", "id": "call_edit", "name": "file_edit" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": path, "old_string": "beta", "new_string": "GAMMA" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let target = harness.work_dir().join("on-disk.txt");
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "edit it");

    // Answered as an editor holding other text would answer, so a request that is sent anyway
    // fails the assertions below instead of holding the turn.
    let mut asked = Vec::new();
    let _ = harness.await_response_with_dispatch(id, |value| {
        let result = match value["method"].as_str()? {
            "fs/read_text_file" => serde_json::json!({ "content": "EDITOR BUFFER\n" }),
            "fs/write_text_file" => serde_json::json!({}),
            _ => return None,
        };
        asked.push(value["method"].clone());
        Some(serde_json::json!({ "jsonrpc": "2.0", "id": value["id"].clone(), "result": result }))
    });

    assert!(asked.is_empty(), "the client was asked for {asked:?}");
    assert_eq!(
        std::fs::read_to_string(&target).expect("read the file"),
        "alpha\nGAMMA\n",
        "the edit is computed from the disk and lands there"
    );
}

/// a sub-agent's approval prompt must reach the parent's ACP connection. The parent triggers
/// `agent_spawn`; the sub-agent runs in `ask` mode (inherited) and attempts `file_write`, which
/// fires a `session/request_permission` on the *parent's* connection. The editor is never shown the
/// sub-agent's call, so the prompt opens a card of its own, titled with the sub-agent asking, and
/// closes it with the answer, leaving the `agent_spawn` card as it was.
#[test]
fn acp_subagent_permission_forwards_to_parent_client() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
approvals = true
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            let target = work_dir_beside(config_dir).join("subagent-write.txt");
            // The mock provider is shared between parent and sub-agent (same `Arc<dyn Provider>`),
            // so rounds drain in the order they're consumed: parent → sub-agent → sub-agent →
            // parent.
            serde_json::json!([
                // Parent round 1: spawn the sub-agent.
                [
                    { "type": "text", "text": "spawning sub-agent..." },
                    { "type": "tool_use_start", "id": "call_spawn", "name": "agent_spawn" },
                    {
                        "type": "tool_use_end",
                        "input": { "prompt": "write the file" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                // Sub-agent round 1: file_write → triggers permission.
                [
                    { "type": "text", "text": "writing..." },
                    { "type": "tool_use_start", "id": "call_write", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": target.to_str().unwrap(), "content": "subagent wrote me" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                // Sub-agent round 2: final report.
                [
                    { "type": "text", "text": "wrote the file" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ],
                // Parent round 2: final report.
                [
                    { "type": "text", "text": "sub-agent finished" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .window(Duration::from_secs(30))
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "delegate the write");

    let mut prompted: Option<String> = None;
    let (updates, _response) = harness.collect_updates_with_dispatch(&session_id, id, |value| {
        match value["method"].as_str() {
            Some("session/request_permission") => {
                prompted = value["params"]["toolCall"]["toolCallId"]
                    .as_str()
                    .map(str::to_string);
                Some(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": value["id"].clone(),
                    "result": {
                        "outcome": { "outcome": "selected", "optionId": "allow_once" }
                    }
                }))
            }
            _ => None,
        }
    });

    let card = prompted.unwrap_or_else(|| {
        panic!(
            "sub-agent's file_write must forward a session/request_permission through the parent \
             connection: {updates:?}"
        )
    });
    let updates: Vec<&serde_json::Value> = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .collect();
    let reports: Vec<&&serde_json::Value> = updates
        .iter()
        .filter(|update| update["toolCallId"] == card.as_str())
        .collect();
    let [opened, closed] = reports.as_slice() else {
        panic!("the prompt's card is opened and closed: {updates:?}");
    };
    assert_eq!(opened["sessionUpdate"], "tool_call", "{opened}");
    let asker = opened["title"]
        .as_str()
        .and_then(|title| title.strip_prefix("Sub-agent "))
        .and_then(|rest| rest.split_once(": "));
    assert!(
        asker.is_some_and(|(id, call)| id.len() == 8
            && id.chars().all(|c| c.is_ascii_hexdigit())
            && call.starts_with("file_write ")),
        "the card names the sub-agent asking, by its id's prefix, ahead of the call: {opened}"
    );
    assert_eq!(closed["status"], "completed", "{closed}");
    assert_eq!(
        closed["content"][0]["content"]["text"], "file_write allowed",
        "said as the screen says the answer: {closed}"
    );
    assert!(
        !updates
            .iter()
            .any(|update| update["toolCallId"] == "call_spawn"
                && update["title"]
                    .as_str()
                    .is_some_and(|title| title.starts_with("file_write"))),
        "the agent_spawn card keeps its own title: {updates:?}"
    );
}

/// `session/list` paginates with an opaque cursor. Seed PAGE_SIZE + a few sessions in the same cwd;
/// first call must return a `nextCursor`; passing that cursor back must return the remaining rows;
/// both pages combined must equal the seeded set.
#[test]
fn acp_session_list_paginates_across_cursor_boundary() {
    let install = Install::new();

    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    install.write_config(config_toml);

    let cwd = install.root().join("proj");
    std::fs::create_dir_all(&cwd).expect("mkdir cwd");

    let script = serde_json::json!([
        [
            { "type": "text", "text": "ack" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    install.write_script(&script);

    // A `session/list` page holds 50 sessions. Seed PAGE_SIZE + 3 sessions so the second page is
    // non-empty but small enough to keep the test fast.
    const PAGE_SIZE: usize = 50;
    const TOTAL: usize = PAGE_SIZE + 3;

    let create_one = || -> String {
        let mut child = install
            .meka(&["acp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let stderr_pipe = child.stderr.take().expect("stderr");
        let mut reader = support::TimedLines::spawn(stdout);
        let _stderr_handle = std::thread::spawn(move || {
            let mut buffer = String::new();
            let mut stderr_reader = BufReader::new(stderr_pipe);
            while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
            buffer
        });

        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
        )
        .expect("init");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":1"));

        let new_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": { "cwd": cwd.clone(), "mcpServers": [] }
        });
        writeln!(stdin, "{new_request}").expect("session/new");
        let new_lines = read_until(&mut reader, window(15), |line| line.contains("\"id\":2"));
        let session_id = serde_json::from_str::<serde_json::Value>(
            new_lines
                .iter()
                .find(|line| line.contains("\"id\":2"))
                .expect("session/new"),
        )
        .expect("parse")["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_string();

        // One trivial prompt so the session has a row to surface.
        let prompt_request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "ping" }]
            }
        });
        writeln!(stdin, "{prompt_request}").expect("prompt");
        let _ = read_until(&mut reader, window(15), |line| line.contains("\"id\":3"));

        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        session_id
    };

    let mut seeded: std::collections::HashSet<String> = std::collections::HashSet::new();
    for _ in 0..TOTAL {
        seeded.insert(create_one());
    }
    assert_eq!(seeded.len(), TOTAL, "test seeded duplicate session ids");

    // Now drive two session/list calls. The first returns the first page + a cursor; the second
    // uses the cursor to fetch the remainder.
    let mut child = install
        .meka(&["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn list child");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let stderr_pipe = child.stderr.take().expect("stderr");
    let mut reader = support::TimedLines::spawn(stdout);
    let _stderr_handle = std::thread::spawn(move || {
        let mut buffer = String::new();
        let mut stderr_reader = BufReader::new(stderr_pipe);
        while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
        buffer
    });

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
    )
    .expect("init");
    let _ = read_until(&mut reader, window(30), |line| line.contains("\"id\":1"));

    let list_req_a = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "session/list",
        "params": { "cwd": cwd.clone() }
    });
    writeln!(stdin, "{list_req_a}").expect("list page 1");
    let lines_a = read_until(&mut reader, window(30), |line| line.contains("\"id\":5"));
    let line_a = lines_a
        .iter()
        .find(|line| line.contains("\"id\":5"))
        .expect("list page 1 response");
    let response_a: serde_json::Value = serde_json::from_str(line_a).expect("parse");
    let sessions_a = response_a["result"]["sessions"]
        .as_array()
        .expect("sessions array")
        .clone();
    let cursor = response_a["result"]["nextCursor"]
        .as_str()
        .expect("page 1 must carry a nextCursor for TOTAL > PAGE_SIZE")
        .to_string();
    assert_eq!(
        sessions_a.len(),
        PAGE_SIZE,
        "page 1 should be exactly PAGE_SIZE rows"
    );

    let list_req_b = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "session/list",
        "params": { "cwd": cwd.clone(), "cursor": cursor }
    });
    writeln!(stdin, "{list_req_b}").expect("list page 2");
    let lines_b = read_until(&mut reader, window(30), |line| line.contains("\"id\":6"));
    let line_b = lines_b
        .iter()
        .find(|line| line.contains("\"id\":6"))
        .expect("list page 2 response");
    let response_b: serde_json::Value = serde_json::from_str(line_b).expect("parse");
    let sessions_b = response_b["result"]["sessions"]
        .as_array()
        .expect("sessions array")
        .clone();

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    assert_eq!(
        sessions_b.len(),
        TOTAL - PAGE_SIZE,
        "page 2 should be the remaining rows"
    );

    // Both pages combined must equal the seeded set (no dropped rows, no duplicates between pages).
    let mut combined: std::collections::HashSet<String> = std::collections::HashSet::new();
    for entry in sessions_a.iter().chain(sessions_b.iter()) {
        if let Some(id) = entry["sessionId"].as_str() {
            combined.insert(id.to_string());
        }
    }
    assert_eq!(
        combined, seeded,
        "paginated set must equal seeded set; missing or duplicated rows"
    );
}

/// `allow_always` sticks: a subsequent `session/prompt` that hits the same write tool MUST NOT
/// trigger another `session/request_permission` round-trip. Guards the sticky-allow store. Two
/// consecutive prompts in one session.
#[test]
fn acp_permission_allow_always_skips_second_prompt() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
approvals = true
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            let target_a = work_dir_beside(config_dir).join("a.txt");
            let target_b = work_dir_beside(config_dir).join("b.txt");
            // Two complete turns; both invoke file_write. Only the first should provoke a
            // permission round-trip.
            serde_json::json!([
                // Turn 1 round 1.
                [
                    { "type": "text", "text": "writing a..." },
                    { "type": "tool_use_start", "id": "call_a", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": target_a.to_str().unwrap(), "content": "a" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                // Turn 1 round 2.
                [
                    { "type": "text", "text": "done a" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ],
                // Turn 2 round 1.
                [
                    { "type": "text", "text": "writing b..." },
                    { "type": "tool_use_start", "id": "call_b", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": target_b.to_str().unwrap(), "content": "b" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                // Turn 2 round 2.
                [
                    { "type": "text", "text": "done b" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .window(Duration::from_secs(30))
        .build();
    let session_id = harness.new_session();

    // Turn 1: file_write → request_permission (allow_always).
    let id_1 = harness.prompt(&session_id, "write a");
    let mut prompts_for_turn_1 = 0_usize;
    let _ = harness.await_response_with_dispatch(id_1, |value| {
        if value["method"] == "session/request_permission" {
            prompts_for_turn_1 += 1;
            Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": value["id"].clone(),
                "result": {
                    "outcome": { "outcome": "selected", "optionId": "allow_always" }
                }
            }))
        } else {
            None
        }
    });

    // Turn 2: same tool; sticky allow must suppress the round-trip.
    let id_2 = harness.prompt(&session_id, "write b");
    let mut prompts_for_turn_2 = 0_usize;
    let _ = harness.await_response_with_dispatch(id_2, |value| {
        if value["method"] == "session/request_permission" {
            prompts_for_turn_2 += 1;
            // Defensive answer just in case, but the assertion below catches a sticky allow that
            // does not stick.
            Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": value["id"].clone(),
                "result": {
                    "outcome": { "outcome": "selected", "optionId": "allow_once" }
                }
            }))
        } else {
            None
        }
    });

    assert_eq!(
        prompts_for_turn_1, 1,
        "turn 1 should have triggered exactly one permission round-trip",
    );
    assert_eq!(
        prompts_for_turn_2, 0,
        "turn 2 should have skipped permission entirely (allow_always sticky)",
    );
}

/// Two `session/new` calls succeed and produce independent session ids. Each session has its own
/// conversation; prompts route to the right one via `session/update`'s `sessionId` field.
#[test]
fn acp_multi_session_create_and_isolate_messages() {
    let script = serde_json::json!([
        [
            { "type": "text", "text": "A says hello" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "B says hello" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let sid_a = harness.new_session();
    let sid_b = harness.new_session();
    assert_ne!(sid_a, sid_b, "second session/new must mint a distinct id",);

    for (session_id, expected_text) in [(&sid_a, "A says hello"), (&sid_b, "B says hello")] {
        let id = harness.prompt(session_id, "go");
        let (updates, _) = harness.collect_updates(session_id, id);
        let saw_correct_chunk = updates.iter().any(|u| {
            u["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                && u["params"]["update"]["content"]["text"].as_str() == Some(expected_text)
        });
        assert!(
            saw_correct_chunk,
            "session {session_id} did not receive its expected agent_message_chunk; updates: {updates:?}",
        );
    }
}

/// Two sessions prompting in parallel: A stalls in a long sleep, B completes a fast prompt. With
/// multi-session ACP, B's response must arrive *well before* A's, proving one session's turn does
/// not hold another's back.
#[test]
fn acp_multi_session_parallel_prompts_dont_serialize() {
    let install = Install::new();
    let config_dir = install.config_dir();

    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    install.write_config(config_toml);

    // Windows CI workers have noticeably slower stdio IPC, so give A a longer stall and B a more
    // generous threshold while keeping the parallelism check (A:B ratio still ≥ 2:1).
    let (a_stall_ms, b_threshold) = if cfg!(target_os = "windows") {
        (10_000_u64, Duration::from_secs(5))
    } else {
        (4_000_u64, Duration::from_secs(2))
    };

    // Two rounds, in the order they'll be drained:
    //   1. Session A's prompt: long sleep then "A done".
    //   2. Session B's prompt: short response.
    let script = serde_json::json!([
        [
            { "type": "text", "text": "A starting" },
            { "type": "sleep", "ms": a_stall_ms },
            { "type": "text", "text": "A done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "B done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    install.write_script(&script);

    let mut child = install
        .meka(&["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let stderr_pipe = child.stderr.take().expect("stderr");
    let mut reader = support::TimedLines::spawn(stdout);
    let stderr_handle = std::thread::spawn(move || {
        let mut buffer = String::new();
        let mut stderr_reader = BufReader::new(stderr_pipe);
        while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
        buffer
    });
    let deadline = Instant::now() + Duration::from_millis(a_stall_ms + 10_000);

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":1}}}}"#,
    )
    .expect("init");
    let _ = read_until(&mut reader, deadline, |line| line.contains("\"id\":1"));

    // Open two sessions.
    let mut session_ids = Vec::new();
    for id in [2, 3] {
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/new",
            "params": { "cwd": config_dir.clone(), "mcpServers": [] }
        });
        writeln!(stdin, "{req}").expect("session/new");
        let needle = format!("\"id\":{id}");
        let lines = read_until(&mut reader, deadline, |line| line.contains(&needle));
        let line = lines
            .iter()
            .find(|line| line.contains(&needle))
            .expect("session/new response");
        let response: serde_json::Value = serde_json::from_str(line).expect("parse");
        session_ids.push(
            response["result"]["sessionId"]
                .as_str()
                .expect("sessionId")
                .to_string(),
        );
    }

    // Fire prompt A (will stall in 4s sleep), then immediately prompt B (should complete fast).
    let test_start = Instant::now();
    let prompt_a = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 100,
        "method": "session/prompt",
        "params": {
            "sessionId": session_ids[0].clone(),
            "prompt": [{ "type": "text", "text": "go A" }]
        }
    });
    writeln!(stdin, "{prompt_a}").expect("prompt A");

    // Wait for A's "A starting" delta to surface before firing B, so we know A holds the runtime
    // mutex and isn't merely queued. A blind `sleep(300ms)` would be flake-prone on loaded CI;
    // the deterministic marker mirrors what `acp_session_cancel_interrupts_running_prompt` does.
    let barrier = Instant::now() + Duration::from_secs(5);
    let _ = read_until(&mut reader, barrier, |line| line.contains("A starting"));

    let prompt_b = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 101,
        "method": "session/prompt",
        "params": {
            "sessionId": session_ids[1].clone(),
            "prompt": [{ "type": "text", "text": "go B" }]
        }
    });
    writeln!(stdin, "{prompt_b}").expect("prompt B");

    // Read responses for both. Track when each id is observed.
    let mut a_finish: Option<Duration> = None;
    let mut b_finish: Option<Duration> = None;
    while a_finish.is_none() || b_finish.is_none() {
        if Instant::now() > deadline {
            break;
        }
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
            if value["id"] == 100 {
                a_finish = Some(test_start.elapsed());
            } else if value["id"] == 101 {
                b_finish = Some(test_start.elapsed());
            }
        }
    }

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    let a = a_finish.expect("session A never responded");
    let b = b_finish.expect("session B never responded");

    // B must finish *substantially* before A. A is stalled, so B should return well within the
    // threshold. If the design serialized B behind A, B would take ≥ a_stall_ms.
    assert!(
        b < b_threshold,
        "session B took {:?} (threshold {:?}), looks serialized behind A's {}ms stall;\nSTDERR:\n{}",
        b,
        b_threshold,
        a_stall_ms,
        stderr_handle.join().unwrap_or_default(),
    );
    assert!(
        a > b,
        "session A finished before B ({a:?} vs {b:?}), script ordering wrong?",
    );
}

/// Per-session permission cells: setting mode on session A doesn't leak to session B. Sessions use
/// the same builtin permission space but their `SharedPermission` cells are independent
/// per-session, so a `session/set_mode` on A only affects A.
#[test]
fn acp_multi_session_set_mode_isolated() {
    const CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::spawn(CONFIG, None);
    let sid_a = harness.new_session();
    let sid_b = harness.new_session();

    // Use `collect_updates` against sid_a to gather A's notifications during the set_mode
    // round-trip. Notifications for sid_b appear in the same stream; collect a second pass
    // afterwards by inspecting the raw transcript to be sure none leaked.
    let set_id = harness.send_request(
        "session/set_mode",
        serde_json::json!({ "sessionId": sid_a, "modeId": "unrestricted" }),
    );
    // Track session-id of every current_mode_update we observe by inline-collecting alongside the
    // response.
    let sid_a_owned = sid_a;
    let sid_b_owned = sid_b;
    let mut saw_a_update_on_a = false;
    let mut saw_a_update_on_b = false;
    let needle = format!("\"id\":{set_id}");
    let deadline = Instant::now() + harness.window;
    while Instant::now() < deadline {
        let mut line = String::new();
        match harness.reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
            && value["method"] == "session/update"
            && value["params"]["update"]["sessionUpdate"] == "current_mode_update"
        {
            match value["params"]["sessionId"].as_str() {
                Some(s) if s == sid_a_owned => saw_a_update_on_a = true,
                Some(s) if s == sid_b_owned => saw_a_update_on_b = true,
                _ => {}
            }
        }
        if line.contains(&needle) && response_matches(&line, &needle) {
            break;
        }
    }
    assert!(
        saw_a_update_on_a,
        "session A must receive current_mode_update for its own set_mode",
    );
    assert!(
        !saw_a_update_on_b,
        "session B must NOT receive A's current_mode_update, modes are per-session",
    );
}

/// `session/cancel` fires only the target session's token. Session A stalls, B prompts normally. We
/// cancel A; A resolves with `cancelled` while B continues to `end_turn`.
#[test]
fn acp_multi_session_cancel_fires_only_target_session() {
    let script = serde_json::json!([
        // Session A: stall 5s. Cancel arrives before sleep ends → canceled.
        [
            { "type": "text", "text": "A stalling" },
            { "type": "sleep", "ms": 5000 },
            { "type": "text", "text": "A done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        // Session B: short response.
        [
            { "type": "text", "text": "B done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarnessBuilder::default()
        .config(ACP_INVALID_PARAMS_CONFIG)
        .script(script)
        .window(Duration::from_secs(20))
        .build();
    let sid_a = harness.new_session();
    let sid_b = harness.new_session();

    let id_a = harness.prompt(&sid_a, "stall");
    // Wait for A to actually start streaming before firing cancel.
    let start_deadline = Instant::now() + Duration::from_secs(3);
    let _ = read_until(&mut harness.reader, start_deadline, |line| {
        line.contains("A stalling")
    });
    harness.cancel(&sid_a);
    let id_b = harness.prompt(&sid_b, "go");

    // Poll for both responses arriving in any order.
    let mut a_stop: Option<String> = None;
    let mut b_stop: Option<String> = None;
    let deadline = Instant::now() + harness.window;
    while a_stop.is_none() || b_stop.is_none() {
        if Instant::now() > deadline {
            break;
        }
        let mut line = String::new();
        if harness.reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
            if value["id"].as_u64() == Some(id_a)
                && let Some(reason) = value["result"]["stopReason"].as_str()
            {
                a_stop = Some(reason.to_string());
            }
            if value["id"].as_u64() == Some(id_b)
                && let Some(reason) = value["result"]["stopReason"].as_str()
            {
                b_stop = Some(reason.to_string());
            }
        }
    }

    assert_eq!(
        a_stop.as_deref(),
        Some("cancelled"),
        "session A must resolve canceled",
    );
    assert_eq!(
        b_stop.as_deref(),
        Some("end_turn"),
        "session B's cancel must NOT have fired, only A was canceled",
    );
}

/// `session/close` arriving while a prompt is still running must:
///   1. cancel the in-flight prompt (it resolves with `cancelled`),
///   2. return success on the close request itself,
///   3. answer a re-close on the same id with the same empty result, as closing is idempotent,
///   4. cause subsequent `session/prompt` against the closed id to error.
///
/// A close stops the turn without waiting behind it: a close that waited for the turn to end first
/// would hang this test past the deadline.
#[test]
fn acp_session_close_while_prompt_in_flight_cancels_and_rejects_followups() {
    // Single round: a starting chunk, a 5s sleep that close should race against, then never-reached
    // completion text. If close doesn't cancel, the test will see end_turn after the full sleep.
    let script = serde_json::json!([[
        { "type": "text", "text": "starting..." },
        { "type": "sleep", "ms": 5000 },
        { "type": "text", "text": "done" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();

    // Fire the stalled prompt, then wait for it to actually start streaming so we know the turn is
    // parked in the 5s sleep.
    let prompt_id = harness.prompt(&session_id, "stall");
    let start_deadline = Instant::now() + Duration::from_secs(5);
    let _ = read_until(&mut harness.reader, start_deadline, |line| {
        line.contains("starting...")
    });

    // Fire close. The sibling cancellation cell pattern means this never blocks on the runtime
    // mutex.
    let close_id = harness.send_request(
        "session/close",
        serde_json::json!({ "sessionId": session_id.clone() }),
    );

    // Both prompt_id (prompt canceled) and close_id (close ok) must arrive well before the 5s
    // sleep would have finished.
    let response_deadline = Instant::now() + Duration::from_secs(3);
    let mut prompt_stop_reason: Option<String> = None;
    let mut close_result_seen = false;
    while prompt_stop_reason.is_none() || !close_result_seen {
        if Instant::now() > response_deadline {
            break;
        }
        let mut line = String::new();
        if harness.reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
            if value["id"].as_u64() == Some(prompt_id)
                && let Some(reason) = value["result"]["stopReason"].as_str()
            {
                prompt_stop_reason = Some(reason.to_string());
            }
            if value["id"].as_u64() == Some(close_id) && value["result"].is_object() {
                close_result_seen = true;
            }
        }
    }

    assert_eq!(
        prompt_stop_reason.as_deref(),
        Some("cancelled"),
        "in-flight prompt must resolve canceled when session is closed mid-turn",
    );
    assert!(
        close_result_seen,
        "close request itself must return success even while a prompt is in flight",
    );

    // Re-close: answered as the close was.
    let re_close = harness.close_session(&session_id);
    assert_eq!(
        re_close["result"],
        serde_json::json!({}),
        "re-closing a closed session answers the same empty result: {re_close}",
    );

    // Prompt against the closed id: must error.
    let stale_prompt_id = harness.prompt(&session_id, "ghost");
    let stale = harness.await_response(stale_prompt_id);
    assert!(
        stale["error"].is_object(),
        "prompting a closed session must error: {stale}",
    );
}

// === Input-validation error-path tests ==============================
//
// Each handler that takes a `sessionId`, `modeId`, or rich `prompt` content array must reject
// malformed input with a JSON-RPC `InvalidParams` (`-32602`) error, not a generic `InternalError`
// (`-32603`). Use the `AcpTestHarness` helper so the boilerplate stays out of these tests' way.

const ACP_INVALID_PARAMS: i64 = -32602;

fn assert_invalid_params(response: &serde_json::Value, context: &str) {
    let error = response["error"]
        .as_object()
        .unwrap_or_else(|| panic!("{context}: expected error response, got: {response}"));
    let code = error
        .get("code")
        .and_then(|c| c.as_i64())
        .unwrap_or_else(|| panic!("{context}: error missing numeric code: {response}"));
    assert_eq!(
        code, ACP_INVALID_PARAMS,
        "{context}: expected -32602 InvalidParams, got code {code}: {response}",
    );
}

const ACP_INVALID_PARAMS_CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;

/// `session/prompt` against an unknown `sessionId` must error with `InvalidParams`. An `audio`
/// content block likewise: Meka accepts `text` / `resource_link` / `resource` / `image` (when
/// vision is on) but never `audio`, so it is a client contract violation.
#[test]
fn acp_session_prompt_rejects_unknown_session_and_audio_block() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);

    let unknown = harness.request(
        "session/prompt",
        serde_json::json!({
            "sessionId": "00000000-0000-0000-0000-000000000000",
            "prompt": [{ "type": "text", "text": "hi" }]
        }),
    );
    assert_invalid_params(&unknown, "prompt with unknown sessionId");

    // Open a real session and send an audio block (an unsupported content type); must yield
    // InvalidParams during content parsing, before any turn work.
    let session_id = harness.new_session();
    let bad_block = harness.request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [{
                "type": "audio",
                "data": "AAAA",
                "mimeType": "audio/wav"
            }]
        }),
    );
    assert_invalid_params(&bad_block, "prompt with audio content block");
}

/// With `vision = false` on the selected profile, Meka advertises `image: false` and rejects image
/// content blocks with `InvalidParams` (the rejection happens during parsing, before any turn).
#[test]
fn acp_session_prompt_rejects_image_when_vision_disabled() {
    const NO_VISION_CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
vision = false
"#;
    let mut harness = AcpTestHarness::spawn(NO_VISION_CONFIG, None);

    let session_id = harness.new_session();
    let rejected = harness.request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [{
                "type": "image",
                "data": "AAAA",
                "mimeType": "image/png"
            }]
        }),
    );
    assert_invalid_params(&rejected, "image block with vision disabled");
}

/// `session/load` rejects malformed UUIDs and refuses to re-load a session that's already open
/// (closing first is the correct flow). Both arms must report `InvalidParams`, not generic
/// `InternalError`.
#[test]
fn acp_session_load_rejects_malformed_uuid_and_already_loaded() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);

    let bad_uuid = harness.request(
        "session/load",
        serde_json::json!({
            "sessionId": "not-a-uuid-at-all",
            "cwd": harness.config_dir(),
            "mcpServers": []
        }),
    );
    assert_invalid_params(&bad_uuid, "load with malformed UUID");

    // Open a real session and immediately try to reload it.
    let session_id = harness.new_session();
    let already = harness.request(
        "session/load",
        serde_json::json!({
            "sessionId": session_id,
            "cwd": harness.config_dir(),
            "mcpServers": []
        }),
    );
    assert_invalid_params(&already, "load already-open session");
}

/// `session/resume` rejects malformed UUIDs, unknown ids, and ids for sessions already occupying
/// the active slot, all client-side mistakes that map to `InvalidParams`. The already-loaded guard
/// at `src/acp.rs:1695` mirrors the `session/load` one tested in
/// `acp_session_load_rejects_malformed_uuid_and_already_loaded`.
#[test]
fn acp_session_resume_rejects_malformed_uuid_unknown_and_already_loaded() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);

    let bad_uuid = harness.request(
        "session/resume",
        serde_json::json!({
            "sessionId": "not-a-uuid",
            "cwd": harness.config_dir(),
            "mcpServers": []
        }),
    );
    assert_invalid_params(&bad_uuid, "resume with malformed UUID");

    let unknown = harness.request(
        "session/resume",
        serde_json::json!({
            "sessionId": "00000000-0000-0000-0000-000000000000",
            "cwd": harness.config_dir(),
            "mcpServers": []
        }),
    );
    assert_invalid_params(&unknown, "resume with unknown UUID");

    // Open a real session and immediately try to resume it. The session is already in the active
    // map, so the resume guard rejects with `InvalidParams`.
    let session_id = harness.new_session();
    let already = harness.request(
        "session/resume",
        serde_json::json!({
            "sessionId": session_id,
            "cwd": harness.config_dir(),
            "mcpServers": []
        }),
    );
    assert_invalid_params(&already, "resume already-active session");
}

/// `session/set_mode` rejects an unknown mode id and rejects a valid-but-disabled mode (configured
/// `enabled` array doesn't list it). Both arms are input validation: `InvalidParams`.
#[test]
fn acp_session_set_mode_rejects_unknown_and_disabled() {
    let config = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
enabled = ["read"]
"#;
    let mut harness = AcpTestHarness::spawn(config, None);
    let session_id = harness.new_session();

    let unknown = harness.request(
        "session/set_mode",
        serde_json::json!({
            "sessionId": session_id,
            "modeId": "definitely-not-a-mode"
        }),
    );
    assert_invalid_params(&unknown, "set_mode with unknown mode id");

    // `unrestricted` is a valid mode id (parse_mode_id succeeds) but it's not in the configured
    // `enabled` list, so the change of level is refused.
    let disabled = harness.request(
        "session/set_mode",
        serde_json::json!({
            "sessionId": session_id,
            "modeId": "unrestricted"
        }),
    );
    assert_invalid_params(&disabled, "set_mode with disabled mode");
}

/// A version Meka does not speak is answered with the latest it does: `0`, which no client sends,
/// and one from the future, which arrives in the newer shape where the client names itself under
/// `info`. The negotiation is the SDK's, and the number is what a client checks, so it is pinned
/// here: when a stable V2 ships this test moves with it.
#[test]
fn acp_initialize_answers_a_version_it_does_not_speak_with_the_latest() {
    for params in [
        serde_json::json!({ "protocolVersion": 0 }),
        serde_json::json!({ "protocolVersion": 9999, "info": { "name": "future", "version": "0" } }),
    ] {
        let response = initialize_by_hand(params.clone());
        assert_eq!(
            response["result"]["protocolVersion"], 1,
            "{params} must be answered with the latest version; got: {response}"
        );
    }
}

/// The agent names itself twice: `name` is the identifier a client keys on, `title` the name it
/// shows.
#[test]
fn acp_initialize_gives_the_agent_an_identifier_and_a_display_name() {
    let response = initialize_by_hand(serde_json::json!({ "protocolVersion": 1 }));
    let info = &response["result"]["agentInfo"];
    assert_eq!(info["name"], "meka", "{response}");
    assert_eq!(info["title"], "Meka", "{response}");
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"), "{response}");
}

/// `initialize` with `params`, sent to a fresh `meka acp` outside the harness, which sends its own
/// on spawn; the response, parsed.
fn initialize_by_hand(params: serde_json::Value) -> serde_json::Value {
    let install = Install::new();
    install.write_config(ACP_INVALID_PARAMS_CONFIG);
    let mut child = install
        .meka(&["acp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let stderr_pipe = child.stderr.take().expect("stderr");
    let mut reader = support::TimedLines::spawn(stdout);
    let stderr_handle = std::thread::spawn(move || {
        let mut buffer = String::new();
        let mut stderr_reader = BufReader::new(stderr_pipe);
        while stderr_reader.read_line(&mut buffer).unwrap_or(0) > 0 {}
        buffer
    });
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": params,
    });
    writeln!(stdin, "{request}").expect("init");
    let lines = read_until(&mut reader, window(10), |line| line.contains("\"id\":1"));
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    let line = lines
        .iter()
        .find(|line| line.contains("\"id\":1"))
        .unwrap_or_else(|| {
            panic!(
                "no initialize response.\nSTDERR:\n{}\nstdout:\n{}",
                stderr_handle.join().unwrap_or_default(),
                lines.join(""),
            )
        });
    serde_json::from_str(line).expect("parse init")
}

// === Mock-provider-driven coverage ==================================
//
// These tests round-trip features of the mock provider (`ThinkingDelta` / `ThinkingComplete` and
// the `MaxTokens` stop reason) through the full ACP pipeline.

/// Each `ThinkingDelta` from the provider is a `session/update` notification with
/// `sessionUpdate: "agent_thought_chunk"` carrying its words as they stream, and the
/// `ThinkingComplete` that ends the block adds none. The text body is the only thing the editor
/// needs; the `signature` field is opaque pass-through and not currently surfaced in the
/// notification.
#[test]
fn acp_session_prompt_streams_a_thought_as_agent_thought_chunks() {
    let script = serde_json::json!([[
        { "type": "thinking_delta", "text": "weighing options... " },
        { "type": "thinking_delta", "text": "considering safety" },
        { "type": "thinking_complete", "signature": null },
        { "type": "text", "text": "ok" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "think first");
    let (updates, response) = harness.collect_updates(&session_id, id);

    let thoughts: Vec<&str> = updates
        .iter()
        .filter(|u| u["params"]["update"]["sessionUpdate"] == "agent_thought_chunk")
        .filter_map(|u| u["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(
        thoughts,
        ["weighing options... ", "considering safety"],
        "a chunk for each delta and none for the block's end; updates: {updates:?}",
    );
    assert_eq!(response["result"]["stopReason"], "end_turn");
}

/// Under `redact-thinking`, the provider streams a `thinking_complete` carrying only a signature
/// (no `thinking_delta`). The agent must retain that block for replay continuity without surfacing
/// a spurious empty `agent_thought_chunk`: the turn completes normally and the only visible output
/// is the assistant text.
#[test]
fn acp_session_prompt_keeps_empty_thinking_with_signature_quietly() {
    let script = serde_json::json!([[
        { "type": "thinking_complete", "signature": "OPAQUE_SIGNATURE_BLOB" },
        { "type": "text", "text": "answer" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");
    let (updates, response) = harness.collect_updates(&session_id, id);

    // No empty thought chunk: the redacted (text-less) thinking block stays off-screen.
    assert!(
        !updates
            .iter()
            .any(|u| u["params"]["update"]["sessionUpdate"] == "agent_thought_chunk"),
        "empty thinking block must not emit an agent_thought_chunk; updates: {updates:?}",
    );
    let saw_answer = updates.iter().any(|u| {
        u["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && u["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|t| t.contains("answer"))
    });
    assert!(
        saw_answer,
        "assistant text should reach the client; got: {updates:?}"
    );
    assert_eq!(response["result"]["stopReason"], "end_turn");
}

/// A thinking-only round (no visible text) ending in `end_turn` must not end the turn silently. The
/// agent nudges once for a user-visible response and re-issues, so the scripted second round's text
/// reaches the client. Mirrors Claude Code's `query_thinking_only_response` recovery. Without the
/// nudge the first round's `end_turn` would end the turn and the second round would never run.
#[test]
fn acp_session_prompt_nudges_thinking_only_turn() {
    let script = serde_json::json!([
        [
            { "type": "thinking_delta", "text": "pondering silently" },
            { "type": "thinking_complete", "signature": null },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "recovered answer" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");
    let (updates, response) = harness.collect_updates(&session_id, id);

    // The second round runs only if the nudge fired after the thinking-only first round.
    let saw_recovered = updates.iter().any(|u| {
        u["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            && u["params"]["update"]["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("recovered answer"))
    });
    assert!(
        saw_recovered,
        "thinking-only turn must nudge and surface the second round's text; updates: {updates:?}",
    );
    assert_eq!(response["result"]["stopReason"], "end_turn");
}

/// `MockStopReason::MaxTokens` propagates end-to-end as `stopReason: "max_tokens"` on the
/// `PromptResponse`.
#[test]
fn acp_session_prompt_max_tokens_stop_reason() {
    let script = serde_json::json!([[
        { "type": "text", "text": "truncated mid-thought" },
        { "type": "message_end", "stop_reason": "max_tokens" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");
    let response = harness.await_response(id);
    assert_eq!(
        response["result"]["stopReason"], "max_tokens",
        "MaxTokens script → stopReason='max_tokens'; got: {response}",
    );
}

/// Per-session routing: a thinking block scripted for session A produces an
/// `agent_thought_chunk` on A's notifications and *not* on B's. Guards against
/// cross-session leakage of `session/update` traffic. The mock drains rounds in FIFO order across
/// sessions, so we send the only round to session A first then drive B's prompt through an empty
/// round (no `thinking_*` events).
#[test]
fn acp_session_prompt_thought_chunk_routes_per_session() {
    let script = serde_json::json!([
        [
            { "type": "thinking_delta", "text": "session A only" },
            { "type": "thinking_complete", "signature": null },
            { "type": "text", "text": "A response" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "B response" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let sid_a = harness.new_session();
    let sid_b = harness.new_session();

    let id_a = harness.prompt(&sid_a, "go A");
    let (updates_a, _) = harness.collect_updates(&sid_a, id_a);

    let id_b = harness.prompt(&sid_b, "go B");
    let (updates_b, _) = harness.collect_updates(&sid_b, id_b);

    assert!(
        updates_a
            .iter()
            .any(|u| u["params"]["update"]["sessionUpdate"] == "agent_thought_chunk"),
        "session A must observe its agent_thought_chunk; updates: {updates_a:?}",
    );
    assert!(
        updates_b
            .iter()
            .all(|u| u["params"]["update"]["sessionUpdate"] != "agent_thought_chunk"),
        "session B must not see A's agent_thought_chunk; updates: {updates_b:?}",
    );
}

/// Non-Interrupted `Agent::run_turn` errors must surface as a JSON-RPC `error` on the
/// `session/prompt` response (the `Err(error)` arm at `src/acp.rs:1514`). Scripted via the `Fail`
/// mock event so no real provider call is made; the agent loop's stream handler turns the provider
/// error into `MekaError::Provider`, `run_turn` propagates it, and the ACP handler maps it to
/// `internal_error`.
#[test]
fn acp_session_prompt_surfaces_provider_error_as_jsonrpc_error() {
    let script = serde_json::json!([[
        { "type": "fail", "message": "scripted provider failure" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");
    let response = harness.await_response(id);
    assert!(
        response.get("error").is_some(),
        "non-Interrupted run_turn error must surface as JSON-RPC error; got: {response}",
    );
    assert!(
        response["result"].is_null(),
        "JSON-RPC response carries either result or error, not both; got: {response}",
    );
    // `agent_client_protocol::Error::internal_error` sets the standard `"Internal error"` JSON-RPC
    // message, and Meka puts the explanatory string into `data`.
    let message = response["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("error.message must be a string: {response}"));
    assert_eq!(message, "Internal error");
    let code = response["error"]["code"]
        .as_i64()
        .unwrap_or_else(|| panic!("error.code must be an integer: {response}"));
    assert_eq!(code, -32603, "internal_error → JSON-RPC code -32603");
    let data = response["error"]["data"]
        .as_str()
        .unwrap_or_else(|| panic!("error.data must carry the detail string: {response}"));
    assert!(
        data.contains("the provider rejected or failed this turn"),
        "error.data should carry Meka's own sentence about the failure; got: {data}",
    );
    assert!(
        data.contains("scripted provider failure"),
        "and the upstream's own text, which `relay_provider_errors` leaves on by default; got: \
         {data}",
    );
}

/// What an editor is told about a failed turn follows the operator's switch, as it does over HTTP.
///
/// Formatting every failure as `meka turn failed: {error}` would send an upstream body naming the
/// operator's account with the provider to the client whatever `[serve] relay_provider_errors`
/// says -- and a deployment that turned it off would believe the text withheld everywhere,
/// because the only surface it checked was the HTTP one.
///
/// Both settings, because only one of them is the default. Meka's own sentence is asserted in both,
/// which is what makes the member additive rather than a replacement for it.
#[test]
fn an_acp_turn_failure_relays_the_upstream_only_when_the_operator_asked() {
    let secret = "acct-0f3c-operator-only";
    for (relay, expect_relayed) in [
        ("", true),
        ("\n[serve]\nrelay_provider_errors = false\n", false),
    ] {
        let script = serde_json::json!([[
            { "type": "fail", "message": format!("API returned status 401: {{\"account_uuid\":\"{secret}\"}}") }
        ]]);
        let config = format!("{ACP_INVALID_PARAMS_CONFIG}{relay}");
        let mut harness = AcpTestHarness::spawn(&config, Some(script));
        let session_id = harness.new_session();
        let id = harness.prompt(&session_id, "go");
        let response = harness.await_response(id);

        let data = response["error"]["data"].as_str().unwrap_or_else(|| {
            panic!("a failed turn must answer with an error carrying `data`: {response}")
        });
        assert!(
            data.contains("the provider rejected or failed this turn"),
            "Meka's own sentence is the same either way: {data}"
        );
        assert_eq!(
            data.contains(secret),
            expect_relayed,
            "with `{relay}` the upstream body must {} the client: {data}",
            if expect_relayed { "reach" } else { "not reach" }
        );
        // The whole error object, so a member moved elsewhere in the payload still counts as
        // having reached the client.
        if !expect_relayed {
            assert!(
                !response["error"].to_string().contains(secret),
                "the upstream body reached the client by another route: {response}"
            );
        }
    }
}

/// A load refused as the session opens must not have moved the session first.
///
/// The client's `cwd` and `additionalDirectories` reach the row only once the session has opened,
/// so a load that fails -- a profile that has left `config.toml`, an account with no stored
/// credential -- comes back an error with the session where it was. `cwd` is the writable boundary
/// at `workspace` and the directory a scheduled gate is re-checked in, so a write ahead of the
/// refusal would have the next process to open that session run it somewhere the user never asked
/// for, on the strength of a request Meka declined.
///
/// The refusal used here is the profile leaving `config.toml`, moved by a second connection to the
/// store, which is what `an_acp_scheduled_fire_refuses_a_profile_the_row_no_longer_names` uses for
/// the same reason: it is the one refusal of an opening a test can produce without a credential.
///
/// `session/resume` is the sibling door and is exercised in the same run.
#[test]
fn an_acp_load_or_resume_refused_as_it_opens_leaves_the_workspace_alone() {
    for method in ["session/load", "session/resume"] {
        let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
        let session_id = harness.new_session();
        let closed = harness.close_session(&session_id);
        assert!(closed["result"].is_object(), "close must succeed: {closed}");

        let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
        let moved = connection
            .execute("UPDATE sessions SET profile = 'retired' WHERE id = ?1", [
                &session_id,
            ])
            .expect("repin the session");
        assert_eq!(moved, 1, "the repin matched no row");
        let cwd_before: Option<String> = connection
            .query_row(
                "SELECT working_directory FROM sessions WHERE id = ?1",
                [&session_id],
                |row| row.get(0),
            )
            .expect("read the recorded directory");
        drop(connection);

        // A directory that exists and differs from the session's, so a handler that got as far as
        // the write leaves a difference this test can see.
        let elsewhere = harness.config_dir().join("elsewhere");
        std::fs::create_dir_all(&elsewhere)
            .expect("create the directory the load would move it to");

        let refused = harness.request(
            method,
            serde_json::json!({
                "sessionId": session_id,
                "cwd": elsewhere.to_string_lossy(),
                "mcpServers": [],
            }),
        );
        assert!(
            refused.get("error").is_some(),
            "{method}: a profile the configuration no longer has must be refused: {refused}"
        );

        let connection = rusqlite::Connection::open(harness.database()).expect("reopen the store");
        let cwd_after: Option<String> = connection
            .query_row(
                "SELECT working_directory FROM sessions WHERE id = ?1",
                [&session_id],
                |row| row.get(0),
            )
            .expect("the row is still readable");
        assert_eq!(
            cwd_before,
            cwd_after,
            "{method}: refusing after the write is not an equivalent answer; the session was \
             repointed at {}",
            elsewhere.display()
        );
    }
}

/// A transient failure (`FailRetryable`) on the first attempt must be retried automatically:
/// `Agent::run_streaming` re-invokes `provider.stream()`, consuming the mock's next scripted round,
/// and the turn completes successfully with exactly the second round's content: no duplication,
/// no error surfaced to the client.
#[test]
fn acp_session_prompt_retries_transient_provider_error_then_succeeds() {
    let script = serde_json::json!([
        [{ "type": "fail_retryable", "message": "overloaded", "retry_after_secs": null }],
        [
            { "type": "text", "text": "recovered" },
            { "type": "message_end", "stop_reason": "end_turn" },
        ],
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");
    let (updates, response) = harness.collect_updates(&session_id, id);

    assert!(
        response.get("error").is_none(),
        "the retry must be invisible to the client; got error: {response}",
    );

    let text_chunks: Vec<&str> = updates
        .iter()
        .filter(|u| u["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|u| u["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(
        text_chunks,
        vec!["recovered"],
        "exactly one clean copy of the recovered round's text, no duplication from the failed \
         first attempt; updates: {updates:?}",
    );
}

/// `FailRetryable` repeated past `MAX_PROVIDER_RETRIES` must exhaust the retry budget and surface
/// the failure to the client as a normal JSON-RPC error, exactly like a non-retryable failure does.
#[test]
fn acp_session_prompt_exhausts_retries_then_surfaces_error() {
    // MAX_PROVIDER_RETRIES (2) retries + the initial attempt = 3 total attempts, all failing.
    let script = serde_json::json!([
        [{ "type": "fail_retryable", "message": "overloaded 1", "retry_after_secs": null }],
        [{ "type": "fail_retryable", "message": "overloaded 2", "retry_after_secs": null }],
        [{ "type": "fail_retryable", "message": "overloaded 3", "retry_after_secs": null }],
    ]);
    // The default backoff (1s + 2s = 3s of sleeping) plus process overhead is comfortably under
    // 15s, but give this one extra headroom since it's the slowest test in the suite by design.
    let mut harness = AcpTestHarness::builder()
        .config(ACP_INVALID_PARAMS_CONFIG)
        .script(script)
        .window(std::time::Duration::from_secs(25))
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");
    let response = harness.await_response(id);

    assert!(
        response.get("error").is_some(),
        "exhausted retries must surface as a JSON-RPC error; got: {response}",
    );
    let data = response["error"]["data"]
        .as_str()
        .unwrap_or_else(|| panic!("error.data must carry the detail string: {response}"));
    // The last attempt's message is what propagates.
    assert!(
        data.contains("overloaded 3"),
        "error.data should carry the final attempt's message; got: {data}",
    );
}

/// A non-retryable failure (`Fail`, mapping to a plain `MekaError::Provider`) must still fail
/// immediately with no backoff delay, which guards against over-broadening the retry
/// classification to errors that were never meant to retry.
#[test]
fn acp_session_prompt_plain_fail_is_not_retried() {
    let script = serde_json::json!([[{ "type": "fail", "message": "permanent failure" }]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");
    let started = std::time::Instant::now();
    let response = harness.await_response(id);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "a non-retryable failure must not incur any backoff delay; took {:?}",
        started.elapsed(),
    );
    assert!(
        response.get("error").is_some(),
        "plain Fail must still surface as a JSON-RPC error; got: {response}",
    );
    let data = response["error"]["data"]
        .as_str()
        .unwrap_or_else(|| panic!("error.data must carry the detail string: {response}"));
    assert!(
        data.contains("permanent failure"),
        "error.data should propagate the underlying provider error text; got: {data}",
    );
}

/// Once the editor has already shown text this attempt, a subsequent transient error in the SAME
/// round must NOT trigger a retry: retrying after the user has seen partial output would
/// duplicate/corrupt what's on screen. The mock's per-round-is-one-`stream()`-call model means a
/// `FailRetryable` after a `Text` event in the same round exercises exactly this: the driver sends
/// the text (setting `content_started`), then fails, and `run_streaming` must propagate the error
/// immediately instead of consuming a second round.
#[test]
fn acp_session_prompt_does_not_retry_once_content_shown() {
    let script = serde_json::json!([
        [
            { "type": "text", "text": "partial" },
            { "type": "fail_retryable", "message": "overloaded mid-stream", "retry_after_secs": null },
        ],
        [
            { "type": "text", "text": "should never be reached" },
            { "type": "message_end", "stop_reason": "end_turn" },
        ],
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");
    let (updates, response) = harness.collect_updates(&session_id, id);

    assert!(
        response.get("error").is_some(),
        "a transient error after content was shown must surface immediately, not retry; got: {response}",
    );
    let text_chunks: Vec<&str> = updates
        .iter()
        .filter(|u| u["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|u| u["params"]["update"]["content"]["text"].as_str())
        .collect();
    assert_eq!(
        text_chunks,
        vec!["partial"],
        "only the pre-failure text must appear; the second round must never be consumed: {updates:?}",
    );
}

/// An editor that answers an approval prompt with a JSON-RPC error is still connected: the call is
/// denied, the turn goes on to its end, and the next prompt it sends, on a session of its own, is
/// served.
#[test]
fn an_editor_s_error_answer_to_an_approval_denies_the_call_and_leaves_its_next_prompt_served() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
approvals = true
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            let path = work_dir_beside(config_dir).join("would-write.txt");
            serde_json::json!([
                [
                    { "type": "tool_use_start", "id": "call_write", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": path.to_str().unwrap(), "content": "hi" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "not written" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ],
                [
                    { "type": "text", "text": "hello again" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let target = harness.work_dir().join("would-write.txt");
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "write it");
    let (_updates, response) = harness.collect_updates_with_dispatch(&session_id, id, |value| {
        match value["method"].as_str() {
            Some("session/request_permission") => Some(jsonrpc_error(
                value["id"].clone(),
                "synthetic client error response",
            )),
            _ => None,
        }
    });
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert!(!target.exists(), "the denied write ran");

    let other = harness.new_session();
    let id = harness.prompt(&other, "hello");
    let (_updates, response) = harness.collect_updates(&other, id);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "a prompt after an error answer is served: {response}",
    );
}

// === fs/read_text_file line + limit =================================

/// With `[acp].client_filesystem` on, `file_read` asks the editor for the whole document even when
/// the model passed `start`/`end`, and windows what comes back locally.
///
/// Pushing the window down to `fs/read_text_file` looks tidier and costs two things. The freshness
/// stamp would record the slice rather than the document, so the next `file_edit` would compare a
/// slice against the whole buffer and refuse with a false "changed in the editor". And a response
/// of exactly the window's lines is indistinguishable from a file that ends there, so a truncated
/// read would be handed to the model with no notice.
#[test]
fn acp_fs_read_text_file_fetches_the_whole_document_and_windows_locally() {
    let on_disk_marker = "DO-NOT-READ-ME-FROM-DISK\n".repeat(100);
    let on_disk_marker_for_seed = on_disk_marker.clone();
    let config_toml = format!("{ACP_INVALID_PARAMS_CONFIG}\n[acp]\nclient_filesystem = true\n");
    let mut harness = AcpTestHarness::builder()
        .config(&config_toml)
        .capabilities(serde_json::json!({
            "fs": { "readTextFile": true, "writeTextFile": true }
        }))
        .pre_spawn(move |config_dir| {
            let target = fixture_beside(config_dir, "delegated-line-limit.txt");
            std::fs::write(&target, &on_disk_marker_for_seed).expect("write target");
            serde_json::json!([
                [
                    { "type": "text", "text": "reading partial..." },
                    { "type": "tool_use_start", "id": "call_read", "name": "file_read" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": target.to_string_lossy(), "start": 10, "end": 59 }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let target = harness.work_dir().join("delegated-line-limit.txt");
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "read partial");

    let mut saw_request = false;
    let mut observed_line = serde_json::Value::Null;
    let mut observed_limit = serde_json::Value::Null;
    let _ = harness.await_response_with_dispatch(id, |value| match value["method"].as_str() {
        Some("fs/read_text_file") => {
            saw_request = true;
            observed_line = value["params"]["line"].clone();
            observed_limit = value["params"]["limit"].clone();
            Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": value["id"].clone(),
                "result": { "content": "DELEGATED CONTENT FROM EDITOR" }
            }))
        }
        _ => None,
    });

    assert!(saw_request, "the read must still be delegated");
    assert!(
        observed_line.is_null(),
        "the window is applied locally, so no line is sent: {observed_line}",
    );
    assert!(
        observed_limit.is_null(),
        "the window is applied locally, so no limit is sent: {observed_limit}",
    );
    // On-disk file is untouched, proving the delegate path won.
    assert_eq!(
        std::fs::read_to_string(&target).expect("read on-disk"),
        on_disk_marker,
        "on-disk file content should be unchanged",
    );
}

// === V2 protocol conformance ========================================

/// `ContentBlock::ResourceLink` is part of the ACP baseline, so Meka flattens the link into a tag
/// the model can see rather than refusing it with `InvalidParams`.
#[test]
fn acp_session_prompt_accepts_resource_link_baseline() {
    let script = serde_json::json!([[
        { "type": "text", "text": "ack" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    // session/prompt with a resource_link block; assert no error.
    let id = harness.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [
                { "type": "text", "text": "describe this:" },
                {
                    "type": "resource_link",
                    "name": "README.md",
                    "uri": "file:///tmp/README.md",
                    "description": "project readme"
                }
            ]
        }),
    );
    let response = harness.await_response(id);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "resource_link content block must be accepted, not error: {response}",
    );
}

/// An embedded `resource` block (an @-mention's inlined contents) is accepted and flattened into a
/// `<resource>` tag, not rejected. Meka advertises `embeddedContext: true`.
#[test]
fn acp_session_prompt_accepts_embedded_resource() {
    let script = serde_json::json!([[
        { "type": "text", "text": "ack" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [
                { "type": "text", "text": "summarize:" },
                {
                    "type": "resource",
                    "resource": {
                        "uri": "file:///tmp/notes.txt",
                        "text": "the meeting notes",
                        "mimeType": "text/plain"
                    }
                }
            ]
        }),
    );
    let response = harness.await_response(id);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "embedded resource block must be accepted, not error: {response}",
    );
}

/// An `image` content block is accepted when the profile has vision on (the default), and the turn
/// runs to completion.
#[test]
fn acp_session_prompt_accepts_image_with_vision() {
    let script = serde_json::json!([[
        { "type": "text", "text": "i see it" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    // A 1x1 transparent PNG, base64-encoded, and it has to be a real one: Meka decodes every
    // attachment before forwarding it, so a hand-mangled PNG with a bad IDAT checksum would be
    // refused here rather than exercise the path.
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let id = harness.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [
                { "type": "text", "text": "what is this?" },
                { "type": "image", "data": png_b64, "mimeType": "image/png" }
            ]
        }),
    );
    let response = harness.await_response(id);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "image block must be accepted when vision is on: {response}",
    );
}

/// `session/cancel` yields a `Cancelled` stop reason even when the cancellation manifests as
/// a non-`Interrupted` provider error. Script a `Sleep` followed by a `Fail`; fire cancel during
/// the sleep; assert `stopReason: canceled` rather than the JSON-RPC error the `Fail` would
/// otherwise produce.
#[test]
fn acp_session_prompt_canceled_after_provider_error() {
    let script = serde_json::json!([[
        { "type": "text", "text": "starting..." },
        { "type": "sleep", "ms": 5000 },
        { "type": "fail", "message": "would-be internal error" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");

    // Wait for "starting..." to confirm the turn is parked in the sleep, then fire cancel.
    let barrier = Instant::now() + Duration::from_secs(3);
    let _ = read_until(&mut harness.reader, barrier, |line| {
        line.contains("starting...")
    });
    harness.cancel(&session_id);
    let response = harness.await_response(id);
    assert_eq!(
        response["result"]["stopReason"], "cancelled",
        "post-cancel error must surface as Cancelled, not internal_error: {response}",
    );
}

/// A `session/cancel` sent straight after a `session/prompt` stops that prompt.
///
/// The window `cancel_armed_through` exists for. `session/prompt` is spawned off the dispatch
/// loop while `session/cancel` is handled on it, so the cancel can reach the session before the
/// turn has published a token. Both interleavings must end the same way: whichever arrives first,
/// the turn the editor asked to stop is the turn that stops.
#[test]
fn acp_a_cancel_sent_straight_after_a_prompt_stops_it() {
    // First turn completes, so the second is dispatched with no turn running and nothing in the
    // cell, which is the state the race needs. The sleep is long enough that the turn cannot
    // finish on its own.
    let script = serde_json::json!([
        [
            { "type": "text", "text": "first done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "second starting..." },
            { "type": "sleep", "ms": 5000 },
            { "type": "text", "text": "second done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();

    let id_1 = harness.prompt(&session_id, "first");
    let response_1 = harness.await_response(id_1);
    assert_eq!(response_1["result"]["stopReason"], "end_turn");

    // Fired back to back with no wait between them, so the cancel is dispatched while the prompt
    // is still on its way to its handler.
    let id_2 = harness.prompt(&session_id, "second");
    harness.cancel(&session_id);
    let response_2 = harness.await_response(id_2);
    assert_eq!(
        response_2["result"]["stopReason"], "cancelled",
        "a cancel racing its own prompt must still stop it: {response_2}",
    );
}

/// Canceling a turn that is actually running must leave the next one alone: a cancel a live turn
/// consumed has already done its work.
#[test]
fn acp_canceling_a_running_turn_leaves_the_next_one_alone() {
    // First turn sleeps so the cancel lands mid-flight. Second turn is short: it must run.
    let script = serde_json::json!([
        [
            { "type": "text", "text": "first starting..." },
            { "type": "sleep", "ms": 5000 },
            { "type": "text", "text": "first done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "second done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();

    // Cancel only once the turn is provably streaming, so this tests the in-flight door rather
    // than racing the between-turns one it is meant to be distinguished from. The wait ends at
    // the first token, so a wide barrier costs nothing on a fast runner and everything is lost
    // without it on a slow one, which Windows CI can be.
    let id_1 = harness.prompt(&session_id, "first");
    let barrier = Instant::now() + Duration::from_secs(10);
    let started = read_until(&mut harness.reader, barrier, |line| {
        line.contains("first starting...")
    });
    assert!(
        started
            .iter()
            .any(|line| line.contains("first starting...")),
        "first turn never began streaming",
    );
    harness.cancel(&session_id);
    let response_1 = harness.await_response(id_1);
    assert_eq!(response_1["result"]["stopReason"], "cancelled");

    let id_2 = harness.prompt(&session_id, "second");
    let response_2 = harness.await_response(id_2);
    assert_eq!(
        response_2["result"]["stopReason"], "end_turn",
        "a cancel the previous turn consumed must not carry into the next prompt: {response_2}",
    );
}

/// A cancel with no prompt on its way is spent on nothing, not saved for a later one.
///
/// A cancel is for a prompt the editor has already sent, so a stop with nothing pending has
/// nothing to stop. Canceling twice is the way a user reaches this without meaning to: the second
/// click lands after the turn resolved, and keeping it would kill whatever they type next.
#[test]
fn acp_a_cancel_with_nothing_pending_does_not_touch_a_later_prompt() {
    let script = serde_json::json!([
        [
            { "type": "text", "text": "first starting..." },
            { "type": "sleep", "ms": 5000 },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "second done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();

    let id_1 = harness.prompt(&session_id, "first");
    let barrier = Instant::now() + Duration::from_secs(3);
    let started = read_until(&mut harness.reader, barrier, |line| {
        line.contains("first starting...")
    });
    assert!(
        started
            .iter()
            .any(|line| line.contains("first starting...")),
        "first turn never began streaming",
    );
    harness.cancel(&session_id);
    assert_eq!(
        harness.await_response(id_1)["result"]["stopReason"],
        "cancelled"
    );

    // The second stop, now that the turn it would have interrupted is already resolved.
    harness.cancel(&session_id);
    let next = harness.prompt(&session_id, "second");
    let response = harness.await_response(next);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "a stop with nothing to stop must not be saved for the next prompt: {response}",
    );
}

/// A prompt refused before it runs still spends the cancel sent for it.
///
/// A cancel belongs to one prompt. Kept, it would be spent on the next prompt instead: the
/// editor's stop would kill a turn the user typed afterwards.
#[test]
fn acp_a_refused_prompt_spends_the_cancel_latched_for_it() {
    let script = serde_json::json!([[
        { "type": "text", "text": "ran" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();

    // Fired without waiting, then canceled straight away, so the cancel is handled while this
    // prompt is still on its way. The `audio` block is then refused during content validation,
    // before any turn starts.
    let refused_id = harness.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [{ "type": "audio", "data": "AAAA", "mimeType": "audio/wav" }],
        }),
    );
    harness.cancel(&session_id);
    let refused = harness.await_response(refused_id);
    assert!(
        refused["error"].is_object(),
        "an audio block must be refused: {refused}",
    );

    let next = harness.prompt(&session_id, "after the refusal");
    let response = harness.await_response(next);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "a refused prompt must not leave its cancel for the next one: {response}",
    );
}

/// A cancel armed for a prompt that is then refused is not handed to a prompt sent after it.
///
/// A client that pipelines is the only way to reach this, but it is reachable: the refused prompt
/// leaves the arming set, and the prompt behind it in the queue spends it. The sequence number is
/// what separates them, so the second prompt must run even though the first never consumed its own
/// cancel.
///
/// Repeated because one pass is not reliably the case under test. The arming only happens if the
/// cancel is dequeued before the refused prompt's own turn reaches the check that refuses it, and
/// the two orderings are externally identical, so a single pass silently tests nothing about one
/// time in ten. Measured at 45 of 50 without the guard; over ten passes an escape needs every
/// one of them to fall the same way.
#[test]
fn acp_a_refused_prompt_does_not_hand_its_cancel_to_the_next_one() {
    let turn = serde_json::json!([
        { "type": "text", "text": "the queued prompt ran" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]);
    const PASSES: usize = 10;
    let script = serde_json::Value::Array(vec![turn; PASSES]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();

    for pass in 0..PASSES {
        // All three written back to back with no waiting, so the dispatch loop takes them in
        // order: the refused prompt is counted, the cancel is armed through it, and only then is
        // the queued prompt dispatched. Whitespace-only text is refused well after that, past an
        // await.
        let refused_id = harness.send_request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "   " }],
            }),
        );
        harness.cancel(&session_id);
        let queued_id = harness.prompt(&session_id, "queued behind the refusal");

        let refused = harness.await_response(refused_id);
        assert!(
            refused["error"].is_object(),
            "pass {pass}: a whitespace-only prompt must be refused: {refused}",
        );
        let queued = harness.await_response(queued_id);
        assert_eq!(
            queued["result"]["stopReason"], "end_turn",
            "pass {pass}: a cancel armed before this prompt existed must not stop it: {queued}",
        );
    }
}

/// `session/set_mode` does not wait behind the turn: a mid-turn level change takes effect without
/// waiting for the turn to finish.
#[test]
fn acp_session_set_mode_during_long_prompt_does_not_block() {
    let script = serde_json::json!([[
        { "type": "text", "text": "running..." },
        { "type": "sleep", "ms": 2000 },
        { "type": "text", "text": "done" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    const CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::spawn(CONFIG, Some(script));
    let session_id = harness.new_session();
    let prompt_id = harness.prompt(&session_id, "go");

    // Wait for the turn to start streaming before firing set_mode.
    let barrier = Instant::now() + Duration::from_secs(3);
    let _ = read_until(&mut harness.reader, barrier, |line| {
        line.contains("running...")
    });

    // set_mode while the turn is mid-sleep must return promptly (well under the sleep's 2s).
    let start = Instant::now();
    let set_response = harness.set_mode(&session_id, "unrestricted");
    let elapsed = start.elapsed();
    assert!(
        set_response["result"].is_object(),
        "set_mode must succeed mid-turn: {set_response}",
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "set_mode must not wait for the turn; took {elapsed:?}",
    );

    let prompt_response = harness.await_response(prompt_id);
    assert_eq!(prompt_response["result"]["stopReason"], "end_turn");
}

/// `session/cancel` during an approval prompt resolves the turn promptly. Without the race against
/// the cancellation token, the agent hangs inside `request_permission` until the client answers.
#[test]
fn acp_session_request_permission_canceled_by_session_cancel() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
approvals = true
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            let target = work_dir_beside(config_dir).join("doomed.txt");
            serde_json::json!([[
                { "type": "text", "text": "writing..." },
                { "type": "tool_use_start", "id": "call_w", "name": "file_write" },
                {
                    "type": "tool_use_end",
                    "input": { "path": target.to_str().unwrap(), "content": "x" }
                },
                { "type": "message_end", "stop_reason": "tool_use" }
            ]])
        })
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "write");

    // Watch for the permission request to fire, then cancel without answering. The turn should
    // resolve `cancelled`.
    let sid_clone = session_id.clone();
    let mut saw_permission = false;
    let mut cancel_fired = false;
    let needle = format!("\"id\":{id}");
    let mut response: Option<serde_json::Value> = None;
    let deadline = Instant::now() + harness.window;
    while Instant::now() < deadline {
        let mut line = String::new();
        if harness.reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if value["method"] == "session/request_permission" {
            saw_permission = true;
            if !cancel_fired {
                let cancel_notif = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": sid_clone }
                });
                writeln!(harness.stdin, "{cancel_notif}").expect("write cancel");
                cancel_fired = true;
            }
        }
        if line.contains(&needle) && response_matches(&line, &needle) {
            response = Some(value);
            break;
        }
    }
    let response = response.unwrap_or_else(|| panic!("no prompt response"));
    assert!(saw_permission, "permission request must have fired");
    assert_eq!(
        response["result"]["stopReason"], "cancelled",
        "cancel during request_permission must resolve as Cancelled: {response}",
    );
}

/// Concurrent same-session prompt rejection. Two `session/prompt`s on the same `sessionId`: the
/// first stalls, the second must return `InvalidParams "session already has a prompt in flight"`
/// while the first still resolves normally.
#[test]
fn acp_session_prompt_rejects_concurrent_prompt_same_session() {
    let script = serde_json::json!([[
        { "type": "text", "text": "stalling" },
        { "type": "sleep", "ms": 2000 },
        { "type": "text", "text": "done" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id_a = harness.prompt(&session_id, "first");

    // Wait until A is mid-sleep, then fire B.
    let barrier = Instant::now() + Duration::from_secs(3);
    let _ = read_until(&mut harness.reader, barrier, |line| {
        line.contains("stalling")
    });

    let id_b = harness.prompt(&session_id, "second");
    let response_b = harness.await_response(id_b);
    assert_invalid_params(&response_b, "second concurrent prompt");

    // A still completes normally.
    let response_a = harness.await_response(id_a);
    assert_eq!(response_a["result"]["stopReason"], "end_turn");
}

/// Refusal stop reason: Claude `stop_reason: "refusal"` is mapped to `MockStopReason::Refusal` and
/// surfaces as the spec's `refusal` stop reason in the response.
#[test]
fn acp_session_prompt_refusal_stop_reason() {
    let script = serde_json::json!([[
        { "type": "text", "text": "I cannot help with that." },
        { "type": "message_end", "stop_reason": "refusal" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "do something disallowed");
    let response = harness.await_response(id);
    assert_eq!(
        response["result"]["stopReason"], "refusal",
        "refusal stop_reason must surface as ACP `refusal`: {response}",
    );
}

/// An *empty* refusal: Claude streams `stop_reason: "refusal"` with no body (as fable-5 does after
/// a search surfaces disallowed content). The turn stops as a refusal, and nothing streams as the
/// model's words, since the model wrote none.
#[test]
fn acp_empty_refusal_stops_as_a_refusal_and_streams_no_words() {
    let script = serde_json::json!([[
        { "type": "message_end", "stop_reason": "refusal" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "trigger an empty refusal");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(
        response["result"]["stopReason"], "refusal",
        "empty refusal must still surface as ACP `refusal`: {response}",
    );
    assert!(
        !updates
            .iter()
            .any(|value| value["params"]["update"]["sessionUpdate"] == "agent_message_chunk"),
        "an empty refusal has no words to relay; updates: {updates:?}",
    );
}

/// A refusal its provider explained tells the editor why: the provider's sentence as a warning
/// `notice` for a client that advertised `session.notices`, none of it as the model's words, and
/// the prompt still answers `refusal`.
#[test]
fn acp_tells_what_the_provider_said_of_a_refusal_as_a_warning_notice() {
    let script = serde_json::json!([[
        { "type": "explanation", "text": "Safeguards flagged this message." },
        { "type": "message_end", "stop_reason": "refusal" }
    ]]);
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        ACP_INVALID_PARAMS_CONFIG,
        Some(script),
        serde_json::json!({"session": {"notices": {}}}),
    );
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "do something disallowed");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "refusal", "{response}");
    let notices: Vec<&serde_json::Value> = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "notice")
        .collect();
    assert_eq!(notices.len(), 1, "{updates:?}");
    assert_eq!(notices[0]["severity"], "warning");
    assert_eq!(notices[0]["title"], "Safeguards flagged this message.");
    assert!(
        !updates
            .iter()
            .any(|value| value["params"]["update"]["sessionUpdate"] == "agent_message_chunk"),
        "the provider's words are not the model's: {updates:?}",
    );
}

/// Tool calls must run off the *presence* of `tool_use` blocks, not the reported stop
/// reason. Providers mislabel it - OpenAI Codex reports `completed` for a tool turn, and Claude
/// occasionally reports `end_turn` with `tool_use` present. Here the mock emits a complete
/// `file_read` call but ends the turn with `stop_reason: "end_turn"`; Meka must still execute the
/// tool (and the turn completes normally) instead of orphaning the call and breaking the next
/// request.
#[test]
fn acp_tool_calls_execute_despite_non_tool_use_stop_reason() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            // In the work directory beside the config dir: `file_read` refuses Meka's own
            // directory below `unrestricted`.
            let target = fixture_beside(config_dir, "target.txt");
            std::fs::write(&target, "hello from mock test\n").expect("write target");
            serde_json::json!([
                [
                    { "type": "text", "text": "reading the file...\n" },
                    { "type": "tool_use_start", "id": "call_1", "name": "file_read" },
                    { "type": "tool_use_end", "input": { "path": target.to_str().unwrap() } },
                    // A complete tool call whose stop reason is not "tool_use".
                    { "type": "message_end", "stop_reason": "end_turn" }
                ],
                [
                    { "type": "text", "text": "done!" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "read the target file");
    let (updates, response) = harness.collect_updates(&session_id, id);

    // The tool must have executed despite the end_turn stop reason.
    assert!(
        updates.iter().any(|value| {
            let update = &value["params"]["update"];
            update["sessionUpdate"] == "tool_call_update" && update["status"] == "completed"
        }),
        "tool must execute even with a non-tool_use stop reason; updates: {updates:?}",
    );
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "turn should complete normally after the tool round; full response: {response}",
    );
}

/// The capability is the switch that makes a multi-root client send anything at all: Zed reads
/// `sessionCapabilities.additionalDirectories` and, when it's absent, silently drops every
/// workspace folder but the first before it ever reaches Meka.
#[test]
fn acp_advertises_additional_directories_capability() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    let response = harness.request("initialize", serde_json::json!({ "protocolVersion": 1 }));
    assert!(
        response["result"]["agentCapabilities"]["sessionCapabilities"]["additionalDirectories"]
            .is_object(),
        "expected additionalDirectories to be advertised; got: {response}",
    );
}

/// A session created with extra roots reports them back on `session/list`, in the canonical
/// spelling each is recorded in, which is what a client rebuilds its workspace from when picking a
/// session out of history.
#[test]
fn acp_session_new_accepts_and_reports_additional_directories() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    harness.request("initialize", serde_json::json!({ "protocolVersion": 1 }));

    let cwd = harness.work_dir();
    // Beside the working directory, not under Meka's own config directory, which no root may be.
    let extra = harness.install.root().join("shared");
    std::fs::create_dir_all(&extra).expect("mkdir extra root");

    let response = harness.request(
        "session/new",
        serde_json::json!({
            "cwd": cwd,
            "mcpServers": [],
            "additionalDirectories": [extra],
        }),
    );
    let session_id = response["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("session/new failed: {response}"))
        .to_string();

    let listed = harness.request("session/list", serde_json::json!({}));
    let sessions = listed["result"]["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("session/list failed: {listed}"));
    let row = sessions
        .iter()
        .find(|row| row["sessionId"] == session_id.as_str())
        .unwrap_or_else(|| panic!("session not listed: {listed}"));
    assert_eq!(
        row["additionalDirectories"],
        serde_json::json!([meka_base::workspace::canonical_for_test(&extra)]),
        "session/list must report the roots the session was opened with; got: {row}",
    );
}

/// Every ACP door takes `cwd` through the one acceptor: a file is refused as `InvalidParams`
/// before a row exists, and a directory named through a symlink is recorded as the directory
/// itself, the spelling `/cd` and `POST /v1/sessions` record too.
#[test]
fn acp_session_new_accepts_a_cwd_only_as_an_existing_directory_spelled_canonically() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    harness.request("initialize", serde_json::json!({ "protocolVersion": 1 }));

    let file = harness.config_dir().join("not-a-directory");
    std::fs::write(&file, b"x").expect("write the file");
    let refused = harness.request(
        "session/new",
        serde_json::json!({ "cwd": file, "mcpServers": [] }),
    );
    assert_invalid_params(&refused, "session/new on a file");
    assert!(
        refused["error"]["data"]
            .as_str()
            .is_some_and(|detail| detail.contains("not a directory")),
        "the refusal names the rule: {refused}"
    );
    let store = rusqlite::Connection::open(harness.database()).expect("open the store");
    let rows: i64 = store
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .expect("count the rows");
    assert_eq!(rows, 0, "a refused cwd leaves no row behind");
    drop(store);

    #[cfg(unix)]
    {
        let real = harness.config_dir().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        let link = harness.config_dir().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let created = harness.request(
            "session/new",
            serde_json::json!({ "cwd": link, "mcpServers": [] }),
        );
        let session_id = created["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("session/new failed: {created}"))
            .to_string();
        let store = rusqlite::Connection::open(harness.database()).expect("open the store");
        let recorded: String = store
            .query_row(
                "SELECT working_directory FROM sessions WHERE id = ?1",
                [&session_id],
                |row| row.get(0),
            )
            .expect("read the row");
        assert_eq!(
            std::path::PathBuf::from(recorded),
            std::fs::canonicalize(&real).expect("canonical"),
            "the row records the directory, not the link"
        );
    }
}

/// The spec requires absolute paths, and Meka has no defensible base to resolve a relative one
/// against: joining to `cwd` would invent a root the client never named.
#[test]
fn acp_session_new_rejects_relative_additional_directory() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    harness.request("initialize", serde_json::json!({ "protocolVersion": 1 }));

    let response = harness.request(
        "session/new",
        serde_json::json!({
            "cwd": harness.config_dir(),
            "mcpServers": [],
            "additionalDirectories": ["relative/path"],
        }),
    );
    assert_eq!(
        response["error"]["code"], -32602,
        "expected invalid_params; got: {response}",
    );
}

#[test]
fn acp_advertises_fork_capability() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    let response = harness.request("initialize", serde_json::json!({ "protocolVersion": 1 }));
    assert!(
        response["result"]["agentCapabilities"]["sessionCapabilities"]["fork"].is_object(),
        "expected fork to be advertised; got: {response}",
    );
}

/// `session/fork` refuses a sub-agent's id, and says so as a caller error before copying anything.
///
/// A fork of a sub-agent is a sibling under the same parent (`Store::fork_session_locked`), so
/// the copy would be a sub-agent's too, which no opening takes. Refused only as the copy opened,
/// the answer would be useless to a client: an `InternalError` -- for something the caller got
/// wrong -- naming the *copy's* id, which the client has never seen and which is deleted again. The
/// HTTP door answers 422 up front for the same reason; this is its sibling.
///
/// The worker id comes from the store rather than from a listing, because ACP's `session/list`
/// shows root sessions and a client holding a sub-agent id got it some other way.
#[test]
fn acp_session_fork_refuses_a_sub_agent_before_copying_it() {
    let spawn_round = [
        serde_json::json!({ "type": "tool_use_start", "id": "t1", "name": "agent_spawn" }),
        serde_json::json!({ "type": "tool_use_end", "input": {"prompt": "count", "permission": "read"} }),
        serde_json::json!({ "type": "message_end", "stop_reason": "tool_use" }),
    ];
    let plain = [
        serde_json::json!({ "type": "text", "text": "ok" }),
        serde_json::json!({ "type": "message_end", "stop_reason": "end_turn" }),
    ];
    // The parent's spawning turn, the worker's own reply, then the parent's closing text.
    let script = serde_json::json!([spawn_round, plain, plain]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let source_id = harness.new_session();
    let id = harness.prompt(&source_id, "spawn a worker");
    harness.collect_updates(&source_id, id);

    let store = rusqlite::Connection::open(harness.database()).expect("open the store");
    let worker: String = store
        .query_row(
            "SELECT id FROM sessions WHERE parent_session_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .expect("the spawn should have left exactly one worker row");
    let before: i64 = store
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .expect("count");
    drop(store);

    let refused = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": worker,
            "cwd": harness.config_dir(),
            "mcpServers": [],
        }),
    );
    assert_invalid_params(&refused, "session/fork on a sub-agent");
    // `data`, not `message`: `invalid_params_error` puts the sentence there and leaves `message`
    // as the protocol's fixed "Invalid params".
    let detail = refused["error"]["data"].as_str().unwrap_or_default();
    assert!(
        detail.contains(&worker) && detail.contains("agent_followup"),
        "the refusal must name the id the client sent and the door that can continue it: {refused}"
    );

    let store = rusqlite::Connection::open(harness.database()).expect("reopen the store");
    let after: i64 = store
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .expect("count");
    assert_eq!(
        before, after,
        "refusing before the copy is the point; a rolled-back copy is a worse answer, not an \
         equivalent one"
    );
}

/// `session/load` refuses a sub-agent before it locks or writes its row.
///
/// The sibling of the `session/fork` test above, and the door that most needs one: `session/load`
/// is the method editors actually call, so a guard on `session/resume` alone would leave it every
/// side effect.
///
/// Asserts the write, not only the refusal. A load that went on to open the sub-agent's session
/// would by then have taken its file lock, rewritten `cwd`, retired the background work its parent
/// left running and replaced its roots, and would answer `-32603 Internal error` for something the
/// caller got wrong. `cwd` is the one a test can see
/// cheaply, and it is not cosmetic: at `workspace` it is the writable boundary, and it is the
/// directory a scheduled gate is re-checked in.
#[test]
fn acp_session_load_refuses_a_sub_agent_before_touching_its_row() {
    let spawn_round = [
        serde_json::json!({ "type": "tool_use_start", "id": "t1", "name": "agent_spawn" }),
        serde_json::json!({ "type": "tool_use_end", "input": {"prompt": "count", "permission": "read"} }),
        serde_json::json!({ "type": "message_end", "stop_reason": "tool_use" }),
    ];
    let plain = [
        serde_json::json!({ "type": "text", "text": "ok" }),
        serde_json::json!({ "type": "message_end", "stop_reason": "end_turn" }),
    ];
    let script = serde_json::json!([spawn_round, plain, plain]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let source_id = harness.new_session();
    let id = harness.prompt(&source_id, "spawn a worker");
    harness.collect_updates(&source_id, id);

    let store = rusqlite::Connection::open(harness.database()).expect("open the store");
    let (worker, cwd_before): (String, Option<String>) = store
        .query_row(
            "SELECT id, working_directory FROM sessions WHERE parent_session_id IS NOT NULL",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the spawn should have left exactly one worker row");
    drop(store);

    // A directory that exists and differs from the worker's, so a handler that got as far as the
    // `cwd` write would leave a difference this test can see.
    let elsewhere = harness.config_dir().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).expect("create the directory the load would move it to");

    let refused = harness.request(
        "session/load",
        serde_json::json!({
            "sessionId": worker,
            "cwd": elsewhere.to_string_lossy(),
            "mcpServers": [],
        }),
    );
    assert_invalid_params(&refused, "session/load on a sub-agent");
    let detail = refused["error"]["data"].as_str().unwrap_or_default();
    assert!(
        detail.contains(&worker) && detail.contains("agent_followup"),
        "the refusal must name the id the client sent and the door that can continue it: {refused}"
    );

    let store = rusqlite::Connection::open(harness.database()).expect("reopen the store");
    let cwd_after: Option<String> = store
        .query_row(
            "SELECT working_directory FROM sessions WHERE id = ?1",
            [&worker],
            |row| row.get(0),
        )
        .expect("the worker row is still readable");
    assert_eq!(
        cwd_before, cwd_after,
        "refusing before the write is the point; a refusal that has already moved the session is \
         not an equivalent answer"
    );
}

/// `session/fork` mints a new session carrying the source's conversation, and leaves the source
/// open: both are addressable afterwards.
#[test]
fn acp_session_fork_creates_a_usable_copy() {
    let turn = [
        serde_json::json!({ "type": "text", "text": "ok" }),
        serde_json::json!({ "type": "message_end", "stop_reason": "end_turn" }),
    ];
    // One script entry per prompt: seed the source, then a turn on the fork, then one on the
    // source to prove forking left it usable.
    let script = serde_json::json!([turn, turn, turn]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let source_id = harness.new_session();
    let id = harness.prompt(&source_id, "hello");
    harness.collect_updates(&source_id, id);

    let forked = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": source_id,
            "cwd": harness.config_dir(),
            "mcpServers": [],
        }),
    );
    let fork_id = forked["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("session/fork failed: {forked}"))
        .to_string();
    assert_ne!(fork_id, source_id, "the fork is a distinct session");

    // The title is derived from the first user message, so matching titles mean the source's
    // conversation actually came across rather than the fork starting empty.
    let listed = harness.request("session/list", serde_json::json!({}));
    let sessions = listed["result"]["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("session/list failed: {listed}"));
    let title_of = |wanted: &str| -> serde_json::Value {
        sessions
            .iter()
            .find(|row| row["sessionId"] == wanted)
            .unwrap_or_else(|| panic!("session {wanted} not listed: {listed}"))["title"]
            .clone()
    };
    assert_eq!(title_of(&fork_id), serde_json::json!("hello"));
    assert_eq!(title_of(&fork_id), title_of(&source_id));

    // The copy is immediately promptable, which is only true if its conversation loaded cleanly.
    let id = harness.prompt(&fork_id, "again");
    let (_updates, response) = harness.collect_updates(&fork_id, id);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "the forked session must accept a prompt; got: {response}",
    );

    // Forking does not close the source.
    let id = harness.prompt(&source_id, "still here");
    let (_updates, response) = harness.collect_updates(&source_id, id);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "forking must leave the source session usable; got: {response}",
    );
}

/// ACP models fork as a session-*creation* request, so the workspace comes from the request rather
/// than the source. The source here has no extra roots, so the fork reporting one proves the
/// request's list was applied instead of inherited.
#[test]
fn acp_session_fork_applies_the_requests_additional_directories() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    harness.request("initialize", serde_json::json!({ "protocolVersion": 1 }));

    let cwd = harness.config_dir();
    // Beside the config directory, not under it: Meka's own directory is no root.
    let extra = harness.install.root().join("shared");
    std::fs::create_dir_all(&extra).expect("mkdir extra root");

    let response = harness.request(
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
    );
    let source_id = response["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("session/new failed: {response}"))
        .to_string();

    let forked = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": source_id,
            "cwd": cwd,
            "mcpServers": [],
            "additionalDirectories": [extra],
        }),
    );
    let fork_id = forked["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("session/fork failed: {forked}"))
        .to_string();

    let listed = harness.request("session/list", serde_json::json!({}));
    let sessions = listed["result"]["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("session/list failed: {listed}"));
    let row_of = |wanted: &str| {
        sessions
            .iter()
            .find(|row| row["sessionId"] == wanted)
            .unwrap_or_else(|| panic!("session {wanted} not listed: {listed}"))
    };
    assert_eq!(
        row_of(&fork_id)["additionalDirectories"],
        serde_json::json!([meka_base::workspace::canonical_for_test(&extra)]),
        "the fork must carry the roots the request named; got: {}",
        row_of(&fork_id),
    );
    assert!(
        row_of(&source_id)["additionalDirectories"].is_null(),
        "and must not write them back onto the source; got: {}",
        row_of(&source_id),
    );
}

/// The realistic client flow: pick a session out of `session/list` and branch from it without
/// opening it first. Fork reads the database, so the source never has to be in the active map --
/// and forking must not implicitly adopt it either, or the client would be left holding a session
/// it never asked to open (and its on-disk lock).
#[test]
fn acp_session_fork_works_on_a_session_that_was_never_loaded() {
    let turn = [
        serde_json::json!({ "type": "text", "text": "ok" }),
        serde_json::json!({ "type": "message_end", "stop_reason": "end_turn" }),
    ];
    let script = serde_json::json!([turn, turn]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));

    // Seed a session, then close it so only its persisted row remains.
    let source_id = harness.new_session();
    let id = harness.prompt(&source_id, "seed");
    harness.collect_updates(&source_id, id);
    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": source_id }),
    );
    assert!(closed["error"].is_null(), "session/close failed: {closed}");

    let forked = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": source_id,
            "cwd": harness.config_dir(),
            "mcpServers": [],
        }),
    );
    let fork_id = forked["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("forking an unloaded session failed: {forked}"))
        .to_string();

    // The fork is live...
    let id = harness.prompt(&fork_id, "go");
    let (_updates, response) = harness.collect_updates(&fork_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn");

    // ...and the source stayed closed rather than being silently adopted: a load of a session the
    // editor has open is refused as already loaded.
    let loaded = harness.request(
        "session/load",
        serde_json::json!({
            "sessionId": source_id,
            "cwd": harness.work_dir(),
            "mcpServers": [],
        }),
    );
    assert!(
        loaded["result"].is_object(),
        "forking must not adopt the source session; got: {loaded}",
    );
}

#[test]
fn acp_session_fork_rejects_bad_input() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    harness.request("initialize", serde_json::json!({ "protocolVersion": 1 }));

    let cwd = harness.config_dir();
    let response = harness.request(
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
    );
    let source_id = response["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("session/new failed: {response}"))
        .to_string();

    let unknown = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": "9f1d4c2e-0000-4000-8000-000000000000",
            "cwd": cwd,
            "mcpServers": [],
        }),
    );
    assert_eq!(
        unknown["error"]["code"], -32602,
        "an unknown source must be invalid_params; got: {unknown}",
    );

    let relative_root = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": source_id,
            "cwd": cwd,
            "mcpServers": [],
            "additionalDirectories": ["relative/path"],
        }),
    );
    assert_eq!(
        relative_root["error"]["code"], -32602,
        "expected invalid_params for a relative additional root; got: {relative_root}",
    );
}

const ACP_SCHEDULE_CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "unrestricted"
enabled = ["read", "unrestricted"]

[schedule]
poll_interval = "1s"
"#;

/// A schedule fires in an ACP session and its turn reaches the editor unsolicited: no
/// `session/prompt` is outstanding when the notifications arrive.
///
/// This is the property the whole ACP host rests on. Zed's `handle_session_notification` dispatches
/// on session id with no in-flight-prompt check, so an agent-initiated turn renders; if that ever
/// stopped being true the feature would run invisibly, and this test is what would notice.
#[test]
fn acp_schedule_fires_without_a_prompt() {
    let script = serde_json::json!([
        // Turn 1: the agent schedules a one-shot two seconds out.
        [
            { "type": "tool_use_start", "id": "call_sched", "name": "schedule_create" },
            { "type": "tool_use_end", "input": {
                "prompt": "ACP_DELIVERED_MARKER",
                "at": "2s"
            }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "scheduled" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        // Turn 2 is the fire. Nothing on the client side asks for it.
        [
            { "type": "text", "text": "ACP_SCHEDULED_REPLY" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::builder()
        .config(ACP_SCHEDULE_CONFIG)
        .script(script)
        .window(Duration::from_secs(45))
        .build();

    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "remind me in two seconds");
    let (_updates, _response) = harness.collect_updates(&session_id, id);

    // Nothing is outstanding now: the prompt above has been answered. Anything that arrives from
    // here is agent-initiated. Wait for the scheduled turn to have written its reply rather than
    // a fixed span past the schedule's due time: the reply's notifications are sent before the row
    // is written, so once the row exists they are already queued ahead of the `session/list` the
    // drain below terminates on.
    let replied_by = Instant::now() + Duration::from_secs(45);
    loop {
        let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
        let replies: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE session_id = ?1 AND kind = 'assistant' \
                 AND content LIKE '%ACP_SCHEDULED_REPLY%'",
                rusqlite::params![&session_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if replies > 0 {
            break;
        }
        assert!(
            Instant::now() < replied_by,
            "the schedule never fired, or its reply was never written"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let updates = harness.drain_unsolicited_updates(&session_id);

    let text_of = |kind: &str| -> String {
        updates
            .iter()
            .map(|update| &update["params"]["update"])
            .filter(|update| update["sessionUpdate"] == kind)
            .filter_map(|update| update["content"]["text"].as_str())
            .collect::<Vec<_>>()
            .join("")
    };

    // The prompt is shown as a user message, so the transcript explains the reply rather than
    // presenting an answer to a question the editor never saw asked.
    let user_text = text_of("user_message_chunk");
    assert!(
        user_text.contains("ACP_DELIVERED_MARKER"),
        "the schedule's prompt must be pushed as a user message; updates were:\n{updates:#?}",
    );
    assert!(
        user_text.contains("Schedule"),
        "and it must be marked as scheduled; updates were:\n{updates:#?}",
    );

    let agent_text = text_of("agent_message_chunk");
    assert!(
        agent_text.contains("ACP_SCHEDULED_REPLY"),
        "the agent's reply to the scheduled turn must reach the client; updates were:\n{updates:#?}",
    );
}

/// A scheduled turn has no `session/prompt` response to carry its outcome, so when it fails the
/// editor would otherwise show the schedule's prompt and nothing under it. The failure is said as a
/// `[Meka warn]` chunk naming the schedule, the way the screen shows it and `meka serve` posts a
/// `turn.failed` webhook.
#[test]
fn acp_reports_a_failed_scheduled_turn_as_a_warn_notice() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_sched", "name": "schedule_create" },
            { "type": "tool_use_end", "input": {
                "prompt": "ACP_DELIVERED_MARKER",
                "at": "2s"
            }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "scheduled" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        // The fire: the provider is down for it.
        [
            { "type": "fail", "message": "ACP_PROVIDER_DOWN" }
        ]
    ]);
    let mut harness = AcpTestHarness::builder()
        .config(ACP_SCHEDULE_CONFIG)
        .script(script)
        .window(Duration::from_secs(45))
        .build();

    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "remind me in two seconds");
    let (_updates, _response) = harness.collect_updates(&session_id, id);

    // Nothing is outstanding now; whatever arrives is the fire's doing. Drained until the failure
    // notice shows, rather than after a fixed wait past the due time.
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut chunks: Vec<String> = Vec::new();
    loop {
        chunks.extend(
            harness
                .drain_unsolicited_updates(&session_id)
                .iter()
                .map(|update| &update["params"]["update"])
                .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
                .filter_map(|update| update["content"]["text"].as_str())
                .map(str::to_string),
        );
        if chunks.iter().any(|chunk| chunk.starts_with("[Meka warn]")) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the failed fire was never reported to the editor; chunks were:\n{chunks:#?}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let notice = chunks
        .iter()
        .find(|chunk| chunk.starts_with("[Meka warn]"))
        .expect("checked by the loop");
    assert!(
        notice.contains("Schedule") && notice.contains("failed"),
        "the notice must say which turn failed: {notice}"
    );
    assert!(
        notice.contains("ACP_PROVIDER_DOWN"),
        "and carry the error, not only that there was one: {notice}"
    );
}

/// The notice for a failed fire says what a request would have been told, and no more: with
/// `relay_provider_errors` off, the upstream's own words stay in the log, on this door as on the
/// prompt door. A notice that formats the error itself carries the whole provider body.
#[test]
fn acp_withholds_a_failed_fires_upstream_text_when_relaying_is_off() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_sched", "name": "schedule_create" },
            { "type": "tool_use_end", "input": {
                "prompt": "ACP_FIRE_PROMPT",
                "at": "2s"
            }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "scheduled" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "fail", "message": "ACP_PROVIDER_DOWN" }
        ]
    ]);
    let config = format!("{ACP_SCHEDULE_CONFIG}\n[serve]\nrelay_provider_errors = false\n");
    let mut harness = AcpTestHarness::builder()
        .config(&config)
        .script(script)
        .window(Duration::from_secs(45))
        .build();

    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "remind me in two seconds");
    let (_updates, _response) = harness.collect_updates(&session_id, id);

    let deadline = Instant::now() + Duration::from_secs(40);
    let mut chunks: Vec<String> = Vec::new();
    loop {
        chunks.extend(
            harness
                .drain_unsolicited_updates(&session_id)
                .iter()
                .map(|update| &update["params"]["update"])
                .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
                .filter_map(|update| update["content"]["text"].as_str())
                .map(str::to_string),
        );
        if chunks.iter().any(|chunk| chunk.starts_with("[Meka warn]")) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the failed fire was never reported to the editor; chunks were:\n{chunks:#?}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let notice = chunks
        .iter()
        .find(|chunk| chunk.starts_with("[Meka warn]"))
        .expect("checked by the loop");
    assert!(
        notice.contains("Schedule") && notice.contains("failed"),
        "the notice must still say which turn failed: {notice}"
    );
    assert!(
        !notice.contains("ACP_PROVIDER_DOWN"),
        "the upstream's words stay in the log when relaying is off: {notice}"
    );
}

/// The inbox's settings for an editor: the mock profile, and a ticker fast enough that an item
/// planted in the store is found at once.
fn acp_inbox_config() -> String {
    format!("{ACP_UNRESTRICTED_CONFIG}\n[schedule]\npoll_interval = \"200ms\"\n")
}

/// An item waiting in the inbox of a session the editor has open opens a turn with no
/// `session/prompt` outstanding: the editor is shown the item as the user turn it is, then the
/// reply. An item for a session the editor does not have open is left as it was.
#[test]
fn acp_an_item_waiting_for_an_open_session_opens_a_turn() {
    let script = serde_json::json!([[
        { "type": "text", "text": "ACP_INBOX_REPLY" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::builder()
        .config(&acp_inbox_config())
        .script(script)
        .window(Duration::from_secs(45))
        .build();
    let closed = harness.new_session();
    harness.close_session(&closed);
    let open = harness.new_session();
    let database = harness.database();
    let left = support::plant_inbox_item(&database, &closed, "followup", "ACP_CLOSED_WORDS");
    support::plant_inbox_item(&database, &open, "followup", "ACP_INBOX_WORDS");

    let replied_by = Instant::now() + Duration::from_secs(40);
    loop {
        let connection = rusqlite::Connection::open(&database).expect("open the store");
        let replies: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE session_id = ?1 AND kind = 'assistant' \
                 AND content LIKE '%ACP_INBOX_REPLY%'",
                rusqlite::params![&open],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if replies > 0 {
            break;
        }
        assert!(Instant::now() < replied_by, "no turn opened on the item");
        std::thread::sleep(Duration::from_millis(100));
    }
    let updates = harness.drain_unsolicited_updates(&open);
    let position = |kind: &str, needle: &str| {
        updates
            .iter()
            .map(|update| &update["params"]["update"])
            .position(|update| {
                update["sessionUpdate"] == kind
                    && update["content"]["text"]
                        .as_str()
                        .is_some_and(|text| text.contains(needle))
            })
            .unwrap_or_else(|| panic!("no {kind} carries {needle}; updates were:\n{updates:#?}"))
    };
    assert!(
        position("user_message_chunk", "ACP_INBOX_WORDS")
            < position("agent_message_chunk", "ACP_INBOX_REPLY"),
        "the item is shown above its reply; updates were:\n{updates:#?}"
    );

    let connection = rusqlite::Connection::open(&database).expect("open the store");
    let sessions: i64 = connection
        .query_row(
            "SELECT count(*) FROM sessions WHERE id = ?1",
            [&closed],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(sessions, 1, "the closed session is still in the store");
    let untouched: (u32, Option<String>, Option<String>, Option<String>) = connection
        .query_row(
            "SELECT attempts, not_before, appended_at, withdrawn_at FROM inbox_items WHERE id = ?1",
            [&left],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("the closed session's item");
    assert_eq!(untouched, (0, None, None, None));
}

/// A turn's end wakes the inbox: a followup that arrives while the editor's own prompt runs, which
/// no pause of that turn reads, opens a turn as the prompt's turn ends, with no tick in between (an
/// hour here).
#[test]
fn acp_a_followup_left_by_an_editor_s_turn_opens_a_turn_as_it_ends() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "t1", "name": "shell_execute" },
            { "type": "tool_use_end", "input": {
                "command": support::wait_for_file_command("planted")
            }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "ACP_EDITOR_REPLY" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "ACP_FOLLOWUP_REPLY" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config = format!("{ACP_UNRESTRICTED_CONFIG}\n[schedule]\npoll_interval = \"1h\"\n");
    let mut harness = AcpTestHarness::builder()
        .config(&config)
        .script(script)
        .window(Duration::from_secs(45))
        .build();
    let session_id = harness.new_session();
    let database = harness.database();
    let id = harness.prompt(&session_id, "ACP_EDITOR_PROMPT");
    // The turn is running once its prompt is in the store, and its command waits for the file.
    let opened_by = Instant::now() + Duration::from_secs(40);
    loop {
        let connection = rusqlite::Connection::open(&database).expect("open the store");
        let opened: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE session_id = ?1 \
                 AND content LIKE '%ACP_EDITOR_PROMPT%'",
                rusqlite::params![&session_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if opened > 0 {
            break;
        }
        assert!(Instant::now() < opened_by, "the editor's turn never opened");
        std::thread::sleep(Duration::from_millis(50));
    }
    let item = support::plant_inbox_item(&database, &session_id, "followup", "ACP_FOLLOWUP_WORDS");
    std::fs::write(harness.work_dir().join("planted"), "").expect("the signal");
    let (_updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    let delivered_by = Instant::now() + Duration::from_secs(40);
    loop {
        let connection = rusqlite::Connection::open(&database).expect("open the store");
        let delivered: Option<String> = connection
            .query_row(
                "SELECT delivered_at FROM inbox_items WHERE id = ?1",
                [&item],
                |row| row.get(0),
            )
            .expect("the item");
        if delivered.is_some() {
            break;
        }
        assert!(
            Instant::now() < delivered_by,
            "no turn opened on the followup"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// An inbox turn has no `session/prompt` response to carry its outcome, so the editor is told what
/// the driver decided: an item a failed turn leaves waiting is tried again, at a time it names, and
/// one no retry would help is given up on, with the reason.
#[test]
fn acp_says_when_an_item_waits_for_another_try_and_when_it_is_given_up() {
    let script = serde_json::json!([
        [{ "type": "fail_exhausted", "message": "insufficient_quota", "resets_after_secs": 3600 }],
        [{ "type": "fail", "message": "401 authentication_error" }]
    ]);
    let mut harness = AcpTestHarness::builder()
        .config(&acp_inbox_config())
        .script(script)
        .window(Duration::from_secs(45))
        .build();
    let session_id = harness.new_session();
    let mut chunks: Vec<String> = Vec::new();
    let mut read_chunks_until = |harness: &mut AcpTestHarness, prefix: &str| {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !chunks.iter().any(|chunk| chunk.starts_with(prefix)) {
            assert!(
                Instant::now() < deadline,
                "no chunk starts with {prefix:?}; chunks were:\n{chunks:#?}"
            );
            std::thread::sleep(Duration::from_millis(100));
            chunks.extend(
                harness
                    .drain_unsolicited_updates(&session_id)
                    .iter()
                    .map(|update| &update["params"]["update"])
                    .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
                    .filter_map(|update| update["content"]["text"].as_str())
                    .map(str::to_string),
            );
        }
        chunks.clone()
    };

    let database = harness.database();
    support::plant_inbox_item(&database, &session_id, "followup", "ACP_FIRST_WORDS");
    let deferred = read_chunks_until(&mut harness, "[Meka] Trying the message again at ");
    assert!(
        deferred
            .iter()
            .any(|chunk| chunk.starts_with("[Meka warn] The inbox turn failed: ")),
        "the failure is said as the inbox turn's: {deferred:#?}"
    );
    support::plant_inbox_item(&database, &session_id, "followup", "ACP_SECOND_WORDS");
    let given_up = read_chunks_until(&mut harness, "[Meka warn] Gave up on a message: ");
    assert!(
        given_up.iter().any(
            |chunk| chunk.starts_with("[Meka warn] Gave up on a message: ")
                && chunk.contains("waiting would not change that")
        ),
        "{given_up:#?}"
    );
}

/// A compaction is the one thing that changes what the model can see without the editor doing
/// anything, and the automatic ones fire with nobody asking. A client that did not advertise the
/// protocol's entry sees it as a card, opened when it begins and titled by the record's headline
/// when it lands, and a load of the session shows the same card where it happened.
#[test]
fn a_client_without_the_compaction_entry_sees_a_compaction_as_a_card() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "tu_1", "name": "context_compact" },
            { "type": "tool_use_end", "input": {} },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        // The summarizer draws first; the model's own reply is the round after it.
        [
            { "type": "text", "text": "a summary" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "the reply" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config = format!("{ACP_INVALID_PARAMS_CONFIG}\n[session]\ncompact_checkpoint = false\n");
    let mut harness = AcpTestHarness::spawn(&config, Some(script));
    let cwd = harness.work_dir();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "compact yourself");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn");

    let opened = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .find(|update| {
            update["sessionUpdate"] == "tool_call"
                && update["title"] == "Compacting the conversation"
        })
        .unwrap_or_else(|| panic!("the compaction must open a card: {updates:?}"));
    assert_eq!(opened["kind"], "think");
    assert_eq!(opened["status"], "in_progress");
    let landed = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .find(|update| {
            update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"] == opened["toolCallId"]
        })
        .unwrap_or_else(|| panic!("the card must close: {updates:?}"));
    assert_eq!(landed["status"], "completed");
    assert_eq!(landed["title"], "The agent compacted the conversation.");
    assert!(
        landed["content"][0]["content"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("Written by the standalone summarizer.")),
        "and say the summary was not the agent's own: {landed}"
    );
    assert_eq!(landed["content"][1]["content"]["text"], "a summary");
    assert_eq!(landed["rawOutput"]["trigger"], "requested", "{landed}");
    assert!(
        !updates.iter().any(|value| {
            value["params"]["update"]["sessionUpdate"] == "compaction_update"
                || value["params"]["update"]["content"]["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("[Meka]"))
        }),
        "a client that did not advertise the entry is never sent one, and the card is all it is \
         told: {updates:?}"
    );

    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert!(closed["result"].is_object(), "close must succeed: {closed}");
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(
        response["result"].is_object(),
        "load must succeed: {response}"
    );
    let replayed = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .find(|update| update["title"] == landed["title"])
        .unwrap_or_else(|| panic!("the load must show the card: {updates:?}"));
    assert_eq!(
        replayed["sessionUpdate"], "tool_call",
        "the card's first report on a load is the card: {replayed}"
    );
    assert_eq!(replayed["status"], "completed");
    assert_eq!(replayed["content"], landed["content"]);
}

/// A client that advertised `session.compaction` gets the compaction as an entry of its own: an
/// `in_progress` update when it begins and a `completed` one carrying the summary when it lands,
/// under one id, with Meka's facts in `_meta`. The card is for clients without the entry, so it is
/// not sent beside it.
#[test]
fn acp_renders_a_compaction_entry_for_a_client_that_advertises_it() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "tu_1", "name": "context_compact" },
            { "type": "tool_use_end", "input": {} },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "a summary" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "the reply" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config = format!("{ACP_INVALID_PARAMS_CONFIG}\n[session]\ncompact_checkpoint = false\n");
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        &config,
        Some(script),
        serde_json::json!({"session": {"compaction": {}}}),
    );
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "compact yourself");
    let (updates, response) = harness.collect_updates(&session_id, id);

    let compactions: Vec<&serde_json::Value> = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "compaction_update")
        .collect();
    assert_eq!(compactions.len(), 2, "opened and closed: {updates:?}");
    assert_eq!(compactions[0]["status"], "in_progress", "{updates:?}");
    assert_eq!(
        compactions[0]["_meta"]["compaction"]["trigger"],
        "requested"
    );
    assert_eq!(compactions[1]["status"], "completed", "{updates:?}");
    assert_eq!(
        compactions[1]["compactionId"], compactions[0]["compactionId"],
        "one id from start to end: {updates:?}"
    );
    assert_eq!(compactions[1]["summary"][0]["text"], "a summary");
    let facts = &compactions[1]["_meta"]["compaction"];
    assert_eq!(facts["trigger"], "requested");
    assert_eq!(facts["source"], "summarizer");
    assert_eq!(facts["generation"], 1);
    assert!(
        !updates.iter().any(|value| {
            value["params"]["update"]["sessionUpdate"] == "tool_call"
                && value["params"]["update"]["title"] == "Compacting the conversation"
        }),
        "the entry replaces the card rather than doubling it: {updates:?}"
    );
    assert_eq!(response["result"]["stopReason"], "end_turn");
}

/// What a compaction's checkpoint does reaches an editor: each call it makes is told as it
/// finishes, a finished tool call under the compaction's id, and a load shows the same after the
/// compaction. A call it puts to the user is the first the editor hears of it, so the prompt opens
/// the call's card, and the call's end completes that card rather than drawing a second.
#[test]
fn a_compaction_s_checkpoint_calls_are_told_as_they_finish_on_one_card_each() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "tu_1", "name": "context_compact" },
            { "type": "tool_use_end", "input": {} },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        // A submission refused for its blank summary is no call the compaction tells, so the
        // write after it is still the first.
        [
            { "type": "tool_use_start", "id": "tu_blank", "name": "context_replace" },
            { "type": "tool_use_end", "input": { "summary": "" } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "tool_use_start", "id": "tu_1", "name": "memory_write" },
            {
                "type": "tool_use_end",
                "input": { "name": "release-notes", "description": "what shipped", "body": "0.88" }
            },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "tool_use_start", "id": "tu_2", "name": "context_replace" },
            { "type": "tool_use_end", "input": { "summary": "## Goal\nShip 0.88." } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "the reply" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    // `none` with approvals on: the checkpoint's write is above the level, so it is put to the
    // editor.
    let config = format!(
        "{ACP_INVALID_PARAMS_CONFIG}\n[permissions]\ndefault = \"none\"\napprovals = true\nenabled \
         = [\"none\", \"workspace\"]\n"
    );
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        &config,
        Some(script),
        serde_json::json!({"session": {"compaction": {}}}),
    );
    let cwd = harness.work_dir();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "compact yourself");
    let mut prompted: Vec<String> = Vec::new();
    let (updates, response) = harness.collect_updates_with_dispatch(&session_id, id, |value| {
        (value["method"] == "session/request_permission").then(|| {
            let tool_call = &value["params"]["toolCall"];
            if tool_call["title"] == "memory_write release-notes" {
                prompted.push(
                    tool_call["toolCallId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": value["id"].clone(),
                "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } }
            })
        })
    });
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let updates: Vec<&serde_json::Value> = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .collect();

    let compaction = updates
        .iter()
        .find(|update| update["sessionUpdate"] == "compaction_update")
        .unwrap_or_else(|| panic!("the compaction must reach the editor: {updates:?}"));
    let card = format!(
        "{}/1",
        compaction["compactionId"].as_str().unwrap_or_default()
    );
    assert_eq!(
        prompted,
        std::slice::from_ref(&card),
        "the prompt names the card the compaction's report completes: {updates:?}"
    );
    let reports: Vec<usize> = updates
        .iter()
        .enumerate()
        .filter(|(_, update)| update["toolCallId"] == card.as_str())
        .map(|(place, _)| place)
        .collect();
    let [opened, completed] = reports.as_slice() else {
        panic!("one card, opened by the prompt and completed when the call ends: {updates:?}");
    };
    assert_eq!(updates[*opened]["sessionUpdate"], "tool_call");
    assert_eq!(updates[*opened]["title"], "memory_write release-notes");
    let landed = updates
        .iter()
        .position(|update| {
            update["sessionUpdate"] == "compaction_update" && update["status"] == "completed"
        })
        .unwrap_or_else(|| panic!("the compaction must land: {updates:?}"));
    assert!(
        *completed < landed,
        "completed as the call ends, ahead of the compaction's end: {updates:?}"
    );
    let call = updates[*completed];
    assert_eq!(call["sessionUpdate"], "tool_call_update");
    assert_eq!(call["title"], "memory_write release-notes");
    assert_eq!(call["status"], "completed");
    assert!(
        call["content"][0]["content"]["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("```diff\n") && text.contains("\n+0.88\n")),
        "with the change it made, as a write shows one live: {call}"
    );
    assert!(
        !updates.iter().any(|update| update["toolCallId"]
            .as_str()
            .is_some_and(|id| id.starts_with("permission-"))),
        "no card of the prompt's own beside the call's: {updates:?}"
    );
    assert!(
        !updates.iter().any(|update| update["toolCallId"] == "tu_1"
            && update["title"] == "memory_write release-notes"),
        "a checkpoint call reusing a turn's call id never lands on that call's card: {updates:?}"
    );

    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert!(closed["result"].is_object(), "close must succeed: {closed}");
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(
        response["result"].is_object(),
        "load must succeed: {response}"
    );
    let replayed = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .find(|update| update["title"] == "memory_write release-notes")
        .unwrap_or_else(|| panic!("the load must show the checkpoint's write: {updates:?}"));
    assert_eq!(replayed["toolCallId"], "replayed-1/1", "{replayed}");
    assert_eq!(replayed["status"], "completed");
    assert_eq!(replayed["content"], call["content"]);
}

/// A compaction that fails after its checkpoint wrote a memory still shows the write: what the
/// checkpoint did stays done, and is told as it finishes, inside the compaction that then fails.
#[test]
fn a_failed_compaction_still_shows_what_its_checkpoint_wrote() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "tu_1", "name": "context_compact" },
            { "type": "tool_use_end", "input": {} },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "tool_use_start", "id": "tu_2", "name": "memory_write" },
            {
                "type": "tool_use_end",
                "input": { "name": "release-notes", "description": "what shipped", "body": "0.88" }
            },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        // The checkpoint ends without a summary, so the summarizer is asked, and it fails.
        [
            { "type": "text", "text": "noted" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [{ "type": "fail", "message": "the summarizer failed" }],
        [
            { "type": "text", "text": "the reply" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config = format!(
        "{ACP_INVALID_PARAMS_CONFIG}\n[permissions]\ndefault = \"workspace\"\nenabled = \
         [\"workspace\"]\n"
    );
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        &config,
        Some(script),
        serde_json::json!({"session": {"compaction": {}}}),
    );
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "compact yourself");
    let (updates, _) = harness.collect_updates(&session_id, id);
    let updates: Vec<&serde_json::Value> = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .collect();
    let failed = updates
        .iter()
        .position(|update| {
            update["sessionUpdate"] == "compaction_update" && update["status"] == "failed"
        })
        .unwrap_or_else(|| panic!("the compaction must fail: {updates:?}"));
    let compaction_id = updates[failed]["compactionId"].as_str().unwrap_or_default();
    let opened = updates
        .iter()
        .position(|update| update["compactionId"] == compaction_id)
        .unwrap_or_else(|| panic!("the compaction must open: {updates:?}"));
    let call = updates
        .iter()
        .position(|update| update["toolCallId"] == format!("{compaction_id}/1"))
        .unwrap_or_else(|| panic!("the checkpoint's write must be shown: {updates:?}"));
    assert!(
        opened < call && call < failed,
        "inside the compaction: {updates:?}"
    );
    assert_eq!(updates[call]["sessionUpdate"], "tool_call");
    assert_eq!(updates[call]["title"], "memory_write release-notes");
    assert_eq!(updates[call]["status"], "completed");
}

/// A compaction that failed because its account must sign in again says so in the shell's words,
/// which name the command that signs it in, live and on a load alike.
#[test]
fn a_compaction_failed_on_a_spent_login_names_the_login_command_live_and_on_a_load() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "tu_1", "name": "context_compact" },
            { "type": "tool_use_end", "input": {} },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [{ "type": "fail_login_spent", "account": "mock", "message": "refresh token expired" }],
        [
            { "type": "text", "text": "the reply" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config = format!("{ACP_INVALID_PARAMS_CONFIG}\n[session]\ncompact_checkpoint = false\n");
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        &config,
        Some(script),
        serde_json::json!({"session": {"compaction": {}}}),
    );
    let cwd = harness.work_dir();
    let session_id = harness.new_session();
    let failure = |updates: &[serde_json::Value]| -> String {
        updates
            .iter()
            .map(|value| &value["params"]["update"])
            .find(|update| {
                update["sessionUpdate"] == "compaction_update" && update["status"] == "failed"
            })
            .and_then(|update| update["error"].as_str())
            .unwrap_or_else(|| panic!("the compaction must fail with an error: {updates:?}"))
            .to_string()
    };
    let id = harness.prompt(&session_id, "compact yourself");
    let (updates, _) = harness.collect_updates(&session_id, id);
    let live = failure(&updates);
    assert!(live.contains("run `meka account login mock`"), "{live}");

    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert!(closed["result"].is_object(), "close must succeed: {closed}");
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(
        response["result"].is_object(),
        "load must succeed: {response}"
    );
    assert_eq!(
        failure(&updates),
        live,
        "the load says what the live run said"
    );
}

/// A provider that reuses its call ids from round to round still gets a card per call: the
/// protocol wants a call's id unique within the session, and an editor fills in the newest card it
/// holds under an id, so the second call is sent under an id of its own, live and on a load.
#[test]
fn a_reused_call_id_gets_a_card_of_its_own() {
    let round = || {
        serde_json::json!([
            { "type": "tool_use_start", "id": "call_0", "name": "checklist_read" },
            { "type": "tool_use_end", "input": {} },
            { "type": "message_end", "stop_reason": "tool_use" }
        ])
    };
    let script = serde_json::json!([
        round(),
        round(),
        [
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let cwd = harness.work_dir();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "read the list twice");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let cards = |updates: &[serde_json::Value]| -> Vec<(String, String)> {
        updates
            .iter()
            .map(|value| &value["params"]["update"])
            .filter(|update| {
                update["sessionUpdate"] == "tool_call"
                    || update["sessionUpdate"] == "tool_call_update"
            })
            .map(|update| {
                (
                    update["sessionUpdate"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    update["toolCallId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect()
    };
    let assert_one_card_each = |said: &[(String, String)]| {
        let opened: Vec<&str> = said
            .iter()
            .filter(|(kind, _)| kind == "tool_call")
            .map(|(_, id)| id.as_str())
            .collect();
        let [first, second] = opened.as_slice() else {
            panic!("two calls, two cards: {said:?}");
        };
        assert_eq!(
            *first, "call_0",
            "the first goes under the provider's id: {said:?}"
        );
        assert_ne!(first, second, "{said:?}");
        for id in [first, second] {
            assert!(
                said.iter()
                    .any(|(kind, closed)| kind == "tool_call_update" && closed == id),
                "each card closes under its own id: {said:?}"
            );
        }
    };
    assert_one_card_each(&cards(&updates));
    assert!(
        !updates
            .iter()
            .any(|value| value["params"]["update"]["status"] == "failed"),
        "every call ran, and none is closed as one that did not: {updates:?}"
    );

    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert!(closed["result"].is_object(), "close must succeed: {closed}");
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(
        response["result"].is_object(),
        "load must succeed: {response}"
    );
    assert_one_card_each(&cards(&updates));
}

/// A resumed session's editor still holds the thread it showed, whose cards may carry any id the
/// provider gave, so a call after the resume never goes under a bare provider id.
#[test]
fn a_resumed_session_sends_no_id_the_editor_may_hold() {
    let round = || {
        serde_json::json!([
            { "type": "tool_use_start", "id": "call_0", "name": "checklist_read" },
            { "type": "tool_use_end", "input": {} },
            { "type": "message_end", "stop_reason": "tool_use" }
        ])
    };
    let reply = || {
        serde_json::json!([
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ])
    };
    let script = serde_json::json!([round(), reply(), round(), reply()]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let cwd = harness.work_dir();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "read the list");
    let (updates, _) = harness.collect_updates(&session_id, id);
    assert!(
        updates
            .iter()
            .any(|value| value["params"]["update"]["toolCallId"] == "call_0"),
        "{updates:?}"
    );
    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert!(closed["result"].is_object(), "close must succeed: {closed}");
    let resumed = harness.request(
        "session/resume",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    assert!(
        resumed["result"].is_object(),
        "resume must succeed: {resumed}"
    );

    let id = harness.prompt(&session_id, "read it again");
    let (updates, _) = harness.collect_updates(&session_id, id);
    let opened: Vec<&str> = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "tool_call")
        .filter_map(|update| update["toolCallId"].as_str())
        .collect();
    let [opened] = opened.as_slice() else {
        panic!("one call after the resume: {updates:?}");
    };
    assert_ne!(*opened, "call_0", "{updates:?}");
}

/// A call whose round was cut after the call arrived never runs, and when the turn goes on, here
/// past a context overflow its compaction answered, the call's card closes before the next round,
/// not at the turn's end.
#[test]
fn a_call_its_round_dropped_closes_before_the_turn_goes_on() {
    let script = serde_json::json!([
        [
            { "type": "text", "text": "hello" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "tool_use_start", "id": "call_cut", "name": "checklist_read" },
            { "type": "tool_use_end", "input": {} },
            { "type": "fail_context_overflow", "message": "prompt is too long" }
        ],
        [
            { "type": "text", "text": "the summary" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "hi");
    let (_, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let id = harness.prompt(&session_id, "read the list");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let updates: Vec<&serde_json::Value> = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .collect();
    let reports: Vec<usize> = updates
        .iter()
        .enumerate()
        .filter(|(_, update)| update["toolCallId"] == "call_cut")
        .map(|(place, _)| place)
        .collect();
    let [opened, closed] = reports.as_slice() else {
        panic!("the dropped call's card opens and closes: {updates:?}");
    };
    assert_eq!(updates[*opened]["sessionUpdate"], "tool_call");
    assert_eq!(updates[*closed]["status"], "failed", "{updates:?}");
    let reply = updates
        .iter()
        .position(|update| update["content"]["text"] == "done")
        .unwrap_or_else(|| panic!("the turn goes on: {updates:?}"));
    assert!(*closed < reply, "closed before the next round: {updates:?}");
}

/// A call whose stream was cut after its arguments never runs, so nothing reports its end; the
/// turn's end closes its card rather than leaving it running in the editor.
#[test]
fn a_call_cut_off_with_its_stream_is_closed_when_the_turn_ends() {
    let script = serde_json::json!([[
        { "type": "tool_use_start", "id": "call_cut", "name": "shell_execute" },
        { "type": "tool_use_end", "input": { "command": "true" } },
        { "type": "fail", "message": "the stream broke" }
    ]]);
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        ACP_INVALID_PARAMS_CONFIG,
        Some(script),
        serde_json::json!({"_meta": {"terminal_output": true}}),
    );
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "run it");
    let (updates, _) = harness.collect_updates(&session_id, id);
    let reports: Vec<&serde_json::Value> = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .filter(|update| update["toolCallId"] == "call_cut")
        .collect();
    let [opened, closed] = reports.as_slice() else {
        panic!("the cut call's card opens and closes: {updates:?}");
    };
    assert_eq!(opened["sessionUpdate"], "tool_call");
    assert!(opened["_meta"]["terminal_info"].is_object(), "{opened}");
    assert_eq!(closed["sessionUpdate"], "tool_call_update");
    assert_eq!(closed["status"], "failed", "{closed}");
    assert_eq!(
        closed["_meta"]["terminal_exit"]["terminal_id"], "call_cut",
        "the terminal it opened is ended, so an editor stops its clock: {closed}"
    );
}

/// A call a `session/cancel` stopped is the client's to mark, as the protocol has it mark every
/// call unfinished at a cancel; a report of its own would overwrite the client's.
#[test]
fn a_call_a_cancel_stopped_is_left_for_the_client_to_mark() {
    let script = serde_json::json!([[
        { "type": "tool_use_start", "id": "call_stopped", "name": "checklist_read" },
        { "type": "tool_use_end", "input": {} },
        { "type": "sleep", "ms": 5000 },
        { "type": "message_end", "stop_reason": "tool_use" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "read the list");
    let started = read_until(&mut harness.reader, window(10), |line| {
        line.contains("\"call_stopped\"")
    });
    assert!(
        started
            .last()
            .is_some_and(|line| line.contains("\"tool_call\"")),
        "the call must start: {started:?}"
    );
    harness.cancel(&session_id);
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
    assert!(
        !updates
            .iter()
            .any(|value| value["params"]["update"]["toolCallId"] == "call_stopped"),
        "{updates:?}"
    );
}

/// A reopened session reports a result as the live run did: the change a write recorded, and the
/// result itself as `rawOutput`.
#[test]
fn a_replayed_result_carries_its_change_and_raw_output() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_note", "name": "memory_write" },
            {
                "type": "tool_use_end",
                "input": { "name": "release-notes", "description": "what shipped", "body": "0.88" }
            },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "noted" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config = format!(
        "{ACP_INVALID_PARAMS_CONFIG}\n[permissions]\ndefault = \"workspace\"\nenabled = \
         [\"workspace\"]\n"
    );
    let mut harness = AcpTestHarness::spawn(&config, Some(script));
    let cwd = harness.work_dir();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "note it");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let completion = |updates: &[serde_json::Value]| -> serde_json::Value {
        updates
            .iter()
            .map(|value| &value["params"]["update"])
            .find(|update| {
                update["sessionUpdate"] == "tool_call_update" && update["toolCallId"] == "call_note"
            })
            .cloned()
            .unwrap_or_else(|| panic!("the write must complete: {updates:?}"))
    };
    let live = completion(&updates);

    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert!(closed["result"].is_object(), "close must succeed: {closed}");
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(
        response["result"].is_object(),
        "load must succeed: {response}"
    );
    let replayed = completion(&updates);
    assert!(
        replayed["content"][0]["content"]["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("```diff\n") && text.contains("\n+0.88\n")),
        "the change, as live showed it: {replayed}"
    );
    assert_eq!(replayed["content"], live["content"], "{live}\n{replayed}");
    assert_eq!(
        replayed["rawOutput"], live["rawOutput"],
        "{live}\n{replayed}"
    );
    assert!(replayed["rawOutput"].is_array(), "{replayed}");
}

/// A session compacted before it was closed is titled by its first prompt when it is loaded
/// again, as `session/list` titles it. The resident log begins at the compaction boundary, which
/// is past that prompt, so the title has to come from the row.
#[test]
fn loading_a_compacted_session_titles_it_by_its_first_prompt() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "tu_1", "name": "context_compact" },
            { "type": "tool_use_end", "input": {} },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "a summary" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "the reply" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config = format!("{ACP_INVALID_PARAMS_CONFIG}\n[session]\ncompact_checkpoint = false\n");
    let mut harness = AcpTestHarness::spawn(&config, Some(script));
    let cwd = harness.work_dir();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "explain the build system");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert!(
        updates
            .iter()
            .any(|value| value["params"]["update"]["title"]
                == "The agent compacted the conversation."),
        "the turn must have compacted: {updates:?}"
    );

    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert!(closed["result"].is_object(), "close must succeed: {closed}");

    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(
        response["result"].is_object(),
        "load must succeed: {response}"
    );
    let info = updates
        .iter()
        .find(|value| value["params"]["update"]["sessionUpdate"] == "session_info_update")
        .unwrap_or_else(|| panic!("the load must title the session; updates: {updates:?}"));
    assert_eq!(
        info["params"]["update"]["title"],
        "explain the build system"
    );
}

/// The same, through `session/resume` rather than `session/load`.
///
/// A resume restores the level the session recorded, as a load does
/// (`a_mode_set_through_acp_survives_a_reload`); `acp_session_resume_adopts_without_replay`
/// asserts nothing about the level. A resumed session running at the config default while its row
/// claims a higher level is one the scheduler's fire-time re-check then trusts. Fail open, reached
/// from the side that re-check cannot see.
#[test]
fn a_mode_set_through_acp_survives_a_resume() {
    const CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::spawn(CONFIG, None);
    let cwd = harness.config_dir();

    let new_response = harness.request(
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
    );
    assert_eq!(new_response["result"]["modes"]["currentModeId"], "read");
    let session_id = new_response["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();

    let set = harness.set_mode(&session_id, "unrestricted");
    assert!(set["result"].is_object(), "set_mode must succeed: {set}");

    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert!(closed["result"].is_object(), "close must succeed: {closed}");

    let resumed = harness.request(
        "session/resume",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    assert_eq!(
        resumed["result"]["modes"]["currentModeId"], "unrestricted",
        "the resumed session fell back to the process default instead of the level its row \
         records: {resumed}"
    );
}

/// A level set through `session/set_mode` survives a reload.
///
/// Two halves of one invariant. A `set_mode` that only moved the in-memory cell would leave the
/// session row with whatever it was created with; the scheduler's live gate re-check reads that
/// row, so a gate authored after cycling to `unrestricted` would be refused forever and one
/// authored before cycling down to `read` would keep firing. Persisting alone is not enough
/// either: a reloaded session that took its level from the process config would run at the default
/// while its row claimed the level the gate check would then trust -- the same fail-open from the
/// other side.
///
/// Asserted through `currentModeId`, which is the client-visible form of the live cell, so this
/// fails if either the write or the restore is dropped.
#[test]
fn a_mode_set_through_acp_survives_a_reload() {
    const CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::spawn(CONFIG, None);
    let cwd = harness.config_dir();

    let new_response = harness.request(
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
    );
    assert_eq!(
        new_response["result"]["modes"]["currentModeId"], "read",
        "a fresh session starts at the configured default"
    );
    let session_id = new_response["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();

    let set = harness.set_mode(&session_id, "unrestricted");
    assert!(set["result"].is_object(), "set_mode must succeed: {set}");

    // Drop it from the live map so the reload rebuilds from the row rather than reusing the entry.
    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert!(
        closed["result"].is_object(),
        "session/close must succeed: {closed}"
    );

    let loaded = harness.request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    assert_eq!(
        loaded["result"]["modes"]["currentModeId"], "unrestricted",
        "the reloaded session fell back to the process default instead of the level it was set to: \
         {loaded}"
    );
}

/// A turn runs on the profile the session's *row* names, not on whichever one the agent happened
/// to be assembled with.
///
/// A profile held anywhere but on the row would let a scheduled fire or a background-outcome turn
/// run on the profile the user had left, and bill that account, while the row, both pickers and
/// the reported window all said otherwise. The row is the only carrier, and all three turn entry
/// points read it.
///
/// The row is moved here by a second connection to the store rather than through
/// `session/set_config_option`, for the reason `tests/multiprocess.rs` gives at length: what is
/// being checked is that Meka reads a change it did not make itself, which is exactly the position
/// the out-of-band entry points are in.
///
/// `/status` is the observation because it reports the model off `runtime.agent`'s own binding, and
/// it runs as a turn -- so it goes through the same door a scheduled fire does.
#[test]
fn an_acp_turn_follows_the_provider_its_row_names() {
    let config_toml = r#"
default_profile = "alpha"

[accounts.alpha]
backend = "anthropic-messages"

[profiles.alpha]
account = "alpha"
model = "model-from-alpha"

[accounts.beta]
backend = "anthropic-messages"

[profiles.beta]
account = "beta"
model = "model-from-beta"
"#;
    let mut harness = AcpTestHarness::spawn(config_toml, None);
    let session_id = harness.new_session();

    let id = harness.prompt(&session_id, "/status");
    let (updates, _response) = harness.collect_updates(&session_id, id);
    assert!(
        agent_text(&updates).contains("model-from-alpha"),
        "the session should start on the default profile; updates: {updates:?}"
    );

    let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
    let moved = connection
        .execute("UPDATE sessions SET profile = 'beta' WHERE id = ?1", [
            &session_id,
        ])
        .expect("repin the session");
    assert_eq!(moved, 1, "the repin matched no row");
    drop(connection);

    let id = harness.prompt(&session_id, "/status");
    let (updates, _response) = harness.collect_updates(&session_id, id);
    let text = agent_text(&updates);
    assert!(
        text.contains("model-from-beta"),
        "the turn ran on the profile the agent was built with rather than the one its row names; \
         updates: {updates:?}"
    );
    assert!(
        !text.contains("model-from-alpha"),
        "and must not still be reporting the old one: {updates:?}"
    );
}

/// `/status` names the session by its id, the one `meka -r` and `meka session` take.
#[test]
fn an_acp_status_names_the_session_by_its_id() {
    let config_toml = r#"
[accounts.alpha]
backend = "anthropic-messages"

[profiles.alpha]
account = "alpha"
model = "model-from-alpha"
"#;
    let mut harness = AcpTestHarness::spawn(config_toml, None);
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "/status");
    let (updates, _response) = harness.collect_updates(&session_id, id);
    let text = agent_text(&updates);
    assert!(
        text.lines().any(|line| {
            line.trim_start()
                .strip_prefix("Session:")
                .is_some_and(|rest| rest.trim() == session_id)
        }),
        "{updates:?}"
    );
}

/// A blank text block ahead of a local command is nothing typed: the command runs, as it does
/// when the editor sends it alone.
#[test]
fn a_blank_block_ahead_of_a_local_command_does_not_hide_it() {
    let config_toml = r#"
[accounts.alpha]
backend = "anthropic-messages"

[profiles.alpha]
account = "alpha"
model = "model-from-alpha"
"#;
    let mut harness = AcpTestHarness::spawn(config_toml, None);
    let session_id = harness.new_session();
    let id = harness.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "" }, { "type": "text", "text": "/status" }],
        }),
    );
    let (updates, _response) = harness.collect_updates(&session_id, id);
    assert!(
        agent_text(&updates).contains("model-from-alpha"),
        "the command ran: {updates:?}"
    );
}

/// A local command answers with text and sends nothing on, so one sent with an image is refused
/// rather than run with the image dropped.
#[test]
fn a_local_command_sent_with_an_image_is_refused() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    let session_id = harness.new_session();
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let id = harness.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [
                { "type": "text", "text": "/status" },
                { "type": "image", "data": png_b64, "mimeType": "image/png" }
            ]
        }),
    );
    let response = harness.await_response(id);
    assert_eq!(response["error"]["code"], -32602, "{response}");
    assert!(
        response["error"]["data"]
            .as_str()
            .is_some_and(|data| data.contains("`/status` takes no image")),
        "{response}"
    );
}

/// Every `agent_message_chunk` in `updates`, concatenated.
fn agent_text(updates: &[serde_json::Value]) -> String {
    updates
        .iter()
        .filter(|value| value["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|value| value["params"]["update"]["content"]["text"].as_str())
        .collect()
}

/// Whether an attachment is admissible follows the session's *row*, not a flag cached when the
/// session was created.
///
/// `docs/book/src/usage/acp.md` promises that a session moved onto a text-only profile refuses
/// attachments even on a connection whose `initialize` advertised `image`. A `vision` boolean
/// cached on the entry, which `session/set_config_option` would push at, cannot be told apart from
/// the row by a test that moves a profile through that door.
///
/// The row is moved here by a second connection to the store, exactly as
/// `an_acp_turn_follows_the_provider_its_row_names` does and for the same reason: what is being
/// checked is that Meka reads a change it did not make in this process.
#[test]
fn an_acp_prompt_judges_an_image_against_the_profile_its_row_names() {
    let config_toml = r#"
default_profile = "seeing"

[accounts.seeing]
backend = "anthropic-messages"

[profiles.seeing]
account = "seeing"
model = "model-with-eyes"
vision = true

[accounts.blind]
backend = "anthropic-messages"

[profiles.blind]
account = "blind"
model = "model-without-eyes"
vision = false
"#;
    let mut harness = AcpTestHarness::spawn(config_toml, None);
    let session_id = harness.new_session();

    // A real 1x1 PNG: the payload is decoded before the profile is consulted, so a broken one
    // would be refused for being broken and never reach the decision under test.
    let image = |session_id: &str| {
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [{
                "type": "image",
                "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
                "mimeType": "image/png"
            }]
        })
    };

    // On `seeing`, the block is admitted: it gets past parsing and fails later, on the empty mock
    // script, rather than being refused as an unsupported content type.
    let accepted = harness.request("session/prompt", image(&session_id));
    let rendered = accepted.to_string();
    assert!(
        !rendered.contains("vision"),
        "a vision-enabled profile must admit the block: {accepted}"
    );

    let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
    let moved = connection
        .execute("UPDATE sessions SET profile = 'blind' WHERE id = ?1", [
            &session_id,
        ])
        .expect("repin the session");
    assert_eq!(moved, 1, "the repin matched no row");
    drop(connection);

    let rejected = harness.request("session/prompt", image(&session_id));
    assert_invalid_params(
        &rejected,
        "image block after the row moved to a text-only profile",
    );
    assert!(
        rejected.to_string().contains("vision"),
        "the refusal must name why: {rejected}"
    );
}

/// A scheduled fire is a turn, so it runs on the profile the session's row names -- or it does not
/// run at all.
///
/// A fire is the entry point most exposed to a profile held off the row: a fire would go on billing
/// the account the user had left. `an_acp_turn_follows_the_provider_its_row_names` covers the
/// prompt path; this covers the turn the session opens on a fire.
///
/// The row is moved to a profile that is not configured, because that is the one difference a
/// scripted provider cannot hide: the mock stands in for every profile, so a fire on the wrong one
/// is indistinguishable from a fire on the right one *unless* the right one cannot resolve. The
/// fire's turn is refused as it is admitted and its item put off: the editor is told that the fire
/// failed and when it is tried again, and neither the fire's prompt nor a reply reaches it. A turn
/// run on whatever the agent was assembled with would push both.
#[test]
fn an_acp_scheduled_fire_refuses_a_profile_the_row_no_longer_names() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_sched", "name": "schedule_create" },
            { "type": "tool_use_end", "input": {
                "prompt": "ACP_DELIVERED_MARKER",
                "at": "2s"
            }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "scheduled" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        // Only reached if the fire runs on the agent's own profile instead of the row's.
        [
            { "type": "text", "text": "ACP_SCHEDULED_REPLY" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::builder()
        .config(ACP_SCHEDULE_CONFIG)
        .script(script)
        .window(Duration::from_secs(45))
        .build();

    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "remind me in two seconds");
    let (_updates, _response) = harness.collect_updates(&session_id, id);

    // Somebody other than this connection repins the session onto a profile that has since left
    // `config.toml` -- the state `look_up_profile` refuses by name.
    let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
    let moved = connection
        .execute("UPDATE sessions SET profile = 'retired' WHERE id = ?1", [
            &session_id,
        ])
        .expect("repin the session");
    assert_eq!(moved, 1, "the repin matched no row");
    drop(connection);

    // The fire is queued once due, and the session asks for its turn at once: refused, its item is
    // put off with the attempt counted; run, a turn takes it.
    let database = harness.database();
    let fire = || -> Option<(i64, bool)> {
        rusqlite::Connection::open(&database)
            .expect("open the store")
            .query_row(
                "SELECT attempts, appended_at IS NOT NULL FROM inbox_items \
                 WHERE session_id = ?1 AND schedule_id IS NOT NULL",
                rusqlite::params![&session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()
    };
    support::wait_until(
        "the fire's turn to be asked for",
        Duration::from_secs(30),
        || fire().is_some_and(|(attempts, taken)| attempts > 0 || taken),
    );
    let (attempts, taken) = fire().expect("the fire's item");
    assert!(
        attempts > 0 && !taken,
        "the fire's turn is refused and its item waits, rather than a turn taking it: {attempts} \
         attempt(s), taken {taken}"
    );
    let updates = harness.drain_unsolicited_updates(&session_id);
    let rendered = format!("{updates:#?}");

    assert!(
        !rendered.contains("ACP_SCHEDULED_REPLY"),
        "the fire ran on the profile the agent was assembled with rather than the one its row \
         names; updates were:\n{rendered}"
    );
    assert!(
        !rendered.contains("ACP_DELIVERED_MARKER"),
        "and its prompt must not have been pushed either, since no turn should have started; \
         updates were:\n{rendered}"
    );
}

/// `session/set_config_option` is how an ACP client moves a session onto another provider profile.
///
/// The row is what the next turn resolves against, so a switch that does not reach it is a switch
/// that did not happen; this asserts the row by reading the value back out of `configOptions`,
/// which is built from the row rather than from the live session.
#[test]
fn acp_set_config_option_moves_the_session_onto_another_profile() {
    const CONFIG: &str = r#"
default_profile = "mock"

[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[accounts.other]
backend = "openai-responses"

[profiles.other]
account = "other"
model = "gpt-5.6-sol"

[permissions]
default = "read"
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::spawn(CONFIG, None);
    let cwd = harness.config_dir();
    let created = harness.request(
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
    );
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();

    // The pickers are advertised at creation, so a client has something to render before the first
    // prompt.
    let provider_option = |response: &serde_json::Value| -> serde_json::Value {
        response["result"]["configOptions"]
            .as_array()
            .unwrap_or_else(|| panic!("no configOptions: {response}"))
            .iter()
            .find(|option| option["id"] == "profile")
            .unwrap_or_else(|| panic!("no provider option: {response}"))
            .clone()
    };
    let created_option = provider_option(&created);
    assert_eq!(
        created_option["currentValue"], "mock",
        "a new session starts on the host default: {created_option}"
    );
    let offered: Vec<String> = created_option["options"]
        .as_array()
        .expect("select options")
        .iter()
        .map(|option| option["value"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(offered, vec!["mock".to_string(), "other".to_string()]);

    // The switch itself. `currentValue` comes back off the row, so this fails if the row was not
    // written -- which is exactly what flipping the no-op filter to `==` produces.
    let switched = harness.request(
        "session/set_config_option",
        serde_json::json!({ "sessionId": session_id, "configId": "profile", "value": "other" }),
    );
    assert_eq!(
        provider_option(&switched)["currentValue"],
        "other",
        "the row must name the new profile: {switched}"
    );

    // And a name the config does not have is refused rather than recorded, because a row naming
    // nothing would fail every later turn on this session.
    let refused = harness.request(
        "session/set_config_option",
        serde_json::json!({ "sessionId": session_id, "configId": "profile", "value": "ghost" }),
    );
    assert!(
        refused["error"].is_object(),
        "an unconfigured profile must be refused: {refused}"
    );
    // Against the whole error object: ACP puts the detail in `data`, and `message` is the generic
    // JSON-RPC "Invalid params".
    let detail = refused["error"].to_string();
    assert!(
        detail.contains("no profile named 'ghost'") && detail.contains("other"),
        "the refusal should name the problem and list the configured profiles: {detail}"
    );

    // The refusal must not have moved the row on its way out.
    let after = harness.request(
        "session/set_config_option",
        serde_json::json!({ "sessionId": session_id, "configId": "profile", "value": "other" }),
    );
    assert_eq!(provider_option(&after)["currentValue"], "other");
}

/// A profile switch while a prompt holds the session is refused with `InvalidParams`, the answer
/// a second prompt gets, and the row stays where it was. Writing the row and deferring the agent's
/// move to the next turn would leave the two disagreeing for the length of the turn.
#[test]
fn acp_set_config_option_refuses_a_profile_switch_while_a_turn_is_in_flight() {
    const CONFIG: &str = r#"
default_profile = "mock"

[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[accounts.other]
backend = "openai-responses"

[profiles.other]
account = "other"
model = "gpt-5.6-sol"
"#;
    let script = serde_json::json!([[
        { "type": "text", "text": "stalling" },
        { "type": "sleep", "ms": 2000 },
        { "type": "text", "text": "done" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(CONFIG, Some(script));
    let session_id = harness.new_session();
    let prompt_id = harness.prompt(&session_id, "first");
    let barrier = Instant::now() + Duration::from_secs(3);
    let _ = read_until(&mut harness.reader, barrier, |line| {
        line.contains("stalling")
    });

    let refused = harness.request(
        "session/set_config_option",
        serde_json::json!({ "sessionId": session_id, "configId": "profile", "value": "other" }),
    );
    assert_invalid_params(&refused, "profile switch during a turn");
    assert!(
        refused["error"].to_string().contains("turn is in flight"),
        "the refusal should say what is holding the session: {refused}"
    );

    let response = harness.await_response(prompt_id);
    assert_eq!(response["result"]["stopReason"], "end_turn");

    // The row itself: the refused switch must not have written it.
    let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
    let recorded: String = connection
        .query_row(
            "SELECT profile FROM sessions WHERE id = ?1",
            [&session_id],
            |row| row.get(0),
        )
        .expect("the session's row");
    assert_eq!(recorded, "mock", "the row must still name the old profile");
}

/// `approvals` is a session config option like `profile`: advertised at creation, written to the
/// row when set, and read back off it, so a resume and a scheduled fire see what the editor set.
#[test]
fn acp_set_config_option_turns_approvals_on_and_records_it() {
    const CONFIG: &str = r#"
default_profile = "mock"

[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::spawn(CONFIG, None);
    let cwd = harness.config_dir();
    let created = harness.request(
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
    );
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    let approvals_option = |response: &serde_json::Value| -> serde_json::Value {
        response["result"]["configOptions"]
            .as_array()
            .unwrap_or_else(|| panic!("no configOptions: {response}"))
            .iter()
            .find(|option| option["id"] == "approvals")
            .unwrap_or_else(|| panic!("no approvals option: {response}"))
            .clone()
    };
    assert_eq!(
        approvals_option(&created)["currentValue"],
        false,
        "off unless the config says so: {created}"
    );

    let switched = harness.request(
        "session/set_config_option",
        // The protocol flattens the value into the request: a `type` discriminator beside the
        // `value`, where a picker sends a bare value id and no `type`.
        serde_json::json!({
            "sessionId": session_id,
            "configId": "approvals",
            "type": "boolean",
            "value": true,
        }),
    );
    assert_eq!(
        approvals_option(&switched)["currentValue"],
        true,
        "the option reports the switch: {switched}"
    );
    let store = rusqlite::Connection::open(harness.database()).expect("open the store");
    let recorded: i64 = store
        .query_row(
            "SELECT approvals FROM sessions WHERE id = ?1",
            [&session_id],
            |row| row.get(0),
        )
        .expect("the session row");
    assert_eq!(
        recorded, 1,
        "the switch is on the row, where a resume and a scheduled fire read it"
    );
}

/// An ACP scheduled fire carries a cancellation that was waiting, as `meka serve`'s does.
///
/// The ACP half of the third door: without this test, deleting the fold there leaves the suite
/// green. The schedule row is seeded directly so the fire is due immediately; what is under
/// test is what the turn's prompt carries, not the scheduler's arithmetic.
#[test]
fn an_acp_scheduled_fire_carries_a_cancellation_that_was_waiting() {
    let script = serde_json::json!([[
        { "type": "text", "text": "ran the schedule" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[background]
enabled = true

[schedule]
poll_interval = "200ms"
"#;
    let mut harness = AcpTestHarness::spawn(config_toml, Some(script));
    let session_id = harness.new_session();
    {
        let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
        let now = chrono::Utc::now();
        connection
            .execute(
                "INSERT INTO background_tasks \
                 (id, session_id, tool, label, status, outcome, started_at, finished_at) \
                 VALUES (?1, ?2, 'shell_execute', 'sleep 900', 'canceled', NULL, ?3, ?3)",
                rusqlite::params![
                    uuid::Uuid::new_v4().to_string(),
                    &session_id,
                    now.to_rfc3339()
                ],
            )
            .expect("seed the canceled task");
        // Due a minute ago, so the very next sweep fires it.
        connection
            .execute(
                "INSERT INTO schedules \
                 (id, session_id, kind, spec, prompt, gate_kind, gate_spec_json, gate_last_output, \
                  gate_permission, created_at, last_fired_at, next_fire_at) \
                 VALUES (?1, ?2, 'every', '60s', 'PROBE_ACP_FIRE', NULL, NULL, NULL, NULL, ?3, \
                         NULL, ?4)",
                rusqlite::params![
                    uuid::Uuid::new_v4().to_string(),
                    &session_id,
                    now.to_rfc3339(),
                    (now - chrono::Duration::seconds(60)).to_rfc3339(),
                ],
            )
            .expect("seed the due schedule");
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
        let fired: Option<String> = connection
            .query_row(
                "SELECT content FROM messages WHERE session_id = ?1 AND kind IN ('user', 'user_blocks') \
                 AND content LIKE '%PROBE_ACP_FIRE%' ORDER BY id ASC LIMIT 1",
                rusqlite::params![&session_id],
                |row| row.get(0),
            )
            .ok();
        if let Some(text) = fired {
            assert!(
                text.contains("was canceled"),
                "the schedule's prompt must carry the outcome that was waiting: {text}"
            );
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the schedule never fired"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// A schedule due while a tool call holds the editor's turn is checked when it is due, and its fire
/// is read behind the call's results, in that turn: the editor is shown it as a user chunk after
/// the call completes and before the reply.
#[test]
fn acp_a_fire_due_while_a_tool_call_holds_the_turn_is_read_behind_its_results() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_sched", "name": "schedule_create" },
            { "type": "tool_use_end", "input": { "prompt": "ACP_FIRE_MARKER", "at": "2s" }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "tool_use_start", "id": "call_wait", "name": "shell_execute" },
            { "type": "tool_use_end", "input": {
                "command": support::wait_for_file_command("released")
            }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "ACP_REPLY_MARKER" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config = format!("{ACP_UNRESTRICTED_CONFIG}\n[schedule]\npoll_interval = \"200ms\"\n");
    let mut harness = AcpTestHarness::builder()
        .config(&config)
        .script(script)
        .window(Duration::from_secs(45))
        .build();
    let session_id = harness.new_session();
    let database = harness.database();
    let id = harness.prompt(&session_id, "remind me, then wait");
    // The fire is queued while the tool call holds the turn: the check does not wait for it.
    let queued_by = Instant::now() + Duration::from_secs(30);
    loop {
        let connection = rusqlite::Connection::open(&database).expect("open the store");
        let queued: i64 = connection
            .query_row(
                "SELECT count(*) FROM inbox_items WHERE session_id = ?1 \
                 AND schedule_id IS NOT NULL AND appended_at IS NULL",
                rusqlite::params![&session_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if queued > 0 {
            break;
        }
        assert!(
            Instant::now() < queued_by,
            "the fire was not queued while the turn held its session"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::fs::write(harness.work_dir().join("released"), "").expect("release the tool call");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    let updates: Vec<&serde_json::Value> = updates
        .iter()
        .map(|update| &update["params"]["update"])
        .collect();
    let completed = updates
        .iter()
        .rposition(|update| {
            update["sessionUpdate"] == "tool_call_update" && update["status"] == "completed"
        })
        .unwrap_or_else(|| panic!("the tool call completes; updates were:\n{updates:#?}"));
    let carrying = |kind: &str, needle: &str| {
        updates
            .iter()
            .position(|update| {
                update["sessionUpdate"] == kind
                    && update["content"]["text"]
                        .as_str()
                        .is_some_and(|text| text.contains(needle))
            })
            .unwrap_or_else(|| panic!("no {kind} carries {needle}; updates were:\n{updates:#?}"))
    };
    let fire = carrying("user_message_chunk", "ACP_FIRE_MARKER");
    let reply = carrying("agent_message_chunk", "ACP_REPLY_MARKER");
    assert!(
        completed < fire && fire < reply,
        "the fire is shown after the call's results and above the reply; updates were:\n\
         {updates:#?}"
    );
    let fires: i64 = rusqlite::Connection::open(&database)
        .expect("open the store")
        .query_row(
            "SELECT count(*) FROM turns WHERE session_id = ?1 AND source = 'schedule'",
            rusqlite::params![&session_id],
            |row| row.get(0),
        )
        .expect("count the fires' turns");
    assert_eq!(fires, 0, "no turn of the fire's own");
}

/// `session/cancel` stops a turn a schedule started, not only one the editor prompted.
///
/// The editor's stop button reaches a turn the session started itself as it reaches a prompted one.
/// No prompt response carries such a turn's stop reason, so what proves it is the far side of the
/// script's sleep never being reached.
#[test]
fn an_acp_scheduled_turn_stops_when_the_editor_cancels() {
    let script = serde_json::json!([[
        { "type": "text", "text": "schedule turn running" },
        { "type": "sleep", "ms": 5000 },
        { "type": "text", "text": "PAST_THE_CANCEL" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[schedule]
poll_interval = "200ms"
"#;
    let mut harness = AcpTestHarness::spawn(config_toml, Some(script));
    let session_id = harness.new_session();
    {
        let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
        let now = chrono::Utc::now();
        // Due a minute ago, so the very next sweep fires it.
        connection
            .execute(
                "INSERT INTO schedules \
                 (id, session_id, kind, spec, prompt, gate_kind, gate_spec_json, gate_last_output, \
                  gate_permission, created_at, last_fired_at, next_fire_at) \
                 VALUES (?1, ?2, 'every', '3600s', 'PROBE_CANCEL_FIRE', NULL, NULL, NULL, NULL, \
                         ?3, NULL, ?4)",
                rusqlite::params![
                    uuid::Uuid::new_v4().to_string(),
                    &session_id,
                    now.to_rfc3339(),
                    (now - chrono::Duration::seconds(60)).to_rfc3339(),
                ],
            )
            .expect("seed the due schedule");
    }

    // Cancel only once the schedule's turn is provably streaming, or the cancel lands between turns
    // and stops nothing, which is a different path.
    let barrier = Instant::now() + Duration::from_secs(20);
    let started = read_until(&mut harness.reader, barrier, |line| {
        line.contains("schedule turn running")
    });
    assert!(
        started
            .iter()
            .any(|line| line.contains("schedule turn running")),
        "the schedule never started a turn",
    );
    harness.cancel(&session_id);

    // The turn's row is closed once its reply is stored or dropped, so its ending is past the
    // point where an uncanceled turn writes its far side.
    let database = harness.database();
    let ending = || -> Option<(Option<String>, Option<String>)> {
        rusqlite::Connection::open(&database)
            .expect("open the store")
            .query_row(
                "SELECT status, cancel_reason FROM turns WHERE session_id = ?1 \
                 AND source = 'schedule' AND ended_at IS NOT NULL",
                rusqlite::params![&session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()
    };
    support::wait_until(
        "the schedule's turn to end",
        Duration::from_secs(30),
        || ending().is_some(),
    );
    assert_eq!(
        ending(),
        Some((Some("canceled".to_string()), Some("client".to_string()))),
        "session/cancel must stop a scheduled turn"
    );
    let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
    let reached: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE session_id = ?1 \
             AND content LIKE '%PAST_THE_CANCEL%'",
            rusqlite::params![&session_id],
            |row| row.get(0),
        )
        .expect("count messages");
    assert_eq!(
        reached, 0,
        "session/cancel must stop a scheduled turn; it ran on to the end of its script",
    );
}

/// The configuration the one-shot fire test below runs on: a sweep every 200 ms.
const ACP_FAST_SCHEDULE_CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[schedule]
poll_interval = "200ms"
"#;

/// A fire's turn that waits, before the provider has said anything, for longer than the test runs.
fn a_fire_that_waits() -> serde_json::Value {
    serde_json::json!([[
        { "type": "sleep", "ms": 60000 },
        { "type": "text", "text": "PAST_THE_STOP" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]])
}

/// Seed a one-shot schedule on `session_id`, due a minute ago so the next sweep fires it, and wait
/// until the turn opened on its fire has begun. Returns the schedule's id.
fn fire_a_one_shot_schedule(harness: &mut AcpTestHarness, session_id: &str) -> String {
    let schedule_id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now();
    let due = (now - chrono::Duration::seconds(60)).to_rfc3339();
    let database = harness.database();
    rusqlite::Connection::open(&database)
        .expect("open the store")
        .execute(
            "INSERT INTO schedules \
             (id, session_id, kind, spec, prompt, gate_kind, gate_spec_json, gate_last_output, \
              gate_permission, created_at, last_fired_at, next_fire_at) \
             VALUES (?1, ?2, 'at', ?3, 'PROBE_ONE_SHOT', NULL, NULL, NULL, NULL, ?4, NULL, ?3)",
            rusqlite::params![&schedule_id, session_id, &due, now.to_rfc3339()],
        )
        .expect("seed the due schedule");
    support::wait_until("the fire's turn to begin", Duration::from_secs(20), || {
        rusqlite::Connection::open(&database)
            .expect("open the store")
            .query_row(
                "SELECT count(*) FROM turns WHERE session_id = ?1 AND source = 'schedule'",
                rusqlite::params![session_id],
                |row| row.get::<_, i64>(0),
            )
            .is_ok_and(|count| count > 0)
    });
    schedule_id
}

/// A fire whose turn the editor stops is withdrawn, as any item a stopped turn opened on is: a stop
/// that ran the same fire again would not be one.
#[test]
fn a_fire_whose_turn_the_editor_stops_is_withdrawn() {
    let mut harness = AcpTestHarness::spawn(ACP_FAST_SCHEDULE_CONFIG, Some(a_fire_that_waits()));
    let session_id = harness.new_session();
    let schedule_id = fire_a_one_shot_schedule(&mut harness, &session_id);

    harness.cancel(&session_id);
    let database = harness.database();
    let withdrawn = || -> Option<String> {
        rusqlite::Connection::open(&database)
            .expect("open the store")
            .query_row(
                "SELECT failure FROM inbox_items WHERE schedule_id = ?1 \
                 AND withdrawn_at IS NOT NULL",
                rusqlite::params![&schedule_id],
                |row| row.get(0),
            )
            .ok()
    };
    support::wait_until("the fire to be withdrawn", Duration::from_secs(20), || {
        withdrawn().is_some()
    });
    assert_eq!(
        withdrawn().as_deref(),
        Some("the turn opened on it was canceled")
    );
    let reasons: Vec<Option<String>> = {
        let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
        let mut statement = connection
            .prepare(
                "SELECT cancel_reason FROM turns WHERE session_id = ?1 AND source = 'schedule'",
            )
            .expect("prepare");
        statement
            .query_map(rusqlite::params![&session_id], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("read the fires' turns")
    };
    assert_eq!(
        reasons,
        [Some("client".to_string())],
        "one fire's turn, stopped by the editor"
    );
}

/// A fire whose turn the host leaving cuts short is not withdrawn, as one the editor stops is: it
/// waits in the inbox for the next start to deliver, its turn says the host stopped it, and the
/// host on its way out opens no second turn on it.
#[cfg(unix)]
#[test]
fn a_fire_whose_turn_the_host_leaving_cuts_short_waits_for_the_next_start() {
    let script = serde_json::json!([
        [
            { "type": "sleep", "ms": 60000 },
            { "type": "text", "text": "PAST_THE_STOP" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "opened again" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_FAST_SCHEDULE_CONFIG, Some(script));
    let session_id = harness.new_session();
    let schedule_id = fire_a_one_shot_schedule(&mut harness, &session_id);

    // SAFETY: `child.id()` is a live process this test spawned and still owns.
    unsafe {
        libc::kill(harness.child.id() as libc::pid_t, libc::SIGTERM);
    }
    assert!(
        wait_for_exit(&mut harness.child, Duration::from_secs(30)).is_some(),
        "meka acp did not leave on SIGTERM"
    );
    let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
    let stamps: (bool, bool, bool) = connection
        .query_row(
            "SELECT appended_at IS NOT NULL, delivered_at IS NOT NULL, withdrawn_at IS NOT NULL \
             FROM inbox_items WHERE schedule_id = ?1",
            rusqlite::params![&schedule_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the fire's item");
    assert_eq!(
        stamps,
        (false, false, false),
        "the fire waits: not in the conversation, not read, not withdrawn"
    );
    let reasons: Vec<Option<String>> = connection
        .prepare("SELECT cancel_reason FROM turns WHERE session_id = ?1 AND source = 'schedule'")
        .expect("prepare")
        .query_map(rusqlite::params![&session_id], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("read the fires' turns");
    assert_eq!(
        reasons,
        [Some("server_shutdown".to_string())],
        "one turn on the fire, stopped by the host leaving"
    );
}

/// A fire whose turn the editor's `session/close` cuts short is not withdrawn, as one the editor
/// stops is: the close lets the session go, which stops the turn as its holder going, so the fire
/// waits in the inbox for whoever opens the session next, and the turn says the session was let go.
#[test]
fn a_fire_whose_turn_the_editor_closes_waits_for_the_next_start() {
    let mut harness = AcpTestHarness::spawn(ACP_FAST_SCHEDULE_CONFIG, Some(a_fire_that_waits()));
    let session_id = harness.new_session();
    let schedule_id = fire_a_one_shot_schedule(&mut harness, &session_id);

    let closed = harness.close_session(&session_id);
    assert!(
        closed["result"].is_object(),
        "the close is answered: {closed}"
    );
    let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
    let stamps: (bool, bool, bool) = connection
        .query_row(
            "SELECT appended_at IS NOT NULL, delivered_at IS NOT NULL, withdrawn_at IS NOT NULL \
             FROM inbox_items WHERE schedule_id = ?1",
            rusqlite::params![&schedule_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("the fire's item");
    assert_eq!(
        stamps,
        (false, false, false),
        "the fire waits: not in the conversation, not read, not withdrawn"
    );
    let reasons: Vec<Option<String>> = connection
        .prepare("SELECT cancel_reason FROM turns WHERE session_id = ?1 AND source = 'schedule'")
        .expect("prepare")
        .query_map(rusqlite::params![&session_id], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("read the fires' turns");
    assert_eq!(
        reasons,
        [Some("abandoned".to_string())],
        "one turn on the fire, stopped by the close letting the session go"
    );
}

/// Whether inbox item `item` is settled: delivered or withdrawn once a turn on it ended, or put off
/// once one was refused or failed. Each is written by its session's task, which looks for what
/// waits next in the same pass.
fn settled(database: &Path, item: &str) -> bool {
    rusqlite::Connection::open(database)
        .expect("open the store")
        .query_row(
            "SELECT delivered_at IS NOT NULL OR withdrawn_at IS NOT NULL OR attempts > 0 \
             FROM inbox_items WHERE id = ?1",
            [item],
            |row| row.get(0),
        )
        .expect("the item")
}

/// How many turns session `id` has run, each a row from the moment the engine admits it.
fn turn_count(database: &Path, id: &str) -> i64 {
    rusqlite::Connection::open(database)
        .expect("open the store")
        .query_row(
            "SELECT count(*) FROM turns WHERE session_id = ?1",
            [id],
            |row| row.get(0),
        )
        .expect("count the turns")
}

impl AcpTestHarness {
    /// Block until `session` has served every command sent to it before this one: `/status` reads
    /// the session through its own task, which serves commands in the order they were sent.
    fn wait_until_served(&mut self, session: &str) {
        let id = self.prompt(session, "/status");
        let response = self.await_response(id);
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    }

    /// Block until the watcher has made a whole pass over the store that began after this call,
    /// and `watched` has served whatever that pass told it. An item planted for `control`, a
    /// session of this process with nothing else to do, is found only by a pass, which begins after
    /// the planting; a second, planted once the turn on the first has ended and `control` has
    /// looked for more, is found only by a later pass, which begins once the first has ended.
    /// Spends a scripted round on each.
    fn wait_out_a_watcher_pass(&mut self, control: &str, watched: &str) {
        let database = self.database();
        for body in ["ACP_FIRST_PASS", "ACP_SECOND_PASS"] {
            let item = support::plant_inbox_item(&database, control, "followup", body);
            support::wait_until(
                "a turn on an item only a watcher's pass finds",
                Duration::from_secs(30),
                || settled(&database, &item),
            );
            self.wait_until_served(control);
        }
        self.wait_until_served(watched);
    }
}

/// A finished task is reported to the session the editor has open as a turn of its own, exactly
/// once: the claim, the stamp, the turn, and that no later sweep repeats it. A completed task is
/// the case that warrants a turn.
///
/// Its claimed-filter is not pinned here and cannot be by a test with one claimer -- the filter is
/// a no-op until something else claims the same row concurrently. The rule itself is covered by
/// `background::tests::a_report_carries_only_the_outcomes_the_stamp_won`.
#[test]
fn a_finished_task_is_reported_to_its_session_once() {
    let script = serde_json::json!([
        [
            { "type": "text", "text": "noted the build finished" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "noted the later item" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[background]
enabled = true

[schedule]
poll_interval = "200ms"
"#;
    let mut harness = AcpTestHarness::spawn(config_toml, Some(script));
    let session_id = harness.new_session();
    {
        let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
        let now = chrono::Utc::now().to_rfc3339();
        connection
            .execute(
                "INSERT INTO background_tasks \
                 (id, session_id, tool, label, status, outcome, started_at, finished_at) \
                 VALUES (?1, ?2, 'shell_execute', 'cargo build', 'completed', '42 passed', \
                         ?3, ?3)",
                rusqlite::params![uuid::Uuid::new_v4().to_string(), &session_id, now],
            )
            .expect("seed the finished task");
    }

    // The session has a round for the report and one for a later item. A second report would take
    // the later item's, or ride the turn on it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
        let carried: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE session_id = ?1 AND kind IN ('user', 'user_blocks') \
                 AND content LIKE '%cargo build%'",
                rusqlite::params![&session_id],
                |row| row.get(0),
            )
            .expect("count");
        if carried > 0 {
            assert_eq!(carried, 1, "the outcome must be reported exactly once");
            let delivered: Option<String> = connection
                .query_row(
                    "SELECT delivered_at FROM background_tasks WHERE session_id = ?1",
                    rusqlite::params![&session_id],
                    |row| row.get(0),
                )
                .expect("read the task");
            assert!(
                delivered.is_some(),
                "and stamped, so no later sweep repeats it"
            );
            // The report's turn ends and the session looks for what waits. An item planted once
            // the turn has ended is taken by that look or, the session idle again, by a later
            // one, and the turn on it claims every outcome still undelivered: settled, it is
            // past two chances to report again.
            let database = harness.database();
            support::wait_until("the report's turn to end", Duration::from_secs(30), || {
                rusqlite::Connection::open(&database)
                    .expect("open the store")
                    .query_row(
                        "SELECT count(*) FROM turns WHERE session_id = ?1 \
                         AND ended_at IS NOT NULL",
                        rusqlite::params![&session_id],
                        |row| row.get::<_, i64>(0),
                    )
                    .is_ok_and(|ended| ended > 0)
            });
            let later =
                support::plant_inbox_item(&database, &session_id, "followup", "ACP_LATER_ITEM");
            support::wait_until("a turn on the later item", Duration::from_secs(30), || {
                settled(&database, &later)
            });
            let again: i64 = connection
                .query_row(
                    "SELECT count(*) FROM messages WHERE session_id = ?1 AND kind IN ('user', 'user_blocks') \
                     AND content LIKE '%cargo build%'",
                    rusqlite::params![&session_id],
                    |row| row.get(0),
                )
                .expect("count");
            assert_eq!(again, 1, "and it stays reported once");
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the finished task was never reported"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// A canceled task is not reported on a turn of its own: it waits for the editor's next prompt.
///
/// The sibling of the fold test below: one proves the outcome arrives, this proves it does not
/// arrive as a turn of its own. Both halves are needed, because either failure mode alone looks
/// like the other passing.
#[test]
fn a_canceled_task_is_not_reported_on_a_turn_of_its_own() {
    // A round for each of the two items that pace the watcher, then one for the prompt. A turn of
    // the report's own would consume one, and the prompt below would fail.
    let script = serde_json::json!([
        [
            { "type": "text", "text": "took the first item" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "took the second item" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "answered" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[background]
enabled = true

[schedule]
poll_interval = "200ms"
"#;
    let mut harness = AcpTestHarness::spawn(config_toml, Some(script));
    let session_id = harness.new_session();
    {
        let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
        connection
            .execute(
                "INSERT INTO background_tasks \
                 (id, session_id, tool, label, status, outcome, started_at, finished_at) \
                 VALUES (?1, ?2, 'shell_execute', 'sleep 900', 'canceled', NULL, ?3, ?3)",
                rusqlite::params![
                    uuid::Uuid::new_v4().to_string(),
                    &session_id,
                    chrono::Utc::now().to_rfc3339(),
                ],
            )
            .expect("seed the canceled task");
    }

    // Each pass of the watcher looks at the outcomes of every session the process holds, and a
    // turn of the report's own would be admitted by the time the session has served what the
    // pass told it.
    let control = harness.new_session();
    harness.wait_out_a_watcher_pass(&control, &session_id);
    {
        assert_eq!(
            turn_count(&harness.database(), &session_id),
            0,
            "a cancellation must open no turn of its own"
        );
        let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
        let messages: i64 = connection
            .query_row(
                "SELECT count(*) FROM messages WHERE session_id = ?1",
                rusqlite::params![&session_id],
                |row| row.get(0),
            )
            .expect("count messages");
        assert_eq!(
            messages, 0,
            "a cancellation must add no message of its own: it would be a turn boundary with no \
             turn behind it"
        );
        let delivered: Option<String> = connection
            .query_row(
                "SELECT delivered_at FROM background_tasks WHERE session_id = ?1",
                rusqlite::params![&session_id],
                |row| row.get(0),
            )
            .expect("read the task");
        assert!(
            delivered.is_none(),
            "and it must stay in the pool for the next real turn to carry"
        );
    }

    // The round no turn of the report's own may have taken is this prompt's.
    let id = harness.prompt(&session_id, "what is in this CSV?");
    let response = harness.await_response(id);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "the prompt must still have a round to run on: {response}"
    );
}

/// The config the background tests run under.
const ACP_BACKGROUND_CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[background]
enabled = true
"#;

/// A terminal, undelivered, unannounced task on `session_id`: exactly what `/task cancel` leaves
/// behind, seeded straight into the store rather than run for real.
fn seed_canceled_task(harness: &AcpTestHarness, session_id: &str) {
    seed_task(
        &harness.database(),
        session_id,
        "shell_execute",
        "sleep 900",
        "canceled",
        None,
    );
}

/// A terminal, undelivered, unannounced task of `tool` on `session_id`, seeded straight into the
/// store at `database` rather than run for real.
fn seed_task(
    database: &Path,
    session_id: &str,
    tool: &str,
    label: &str,
    status: &str,
    outcome: Option<&str>,
) {
    let connection = rusqlite::Connection::open(database).expect("open the store");
    connection
        .execute(
            "INSERT INTO background_tasks \
             (id, session_id, tool, label, status, outcome, started_at, finished_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            rusqlite::params![
                uuid::Uuid::new_v4().to_string(),
                session_id,
                tool,
                label,
                status,
                outcome,
                chrono::Utc::now().to_rfc3339(),
            ],
        )
        .expect("seed the task");
}

/// The cards among `updates` that say a background task reported.
fn report_cards(updates: &[serde_json::Value]) -> Vec<serde_json::Value> {
    updates
        .iter()
        .filter(|update| {
            update["sessionUpdate"] == "tool_call"
                && update["toolCallId"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("background/"))
        })
        .cloned()
        .collect()
}

/// `card` without the two stamps a delivery writes to the task's row once the live card is sent.
fn without_delivery_stamps(card: &serde_json::Value) -> serde_json::Value {
    let mut card = card.clone();
    if let Some(task) = card
        .pointer_mut("/_meta/background/task")
        .and_then(serde_json::Value::as_object_mut)
    {
        task.remove("announced_at");
        task.remove("delivered_at");
    }
    card
}

/// The text of each block of `card`'s content.
fn card_texts(card: &serde_json::Value) -> Vec<String> {
    card["content"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|block| {
            block["content"]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// The `session/update` payloads among `lines` of the kind `kind`.
fn updates_of_kind(lines: &[String], kind: &str) -> Vec<serde_json::Value> {
    lines
        .iter()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .map(|value| value["params"]["update"].clone())
        .filter(|update| update["sessionUpdate"] == kind)
        .collect()
}

/// A canceled task rides the editor's next prompt, in ACP as it does in `meka serve`, and the
/// editor is told what reported in the screen's words: live as a card, and as the same card on a
/// replay. The report the model read is shown nowhere.
///
/// What is under test is what the editor's prompt carries and what the editor is shown, not whether
/// `sleep` works.
#[test]
fn a_canceled_task_rides_the_editors_next_prompt() {
    let script = serde_json::json!([[
        { "type": "text", "text": "answered" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_BACKGROUND_CONFIG, Some(script));
    let session_id = harness.new_session();
    seed_canceled_task(&harness, &session_id);

    let id = harness.prompt(&session_id, "what is in this CSV?");
    // Read to the response by hand, keeping the updates on the way: what reported is said to the
    // editor during the prompt.
    let needle = format!("\"id\":{id}");
    let lines = read_until_with_dispatch(
        &mut harness.reader,
        &mut harness.stdin,
        Instant::now() + harness.window,
        |_| None,
        |line| response_matches(line, &needle),
    );
    let response: serde_json::Value = lines
        .iter()
        .find(|line| response_matches(line, &needle))
        .and_then(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| panic!("no response for id={id}; transcript:\n{}", lines.join("")));
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "the prompt must run: {response}"
    );
    assert!(
        updates_of_kind(&lines, "user_message_chunk").is_empty(),
        "neither the report nor the editor's own words are shown as a user turn; transcript:\n{}",
        lines.join("")
    );
    let cards = report_cards(&updates_of_kind(&lines, "tool_call"));
    assert_eq!(
        cards.len(),
        1,
        "what reported is said once, as a card; transcript:\n{}",
        lines.join("")
    );
    let title = cards[0]["title"].as_str().unwrap_or_default();
    assert!(
        title.starts_with("Background task ") && title.contains("was canceled"),
        "in the screen's words: {cards:?}"
    );
    assert!(
        !updates_of_kind(&lines, "agent_message_chunk")
            .iter()
            .any(|update| update["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("Background task"))),
        "and not among the reply's words; transcript:\n{}",
        lines.join("")
    );
    assert!(
        !lines.iter().any(|line| line.contains("[Background task")),
        "the report the model read is shown nowhere; transcript:\n{}",
        lines.join("")
    );

    // The replay sends the same card where the report landed, from the task rows.
    harness.close_session(&session_id);
    let cwd = harness.work_dir();
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(response["result"].is_object(), "{response}");
    let replayed: Vec<serde_json::Value> = updates
        .iter()
        .map(|value| value["params"]["update"].clone())
        .collect();
    let replayed = report_cards(&replayed);
    assert_eq!(replayed.len(), 1, "updates:\n{updates:#?}");
    assert_eq!(
        without_delivery_stamps(&replayed[0]),
        without_delivery_stamps(&cards[0]),
        "live and replayed, one card"
    );

    let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
    let user_text: String = connection
        .query_row(
            "SELECT content FROM messages WHERE session_id = ?1 AND kind IN ('user', 'user_blocks') \
             ORDER BY id DESC LIMIT 1",
            rusqlite::params![&session_id],
            |row| row.get(0),
        )
        .expect("the prompt's user message");
    assert!(
        user_text.contains("was canceled"),
        "the outcome must ride inside the editor's own prompt: {user_text}"
    );
    assert!(
        user_text.contains("what is in this CSV?"),
        "and the prompt has to still be there: {user_text}"
    );

    let delivered: Option<String> = connection
        .query_row(
            "SELECT delivered_at FROM background_tasks WHERE session_id = ?1",
            rusqlite::params![&session_id],
            |row| row.get(0),
        )
        .expect("read the task");
    assert!(
        delivered.is_some(),
        "and riding a turn is a delivery, so it must be stamped"
    );
}

/// A report is a card to a client that advertised `session.notices` too, and never a `notice`:
/// the stage direction as its title, what was started as its content, and the task itself under
/// `_meta.background`. A task that did not complete closes its card as failed.
#[test]
fn a_background_report_is_a_card_and_never_a_notice() {
    let script = serde_json::json!([[
        { "type": "text", "text": "answered" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        ACP_BACKGROUND_CONFIG,
        Some(script),
        serde_json::json!({"session": {"notices": {}}}),
    );
    let session_id = harness.new_session();
    seed_canceled_task(&harness, &session_id);

    let id = harness.prompt(&session_id, "what is in this CSV?");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    let updates: Vec<serde_json::Value> = updates
        .iter()
        .map(|value| value["params"]["update"].clone())
        .collect();
    assert!(
        !updates
            .iter()
            .any(|update| update["sessionUpdate"] == "notice"),
        "a report is no notice: {updates:#?}"
    );
    let cards = report_cards(&updates);
    assert_eq!(cards.len(), 1, "updates:\n{updates:#?}");
    let card = &cards[0];
    let title = card["title"].as_str().unwrap_or_default();
    assert!(
        title.starts_with("Background task ") && title.contains("was canceled"),
        "the title is the screen's direction: {card}"
    );
    assert_eq!(
        card["status"], "failed",
        "a card has no canceled status: {card}"
    );
    assert_eq!(
        card_texts(card),
        ["```console\nsleep 900\n```"],
        "what was started, and no outcome where the task left none: {card}"
    );
    let task = &card["_meta"]["background"]["task"];
    assert_eq!(task["status"], "canceled", "{card}");
    assert_eq!(task["label"], "sleep 900", "{card}");
    assert_eq!(task["tool"], "shell_execute", "{card}");
    assert!(
        !updates.iter().any(|update| {
            update["sessionUpdate"] == "user_message_chunk"
                || update["content"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Background task"))
        }),
        "the card replaces every chunk: {updates:#?}"
    );
}

/// Each task of a report has a card of its own, closed as the task ended and holding what the
/// task returned: a command's output as a console block, any other tool's as its text. A replay
/// after the store let the task rows go has one bare card to say a report landed there.
#[test]
fn a_report_card_holds_what_each_task_returned() {
    let script = serde_json::json!([[
        { "type": "text", "text": "answered" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_BACKGROUND_CONFIG, Some(script));
    let session_id = harness.new_session();
    let database = harness.database();
    seed_task(
        &database,
        &session_id,
        "agent_spawn",
        "summarize the log",
        "completed",
        Some("# Findings\n\nAll **good**."),
    );
    seed_task(
        &database,
        &session_id,
        "shell_execute",
        "make check",
        "failed",
        Some("error: boom\n\nExit code: 2"),
    );

    let id = harness.prompt(&session_id, "carry on");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let updates: Vec<serde_json::Value> = updates
        .iter()
        .map(|value| value["params"]["update"].clone())
        .collect();
    let cards = report_cards(&updates);
    assert_eq!(cards.len(), 2, "one card per task: {updates:#?}");
    let card_of = |tool: &str| {
        cards
            .iter()
            .find(|card| card["_meta"]["background"]["task"]["tool"] == tool)
            .unwrap_or_else(|| panic!("no card for the {tool} task: {cards:#?}"))
    };

    let report = card_of("agent_spawn");
    assert_eq!(report["status"], "completed", "{report}");
    assert!(
        report["title"]
            .as_str()
            .is_some_and(|title| title.contains("finished")),
        "{report}"
    );
    assert_eq!(
        card_texts(report),
        [
            "agent_spawn summarize the log",
            "# Findings\n\nAll **good**."
        ],
        "what was started, in its call's words, then what it returned: {report}"
    );

    let command = card_of("shell_execute");
    assert_eq!(command["status"], "failed", "{command}");
    assert!(
        command["title"]
            .as_str()
            .is_some_and(|title| title.contains("failed")),
        "{command}"
    );
    assert_eq!(
        card_texts(command),
        [
            "```console\nmake check\n```",
            "```console\nerror: boom\n\nExit code: 2\n```"
        ],
        "a command and its output are console blocks: {command}"
    );

    harness.close_session(&session_id);
    rusqlite::Connection::open(&database)
        .expect("open the store")
        .execute(
            "DELETE FROM background_tasks WHERE session_id = ?1",
            rusqlite::params![&session_id],
        )
        .expect("let the task rows go");
    let cwd = harness.work_dir();
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(response["result"].is_object(), "{response}");
    let replayed: Vec<serde_json::Value> = updates
        .iter()
        .map(|value| value["params"]["update"].clone())
        .collect();
    let replayed = report_cards(&replayed);
    assert_eq!(
        replayed.len(),
        1,
        "one bare card for the report: {updates:#?}"
    );
    assert_eq!(
        replayed[0]["title"], "Background task report",
        "{replayed:?}"
    );
    assert_eq!(replayed[0]["status"], "completed", "{replayed:?}");
    assert!(card_texts(&replayed[0]).is_empty(), "{replayed:?}");
}

/// A report a running turn reads at a round boundary is a card where it landed: behind the
/// round's own calls and ahead of the reply. The task ends while the turn waits on an approval
/// prompt, which is what puts the report at that boundary and nowhere else.
#[test]
fn a_report_read_mid_turn_is_a_card_where_it_landed() {
    let config_toml = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
approvals = true
enabled = ["read", "unrestricted"]

[background]
enabled = true
"#;
    let mut harness = AcpTestHarness::builder()
        .config(config_toml)
        .pre_spawn(|config_dir| {
            let target = work_dir_beside(config_dir).join("written.txt");
            serde_json::json!([
                [
                    { "type": "tool_use_start", "id": "call_write", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": target.to_str().unwrap(), "content": "x" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "carried on" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let session_id = harness.new_session();
    let database = harness.database();
    let id = harness.prompt(&session_id, "write it");

    let mut prompted = false;
    let (updates, response) = harness.collect_updates_with_dispatch(&session_id, id, |value| {
        if value["method"] != "session/request_permission" {
            return None;
        }
        prompted = true;
        seed_task(
            &database,
            &session_id,
            "agent_spawn",
            "summarize the log",
            "completed",
            Some("all good"),
        );
        Some(serde_json::json!({
            "jsonrpc": "2.0",
            "id": value["id"].clone(),
            "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } }
        }))
    });
    assert!(prompted, "the premise: the write asks first; {updates:#?}");
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    let updates: Vec<serde_json::Value> = updates
        .iter()
        .map(|value| value["params"]["update"].clone())
        .collect();
    let place = |found: &dyn Fn(&serde_json::Value) -> bool, what: &str| {
        updates
            .iter()
            .position(found)
            .unwrap_or_else(|| panic!("no {what}: {updates:#?}"))
    };
    let written = place(
        &|update| update["toolCallId"] == "call_write" && update["status"] == "completed",
        "completed write",
    );
    let card = place(
        &|update| !report_cards(std::slice::from_ref(update)).is_empty(),
        "report card",
    );
    let reply = place(&|update| update["content"]["text"] == "carried on", "reply");
    assert!(
        written < card && card < reply,
        "the card sits behind the round's call and ahead of the reply: {updates:#?}"
    );
    assert_eq!(report_cards(&updates).len(), 1, "{updates:#?}");
    assert_eq!(updates[card]["status"], "completed", "{updates:#?}");
    assert_eq!(
        card_texts(&updates[card]),
        ["agent_spawn summarize the log", "all good"],
        "{updates:#?}"
    );
}

/// `session/fork` refuses a source this editor is prompting, as it refuses one another process is
/// writing and for the same reason: the turn persisted its prompt before the provider answered,
/// so the copy would end on a prompt nothing answered. `InvalidParams`, the answer a second prompt
/// on the session gets.
#[test]
fn acp_session_fork_refuses_a_source_with_a_prompt_in_flight() {
    // The leading chunk is the starting gun: the fork is sent once it has been seen, so the turn
    // is parked in the sleep and holds the conversation.
    let turn = [
        serde_json::json!({ "type": "text", "text": "starting..." }),
        serde_json::json!({ "type": "sleep", "ms": 1500 }),
        serde_json::json!({ "type": "text", "text": "done" }),
        serde_json::json!({ "type": "message_end", "stop_reason": "end_turn" }),
    ];
    let mut harness =
        AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(serde_json::json!([turn])));
    let source_id = harness.new_session();
    let prompt = harness.prompt(&source_id, "slow one");
    let seen = read_until(&mut harness.reader, window(15), |line| {
        line.contains("starting...")
    });
    assert!(
        seen.iter().any(|line| line.contains("starting...")),
        "the premise: the turn must be under way before the fork is sent"
    );

    let refused = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": source_id,
            "cwd": harness.config_dir(),
            "mcpServers": [],
        }),
    );
    assert_invalid_params(&refused, "session/fork on a source with a prompt in flight");
    let detail = refused["error"]["data"].as_str().unwrap_or_default();
    assert!(
        detail.contains("turn is in flight") && detail.contains("fork"),
        "the refusal names what it refused and why: {refused}"
    );

    let (_updates, response) = harness.collect_updates(&source_id, prompt);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "and the turn it declined to interrupt completes; got: {response}",
    );

    let store = rusqlite::Connection::open(harness.database()).expect("open the store");
    let sessions: i64 = store
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .expect("count");
    assert_eq!(sessions, 1, "no copy was written");
    let messages: i64 = store
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .expect("count");
    assert_eq!(
        messages, 2,
        "the source's conversation is what the turn alone produced"
    );
    drop(store);

    // Between turns the same request forks.
    let forked = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": source_id,
            "cwd": harness.config_dir(),
            "mcpServers": [],
        }),
    );
    assert!(
        forked["result"]["sessionId"].is_string(),
        "a source between turns forks: {forked}"
    );
}

/// `session/fork` refuses a source another process is writing, as `meka session fork` and
/// `POST /v1/sessions/{id}/fork` do: a copy taken mid-turn ends on a user message nothing
/// answered. A source this editor has open is its own and is not probed; one it has closed is, and
/// a second descriptor from this test stands in for the other process.
#[test]
fn acp_session_fork_refuses_a_source_another_process_holds() {
    let turn = [
        serde_json::json!({ "type": "text", "text": "ok" }),
        serde_json::json!({ "type": "message_end", "stop_reason": "end_turn" }),
    ];
    let mut harness =
        AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(serde_json::json!([turn])));

    let source_id = harness.new_session();
    let id = harness.prompt(&source_id, "seed");
    harness.collect_updates(&source_id, id);
    let closed = harness.request(
        "session/close",
        serde_json::json!({ "sessionId": source_id }),
    );
    assert!(closed["error"].is_null(), "session/close failed: {closed}");

    let lock_path = harness
        .install
        .data_dir()
        .join("locks")
        .join(format!("{source_id}.lock"));
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap_or_else(|error| panic!("open {}: {error}", lock_path.display()));
    held.try_lock()
        .expect("the closed session's lock is free for this test to take");

    let refused = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": source_id,
            "cwd": harness.config_dir(),
            "mcpServers": [],
        }),
    );
    assert_invalid_params(&refused, "session/fork on a source another process holds");
    let detail = refused["error"]["data"].as_str().unwrap_or_default();
    assert!(
        detail.contains("another process") && detail.contains(&source_id),
        "the refusal must say who has it and name the source: {refused}"
    );
    let listed = harness.request("session/list", serde_json::json!({}));
    assert_eq!(
        listed["result"]["sessions"].as_array().map(Vec::len),
        Some(1),
        "and no copy was left behind: {listed}"
    );

    // Unlocked rather than closed: a child another test's thread is spawning holds a copy of the
    // descriptor until it execs, and the lock with it.
    held.unlock().expect("the test gives up the lock");
    drop(held);
    let forked = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": source_id,
            "cwd": harness.config_dir(),
            "mcpServers": [],
        }),
    );
    assert!(
        forked["result"]["sessionId"].is_string(),
        "a released source forks: {forked}"
    );
}

/// `session/fork` whose copy cannot be opened answers why and leaves no copy under an id the
/// editor was never told: here the source's row names a profile this configuration lacks.
#[test]
fn acp_session_fork_whose_copy_cannot_be_opened_leaves_no_copy() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    let source_id = harness.new_session();
    let connection = rusqlite::Connection::open(harness.database()).expect("open the store");
    let moved = connection
        .execute("UPDATE sessions SET profile = 'retired' WHERE id = ?1", [
            &source_id,
        ])
        .expect("repin the session");
    assert_eq!(moved, 1, "the repin matched no row");
    drop(connection);

    let refused = harness.request(
        "session/fork",
        serde_json::json!({
            "sessionId": source_id,
            "cwd": harness.config_dir(),
            "mcpServers": [],
        }),
    );
    assert_invalid_params(&refused, "session/fork whose copy cannot be opened");
    assert_eq!(
        refused["error"]["data"], "no profile named 'retired' (configured: mock)",
        "{refused}"
    );
    assert_eq!(sessions_listed(&mut harness), Some(1), "no copy is left");
}

/// How many sessions `session/list` answers with.
fn sessions_listed(harness: &mut AcpTestHarness) -> Option<usize> {
    let listed = harness.request("session/list", serde_json::json!({}));
    listed["result"]["sessions"].as_array().map(Vec::len)
}

/// A session with one turn behind it, which the editor has closed.
fn closed_session_with_a_turn() -> (AcpTestHarness, String) {
    let turn = [
        serde_json::json!({ "type": "text", "text": "ok" }),
        serde_json::json!({ "type": "message_end", "stop_reason": "end_turn" }),
    ];
    let mut harness =
        AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(serde_json::json!([turn])));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "seed");
    harness.collect_updates(&session_id, id);
    let closed = harness.close_session(&session_id);
    assert!(closed["error"].is_null(), "session/close failed: {closed}");
    (harness, session_id)
}

/// `session/delete` is advertised, and a stored session is deleted with its rows and leaves the
/// listing; an id no session has, whatever its shape (the one just deleted, one that is not an id
/// Meka issues), is answered as deleted too, as the protocol asks of a session that never existed.
#[test]
fn acp_session_delete_deletes_a_stored_session_and_answers_one_already_gone_alike() {
    let (mut harness, session_id) = closed_session_with_a_turn();
    let initialized = harness.request("initialize", serde_json::json!({ "protocolVersion": 1 }));
    assert!(
        initialized["result"]["agentCapabilities"]["sessionCapabilities"]["delete"].is_object(),
        "expected delete to be advertised; got: {initialized}",
    );

    let deleted = harness.request(
        "session/delete",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert_eq!(deleted["result"], serde_json::json!({}), "{deleted}");
    assert_eq!(sessions_listed(&mut harness), Some(0));
    let store = rusqlite::Connection::open(harness.database()).expect("open the store");
    let rows: i64 = store
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .expect("count");
    assert_eq!(rows, 0, "its row went with it");
    drop(store);

    let again = harness.request(
        "session/delete",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert_eq!(again["result"], serde_json::json!({}), "{again}");
    let malformed = harness.request(
        "session/delete",
        serde_json::json!({ "sessionId": "not-a-session" }),
    );
    assert_eq!(malformed["result"], serde_json::json!({}), "{malformed}");
}

/// `session/delete` refuses a session with a turn in flight in the runtime's words, and deletes
/// nothing: the turn, held on an approval the editor has yet to answer, goes on to its end.
#[test]
fn acp_session_delete_refuses_a_session_with_a_turn_in_flight() {
    let config_toml = format!(
        "{ACP_INVALID_PARAMS_CONFIG}\n[permissions]\ndefault = \"read\"\napprovals = \
         true\nenabled = [\"read\", \"unrestricted\"]\n"
    );
    let mut harness = AcpTestHarness::builder()
        .config(&config_toml)
        .pre_spawn(|config_dir| {
            let target = work_dir_beside(config_dir).join("out.txt");
            serde_json::json!([
                [
                    { "type": "tool_use_start", "id": "call_write", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": target.to_str().unwrap(), "content": "hello" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let session_id = harness.new_session();
    let prompt = harness.prompt(&session_id, "write the file");
    let asked = read_until(&mut harness.reader, window(15), |line| {
        line.contains("session/request_permission")
    });
    let permission = asked
        .last()
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|value| value["method"] == "session/request_permission")
        .unwrap_or_else(|| panic!("the premise: the turn waits on an approval: {asked:?}"));

    let refused = harness.request(
        "session/delete",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert_invalid_params(
        &refused,
        "session/delete of a session with a turn in flight",
    );
    assert_eq!(
        refused["error"]["data"],
        "cannot delete the session while a turn is in flight; cancel it first",
        "{refused}"
    );

    let answer = serde_json::json!({
        "jsonrpc": "2.0",
        "id": permission["id"].clone(),
        "result": { "outcome": { "outcome": "selected", "optionId": "reject_once" } }
    });
    writeln!(harness.stdin, "{answer}").expect("answer the approval");
    let (_updates, response) = harness.collect_updates(&session_id, prompt);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(sessions_listed(&mut harness), Some(1), "the session stays");
}

/// `session/delete` refuses a session another process holds, as `session/fork` refuses such a
/// source, and deletes nothing; once it is let go, the delete goes through.
#[test]
fn acp_session_delete_refuses_a_session_another_process_holds() {
    let (mut harness, session_id) = closed_session_with_a_turn();
    let lock_path = harness
        .install
        .data_dir()
        .join("locks")
        .join(format!("{session_id}.lock"));
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap_or_else(|error| panic!("open {}: {error}", lock_path.display()));
    held.try_lock()
        .expect("the closed session's lock is free for this test to take");

    let refused = harness.request(
        "session/delete",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert_invalid_params(
        &refused,
        "session/delete of a session another process holds",
    );
    let detail = refused["error"]["data"].as_str().unwrap_or_default();
    assert!(
        detail.contains("another process") && detail.contains(&session_id),
        "the refusal says who has it and names the session: {refused}"
    );
    assert_eq!(sessions_listed(&mut harness), Some(1), "the session stays");

    // Unlocked rather than closed, as the fork's test says.
    held.unlock().expect("the test gives up the lock");
    drop(held);
    let deleted = harness.request(
        "session/delete",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert_eq!(deleted["result"], serde_json::json!({}), "{deleted}");
}

/// `session/delete` deletes a session the editor has open as any other, and the requests naming it
/// from then on are answered as they are for a session that never was.
#[test]
fn acp_session_delete_of_a_session_the_editor_has_open_leaves_it_unknown_to_the_editor() {
    let turn = [
        serde_json::json!({ "type": "text", "text": "ok" }),
        serde_json::json!({ "type": "message_end", "stop_reason": "end_turn" }),
    ];
    let mut harness =
        AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(serde_json::json!([turn])));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "seed");
    harness.collect_updates(&session_id, id);

    let deleted = harness.request(
        "session/delete",
        serde_json::json!({ "sessionId": session_id }),
    );
    assert_eq!(deleted["result"], serde_json::json!({}), "{deleted}");
    assert_eq!(sessions_listed(&mut harness), Some(0));

    let never = "00000000-0000-0000-0000-000000000000";
    // Closing is idempotent in the protocol, so a close of either is answered as closed.
    for id in [session_id.as_str(), never] {
        let closed = harness.close_session(id);
        assert_eq!(closed["result"], serde_json::json!({}), "{closed}");
    }
    let cwd = harness.work_dir();
    let asks = |id: &str| {
        [
            (
                "session/prompt",
                serde_json::json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "hi" }] }),
            ),
            (
                "session/load",
                serde_json::json!({ "sessionId": id, "cwd": cwd, "mcpServers": [] }),
            ),
        ]
    };
    let words = |answer: &serde_json::Value, id: &str| {
        answer["error"]["data"]
            .as_str()
            .unwrap_or_default()
            .replace(id, "<id>")
    };
    for ((method, named), (_, unknown)) in asks(&session_id).into_iter().zip(asks(never)) {
        let named = harness.request(method, named);
        assert_invalid_params(&named, method);
        let unknown = harness.request(method, unknown);
        assert_eq!(
            words(&named, &session_id),
            words(&unknown, never),
            "{method}: {named}"
        );
    }
}

/// The project picker is offered only where the store has a project, read at every build so one
/// added while the editor runs is offered on the next session; picking one moves the session's
/// row, the empty entry takes it off, and an unknown name is refused without moving it.
#[test]
fn acp_offers_the_project_picker_only_with_projects_and_a_pick_moves_the_row() {
    const CONFIG: &str = r#"
default_profile = "mock"

[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "read"
enabled = ["read", "unrestricted"]
"#;
    let mut harness = AcpTestHarness::spawn(CONFIG, None);
    let cwd = harness.config_dir();
    let created = harness.request(
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
    );
    let ids: Vec<String> = created["result"]["configOptions"]
        .as_array()
        .unwrap_or_else(|| panic!("no configOptions: {created}"))
        .iter()
        .map(|option| option["id"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(!ids.iter().any(|id| id == "project"), "{ids:?}");

    for project in ["webdev", "movie"] {
        let added = harness
            .install
            .meka(&["project", "add", project])
            .output()
            .expect("run meka project add");
        assert!(
            added.status.success(),
            "{}",
            String::from_utf8_lossy(&added.stderr)
        );
    }
    let created = harness.request(
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
    );
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    let project_option = |response: &serde_json::Value| -> serde_json::Value {
        response["result"]["configOptions"]
            .as_array()
            .unwrap_or_else(|| panic!("no configOptions: {response}"))
            .iter()
            .find(|option| option["id"] == "project")
            .unwrap_or_else(|| panic!("no project option: {response}"))
            .clone()
    };
    let option = project_option(&created);
    assert_eq!(
        option["currentValue"], "",
        "a new session is on no project: {option}"
    );
    let offered: Vec<String> = option["options"]
        .as_array()
        .expect("select options")
        .iter()
        .map(|option| option["value"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(offered, vec![
        String::new(),
        "movie".to_string(),
        "webdev".to_string()
    ]);

    let switched = harness.request(
        "session/set_config_option",
        serde_json::json!({ "sessionId": session_id, "configId": "project", "value": "webdev" }),
    );
    assert_eq!(
        project_option(&switched)["currentValue"],
        "webdev",
        "{switched}"
    );
    let refused = harness.request(
        "session/set_config_option",
        serde_json::json!({ "sessionId": session_id, "configId": "project", "value": "ghost" }),
    );
    assert!(refused["error"].is_object(), "{refused}");
    assert!(
        refused["error"]
            .to_string()
            .contains("no project named 'ghost'"),
        "{refused}"
    );
    let cleared = harness.request(
        "session/set_config_option",
        serde_json::json!({ "sessionId": session_id, "configId": "project", "value": "" }),
    );
    assert_eq!(project_option(&cleared)["currentValue"], "", "{cleared}");
}

/// `path` as Meka records and prints a directory: canonical, without the `\\?\` prefix Windows'
/// `canonicalize` adds, which is the one spelling Meka never produces.
fn canonical_spelling(path: &Path) -> std::path::PathBuf {
    let canonical = std::fs::canonicalize(path).expect("canonicalize the path");
    let text = canonical.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(stripped) => std::path::PathBuf::from(stripped),
        None => canonical,
    }
}

/// `name` made under `root`, in the spelling the directory acceptor records.
fn made_directory(root: &Path, name: &str) -> std::path::PathBuf {
    let directory = root.join(name);
    std::fs::create_dir_all(&directory).expect("make the directory");
    canonical_spelling(&directory)
}

/// The `session/list` row for `session_id`.
fn listed_session(harness: &mut AcpTestHarness, session_id: &str) -> serde_json::Value {
    let listed = harness.request("session/list", serde_json::json!({}));
    listed["result"]["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("session/list failed: {listed}"))
        .iter()
        .find(|row| row["sessionId"] == session_id)
        .unwrap_or_else(|| panic!("session {session_id} is not listed: {listed}"))
        .clone()
}

/// The kind of each of `updates`, in order.
fn update_kinds(updates: &[serde_json::Value]) -> Vec<String> {
    updates
        .iter()
        .map(|update| {
            update["params"]["update"]["sessionUpdate"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// The option `id` among a `configOptions` list.
fn option_of(options: &serde_json::Value, id: &str) -> serde_json::Value {
    options
        .as_array()
        .unwrap_or_else(|| panic!("no configOptions: {options}"))
        .iter()
        .find(|option| option["id"] == id)
        .unwrap_or_else(|| panic!("no {id} option: {options}"))
        .clone()
}

/// Whether `line` is a `session/update` of `kind` for `session_id`.
fn is_update_of(line: &str, session_id: &str, kind: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line).is_ok_and(|value| {
        value["method"] == "session/update"
            && value["params"]["sessionId"] == session_id
            && value["params"]["update"]["sessionUpdate"] == kind
    })
}

/// The text of each `agent_message_chunk` among `updates`.
fn chunk_texts<'a>(updates: impl IntoIterator<Item = &'a serde_json::Value>) -> Vec<String> {
    updates
        .into_iter()
        .map(|update| &update["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|update| update["content"]["text"].as_str())
        .map(str::to_string)
        .collect()
}

/// Plant one followup for `session_id` per body, in one transaction, so the session's inbox reads
/// them together or not at all.
fn plant_inbox_items_together(database: &Path, session_id: &str, bodies: &[&str]) {
    let mut connection = rusqlite::Connection::open(database).expect("open the store");
    let transaction = connection.transaction().expect("begin the transaction");
    for body in bodies {
        transaction
            .execute(
                "INSERT INTO inbox_items (id, session_id, class, source, body, created_at) \
                 VALUES (?1, ?2, 'followup', 'test', ?3, ?4)",
                rusqlite::params![
                    uuid::Uuid::new_v4().to_string(),
                    session_id,
                    body,
                    chrono::Utc::now().to_rfc3339()
                ],
            )
            .expect("plant an inbox item");
    }
    transaction.commit().expect("commit the items");
}

/// Two profiles and two levels, for the tests of what a change of the session's settings sends.
const ACP_SETTINGS_CONFIG: &str = r#"
default_profile = "mock"

[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[accounts.other]
backend = "openai-responses"

[profiles.other]
account = "other"
model = "gpt-5.6-sol"

[permissions]
default = "read"
enabled = ["read", "workspace"]
"#;

/// `session/load` and `session/resume` move the row to the editor's directory and roots, which
/// `session/list` reports, and the roots a reopening names are the whole list, so an empty one
/// clears them. A reopening that names what the row already says writes nothing, so a load does
/// not reorder the editor's own listing.
#[test]
fn a_load_or_resume_records_the_editor_s_directory_and_roots_for_the_listing() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    let session_id = harness.new_session();
    let root = harness.install.root().to_path_buf();
    let loaded_in = made_directory(&root, "loaded");
    let first_root = made_directory(&root, "first-root");
    let second_root = made_directory(&root, "second-root");
    let resumed_in = made_directory(&root, "resumed");

    assert!(harness.close_session(&session_id)["result"].is_object());
    let loaded = harness.request(
        "session/load",
        serde_json::json!({
            "sessionId": session_id,
            "cwd": loaded_in,
            "mcpServers": [],
            "additionalDirectories": [first_root, second_root],
        }),
    );
    assert!(loaded["result"].is_object(), "the load succeeds: {loaded}");
    let row = listed_session(&mut harness, &session_id);
    assert_eq!(
        row["cwd"],
        serde_json::json!(loaded_in),
        "the load's directory: {row}"
    );
    assert_eq!(
        row["additionalDirectories"],
        serde_json::json!([first_root, second_root]),
        "the load's roots: {row}"
    );

    assert!(harness.close_session(&session_id)["result"].is_object());
    let resumed = harness.request(
        "session/resume",
        serde_json::json!({
            "sessionId": session_id,
            "cwd": resumed_in,
            "mcpServers": [],
            "additionalDirectories": [],
        }),
    );
    assert!(
        resumed["result"].is_object(),
        "the resume succeeds: {resumed}"
    );
    let row = listed_session(&mut harness, &session_id);
    assert_eq!(
        row["cwd"],
        serde_json::json!(resumed_in),
        "the resume's directory: {row}"
    );
    assert!(
        row["additionalDirectories"].is_null(),
        "an empty list clears the roots: {row}"
    );

    assert!(harness.close_session(&session_id)["result"].is_object());
    let updated_before = listed_session(&mut harness, &session_id)["updatedAt"].clone();
    let reloaded = harness.request(
        "session/load",
        serde_json::json!({
            "sessionId": session_id,
            "cwd": resumed_in,
            "mcpServers": [],
            "additionalDirectories": [],
        }),
    );
    assert!(
        reloaded["result"].is_object(),
        "the reload succeeds: {reloaded}"
    );
    assert_eq!(
        listed_session(&mut harness, &session_id)["updatedAt"],
        updated_before,
        "a load naming what the row already says writes nothing"
    );
}

/// `--additional-workspace-directory` widens every session the process serves and reaches no row:
/// the listing hands the editor back the roots it named and only those, after `session/new` and
/// after `session/load`, while a tool call still writes under the flag's directory.
#[test]
fn the_flag_s_directory_reaches_a_tool_but_not_the_listing() {
    const CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[permissions]
default = "workspace"
enabled = ["read", "workspace"]
"#;
    let mut harness = AcpTestHarness::builder()
        .config(CONFIG)
        .flags(|root| {
            vec![
                "--additional-workspace-directory".into(),
                made_directory(root, "flagged").into_os_string(),
            ]
        })
        .pre_spawn(|config_dir| {
            let reached = config_dir
                .parent()
                .expect("the config dir sits under the temp root")
                .join("flagged")
                .join("reached.txt");
            serde_json::json!([
                [
                    { "type": "tool_use_start", "id": "call_flagged", "name": "file_write" },
                    {
                        "type": "tool_use_end",
                        "input": { "path": reached.to_str().unwrap(), "content": "reached" }
                    },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "done" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let root = harness.install.root().to_path_buf();
    let flagged = made_directory(&root, "flagged");
    let editor_root = made_directory(&root, "editor-root");
    let cwd = harness.work_dir();

    let created = harness.request(
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [], "additionalDirectories": [editor_root] }),
    );
    let session_id = created["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("session/new failed: {created}"))
        .to_string();
    let row = listed_session(&mut harness, &session_id);
    assert_eq!(
        row["additionalDirectories"],
        serde_json::json!([editor_root]),
        "a new session lists the editor's roots alone: {row}"
    );

    let id = harness.prompt(&session_id, "write under the flag's directory");
    let response = harness.await_response(id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(
        std::fs::read_to_string(flagged.join("reached.txt"))
            .ok()
            .as_deref(),
        Some("reached"),
        "the flag's directory is in the session's workspace"
    );

    assert!(harness.close_session(&session_id)["result"].is_object());
    let loaded = harness.request(
        "session/load",
        serde_json::json!({
            "sessionId": session_id,
            "cwd": cwd,
            "mcpServers": [],
            "additionalDirectories": [editor_root],
        }),
    );
    assert!(loaded["result"].is_object(), "the load succeeds: {loaded}");
    let row = listed_session(&mut harness, &session_id);
    assert_eq!(
        row["additionalDirectories"],
        serde_json::json!([editor_root]),
        "a loaded session lists the editor's roots alone: {row}"
    );
}

/// The items one failed inbox turn carried are put off in one notice, said after the notice of the
/// failure, rather than one notice an item.
#[test]
fn a_failed_inbox_turn_of_two_items_says_one_put_off_after_its_failure() {
    let script = serde_json::json!([[
        { "type": "fail_exhausted", "message": "insufficient_quota", "resets_after_secs": 3600 }
    ]]);
    let mut harness = AcpTestHarness::builder()
        .config(&acp_inbox_config())
        .script(script)
        .window(Duration::from_secs(45))
        .build();
    let session_id = harness.new_session();
    plant_inbox_items_together(&harness.database(), &session_id, &[
        "ACP_FIRST_WORDS",
        "ACP_SECOND_WORDS",
    ]);

    let lines = read_until(&mut harness.reader, window(40), |line| {
        line.contains("[Meka] Trying ")
    });
    let updates: Vec<serde_json::Value> = lines
        .iter()
        .filter(|line| is_update_of(line, &session_id, "agent_message_chunk"))
        .map(|line| serde_json::from_str(line).expect("checked above"))
        .collect();
    let mut chunks = chunk_texts(&updates);
    chunks.extend(chunk_texts(&harness.drain_unsolicited_updates(&session_id)));
    let failure = chunks
        .iter()
        .position(|chunk| chunk.starts_with("[Meka warn] The inbox turn failed: "))
        .unwrap_or_else(|| panic!("the failure is said: {chunks:#?}"));
    let put_offs: Vec<usize> = chunks
        .iter()
        .enumerate()
        .filter(|(_, chunk)| chunk.starts_with("[Meka] Trying "))
        .map(|(position, _)| position)
        .collect();
    assert_eq!(put_offs.len(), 1, "one put-off for both items: {chunks:#?}");
    assert!(
        chunks[put_offs[0]].starts_with("[Meka] Trying the 2 messages again at "),
        "the put-off counts what it puts off: {chunks:#?}"
    );
    assert!(
        failure < put_offs[0],
        "the put-off follows the failure: {chunks:#?}"
    );
}

/// `session/set_mode` sends the mode, then the options, both ahead of its response, and nothing
/// after it.
#[test]
fn set_mode_sends_the_mode_then_the_options_before_its_response() {
    let mut harness = AcpTestHarness::spawn(ACP_SETTINGS_CONFIG, None);
    let session_id = harness.new_session();
    // What `session/new` sends after its response, so the window below holds the switch's alone.
    harness.drain_unsolicited_updates(&session_id);

    let id = harness.send_request(
        "session/set_mode",
        serde_json::json!({ "sessionId": session_id, "modeId": "workspace" }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(response["result"].is_object(), "set_mode: {response}");
    assert_eq!(
        update_kinds(&updates),
        ["current_mode_update", "config_option_update"],
        "{updates:#?}"
    );
    assert_eq!(updates[0]["params"]["update"]["currentModeId"], "workspace");
    assert_eq!(
        option_of(
            &updates[1]["params"]["update"]["configOptions"],
            "permission"
        )["currentValue"],
        "workspace",
        "{updates:#?}"
    );
    let after = harness.drain_unsolicited_updates(&session_id);
    assert!(after.is_empty(), "nothing follows the response: {after:#?}");
}

/// `session/set_config_option` answers with the options as they now stand, and pushes no
/// `config_option_update` for the editor's own change: the permission option pushes the mode
/// alone, for the mode picker, and the others push nothing, before their response or after it.
#[test]
fn set_config_option_answers_with_the_options_and_pushes_only_a_mode_change() {
    let mut harness = AcpTestHarness::spawn(ACP_SETTINGS_CONFIG, None);
    let added = harness
        .install
        .meka(&["project", "add", "webdev"])
        .output()
        .expect("run meka project add");
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let session_id = harness.new_session();
    harness.drain_unsolicited_updates(&session_id);

    let changes: [(&str, serde_json::Value, &[&str]); 4] = [
        ("permission", serde_json::json!("workspace"), &[
            "current_mode_update",
        ]),
        ("approvals", serde_json::json!(true), &[]),
        ("profile", serde_json::json!("other"), &[]),
        ("project", serde_json::json!("webdev"), &[]),
    ];
    for (config_id, value, pushed) in changes {
        let mut params =
            serde_json::json!({ "sessionId": session_id, "configId": config_id, "value": value });
        if value.is_boolean() {
            params["type"] = serde_json::json!("boolean");
        }
        let id = harness.send_request("session/set_config_option", params);
        let (updates, response) = harness.collect_updates(&session_id, id);
        assert_eq!(
            option_of(&response["result"]["configOptions"], config_id)["currentValue"],
            value,
            "{config_id}: the response carries the change: {response}"
        );
        assert_eq!(
            update_kinds(&updates),
            pushed,
            "{config_id}: what is pushed before the response: {updates:#?}"
        );
        if let Some(mode) = updates.first() {
            assert_eq!(mode["params"]["update"]["currentModeId"], "workspace");
        }
        let after = harness.drain_unsolicited_updates(&session_id);
        assert!(
            after.is_empty(),
            "{config_id}: nothing follows the response: {after:#?}"
        );
    }
}

/// The title is said once: one `session_info_update`, after the reply's last chunk and before the
/// prompt's response, and none on the turns after.
#[test]
fn the_title_is_said_once_after_the_reply_and_before_the_response() {
    let script = serde_json::json!([
        [
            { "type": "text", "text": "first reply" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "text", "text": "second reply" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();

    let id = harness.prompt(&session_id, "explain the build system");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let kinds = update_kinds(&updates);
    let titles: Vec<usize> = kinds
        .iter()
        .enumerate()
        .filter(|(_, kind)| *kind == "session_info_update")
        .map(|(position, _)| position)
        .collect();
    assert_eq!(titles.len(), 1, "one title, before the response: {kinds:?}");
    let last_chunk = kinds
        .iter()
        .rposition(|kind| kind == "agent_message_chunk")
        .unwrap_or_else(|| panic!("the reply is streamed: {kinds:?}"));
    assert!(
        titles[0] > last_chunk,
        "the title follows the reply: {kinds:?}"
    );
    assert_eq!(
        updates[titles[0]]["params"]["update"]["title"],
        "explain the build system"
    );

    let id = harness.prompt(&session_id, "and once more");
    let (updates, _response) = harness.collect_updates(&session_id, id);
    let mut kinds = update_kinds(&updates);
    kinds.extend(update_kinds(
        &harness.drain_unsolicited_updates(&session_id),
    ));
    assert!(
        !kinds.iter().any(|kind| kind == "session_info_update"),
        "the title is not said again: {kinds:?}"
    );
}

/// `session/close` while the turn waits on an `fs/read_text_file` the editor never answers: the
/// read is abandoned, the turn ends and is answered as canceled, then the close is answered, and
/// the session can be loaded again.
#[test]
fn a_close_abandons_an_unanswered_read_and_the_session_loads_again() {
    const CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"

[acp]
client_filesystem = true
"#;
    let mut harness = AcpTestHarness::builder()
        .config(CONFIG)
        .capabilities(serde_json::json!({
            "fs": { "readTextFile": true, "writeTextFile": true },
            "terminal": false
        }))
        .pre_spawn(|config_dir| {
            let target = fixture_beside(config_dir, "held.txt");
            std::fs::write(&target, "ON DISK\n").expect("write the file");
            serde_json::json!([
                [
                    { "type": "tool_use_start", "id": "call_read", "name": "file_read" },
                    { "type": "tool_use_end", "input": { "path": target.to_str().unwrap() } },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "never reached" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .build();
    let session_id = harness.new_session();
    let prompt_id = harness.prompt(&session_id, "read it");
    let is_the_read = |line: &str| {
        serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|value| value["method"] == "fs/read_text_file")
    };
    let asked = read_until(&mut harness.reader, window(15), is_the_read);
    assert!(
        asked.iter().any(|line| is_the_read(line)),
        "the turn never asked the editor for the file: {asked:#?}"
    );

    let close_id = harness.send_request(
        "session/close",
        serde_json::json!({ "sessionId": session_id }),
    );
    let close_needle = format!("\"id\":{close_id}");
    let prompt_needle = format!("\"id\":{prompt_id}");
    let lines = read_until(&mut harness.reader, window(15), |line| {
        response_matches(line, &close_needle)
    });
    let responses: Vec<serde_json::Value> = lines
        .iter()
        .filter(|line| {
            response_matches(line, &prompt_needle) || response_matches(line, &close_needle)
        })
        .map(|line| serde_json::from_str(line).expect("a response is JSON"))
        .collect();
    assert_eq!(
        responses.len(),
        2,
        "the prompt and the close are both answered: {lines:#?}"
    );
    assert_eq!(
        responses[0]["id"], prompt_id,
        "the turn ends first: {responses:#?}"
    );
    assert_eq!(responses[0]["result"]["stopReason"], "cancelled");
    assert_eq!(responses[1]["id"], close_id);
    assert!(responses[1]["result"].is_object(), "{responses:#?}");

    let store = rusqlite::Connection::open(harness.database()).expect("open the store");
    let turn: (Option<String>, Option<String>) = store
        .query_row(
            "SELECT status, cancel_reason FROM turns WHERE session_id = ?1",
            [&session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the one turn row");
    assert_eq!(
        turn,
        (Some("canceled".to_string()), Some("abandoned".to_string())),
        "the turn is recorded as stopped by its holder letting the session go"
    );
    let result: String = store
        .query_row(
            "SELECT content FROM messages WHERE session_id = ?1 \
             AND content LIKE '%\"tool_result\"%'",
            [&session_id],
            |row| row.get(0),
        )
        .expect("the read's recorded result");
    let result: serde_json::Value = serde_json::from_str(&result).expect("the result is JSON");
    assert_eq!(
        result,
        serde_json::json!([{
            "type": "tool_result",
            "tool_use_id": "call_read",
            "content": [{ "type": "text", "text": "Tool error: the call was interrupted" }],
            "is_error": true
        }]),
        "the abandoned read is recorded as an interrupted call"
    );
    drop(store);

    let loaded = harness.request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": harness.work_dir(), "mcpServers": [] }),
    );
    assert!(
        loaded["result"].is_object(),
        "the closed session loads again: {loaded}"
    );
}

/// A `session/cancel` sent straight after a `session/prompt` that carries an image stops that
/// prompt: the image is decoded on the prompt's way to its turn, which the cancel overtakes.
#[test]
fn a_cancel_straight_after_an_image_prompt_stops_it() {
    let script = serde_json::json!([[
        { "type": "text", "text": "starting..." },
        { "type": "sleep", "ms": 5000 },
        { "type": "text", "text": "done" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    // A real 1x1 PNG, since every attachment is decoded before the turn.
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    let id = harness.send_request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [
                { "type": "text", "text": "what is this?" },
                { "type": "image", "data": png_b64, "mimeType": "image/png" }
            ]
        }),
    );
    harness.cancel(&session_id);
    let response = harness.await_response(id);
    assert_eq!(
        response["result"]["stopReason"], "cancelled",
        "a cancel racing its own image prompt still stops it: {response}"
    );
}

/// A `session/prompt` while an inbox turn holds the session is refused with `InvalidParams`, and
/// the inbox turn runs to its end, the session's one turn.
#[test]
fn a_prompt_during_an_inbox_turn_is_refused_and_the_inbox_turn_finishes() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_wait", "name": "shell_execute" },
            { "type": "tool_use_end", "input": {
                "command": support::wait_for_file_command("released")
            }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "ACP_INBOX_REPLY" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::builder()
        .config(&acp_inbox_config())
        .script(script)
        .window(Duration::from_secs(45))
        .build();
    let session_id = harness.new_session();
    let database = harness.database();
    support::plant_inbox_item(&database, &session_id, "followup", "ACP_INBOX_WORDS");
    let running = read_until(&mut harness.reader, window(40), |line| {
        is_update_of(line, &session_id, "tool_call")
    });
    assert!(
        running
            .iter()
            .any(|line| is_update_of(line, &session_id, "tool_call")),
        "the inbox turn never reached its call: {running:#?}"
    );

    let refused_id = harness.prompt(&session_id, "ACP_REFUSED_WORDS");
    let refused = harness.await_response(refused_id);
    assert_invalid_params(&refused, "a prompt during an inbox turn");
    assert!(
        refused["error"].to_string().contains("turn is in flight"),
        "the refusal says what holds the session: {refused}"
    );

    std::fs::write(harness.work_dir().join("released"), "").expect("release the call");
    let replied = read_until(&mut harness.reader, window(40), |line| {
        line.contains("ACP_INBOX_REPLY")
    });
    assert!(
        replied.iter().any(|line| line.contains("ACP_INBOX_REPLY")),
        "the inbox turn's reply reaches the editor: {replied:#?}"
    );
    let turns = || -> Vec<(String, Option<String>, Option<String>)> {
        let store = rusqlite::Connection::open(&database).expect("open the store");
        let mut statement = store
            .prepare(
                "SELECT source, status, ended_at FROM turns WHERE session_id = ?1 ORDER BY rowid",
            )
            .expect("prepare");
        statement
            .query_map([&session_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .expect("read the turns")
            .collect::<Result<_, _>>()
            .expect("each turn")
    };
    support::wait_until(
        "the inbox turn's row to end",
        Duration::from_secs(40),
        || turns().iter().any(|(_, _, ended_at)| ended_at.is_some()),
    );
    let turns: Vec<(String, Option<String>)> = turns()
        .into_iter()
        .map(|(source, status, _)| (source, status))
        .collect();
    assert_eq!(
        turns,
        [("inbox".to_string(), Some("succeeded".to_string()))],
        "the inbox turn ran to its end, and the refused prompt opened none"
    );
}

/// What an opening request makes the editor see, in order: the kind of each `session/update` for
/// the session it opens, with `response` where its response came, and the updates said after the
/// response read up to a `session/list` sent behind it. `session` names the session for a request
/// whose response does not.
fn opening_order(
    harness: &mut AcpTestHarness,
    method: &str,
    params: serde_json::Value,
    session: Option<&str>,
) -> (Vec<String>, serde_json::Value) {
    let id = harness.send_request(method, params);
    let needle = format!("\"id\":{id}");
    let lines = read_until(&mut harness.reader, window(15), |line| {
        response_matches(line, &needle)
    });
    let values: Vec<serde_json::Value> = lines
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let response = values
        .iter()
        .find(|value| value["id"] == id && value.get("method").is_none())
        .unwrap_or_else(|| panic!("no response to {method}: {lines:#?}"))
        .clone();
    let session = session
        .map(str::to_string)
        .or_else(|| response["result"]["sessionId"].as_str().map(str::to_string))
        .unwrap_or_else(|| panic!("{method} names no session: {response}"));
    let ahead: Vec<serde_json::Value> = values
        .into_iter()
        .filter(|value| {
            value["method"] == "session/update" && value["params"]["sessionId"] == session
        })
        .collect();
    let mut kinds = update_kinds(&ahead);
    kinds.push("response".to_string());
    kinds.extend(update_kinds(&harness.drain_unsolicited_updates(&session)));
    (kinds, response)
}

/// Each way a session is opened says its updates in one order against its response: a new
/// session and a fork after it, since the editor learns the id from it; a load before it, its
/// plan and its gauge first and its history next; a resume before it, with no history.
#[test]
fn each_opening_says_its_updates_in_order_against_its_response() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_add", "name": "checklist_add" },
            { "type": "tool_use_end", "input": { "items": ["Only"] } },
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "tool_use_start", "id": "call_wait", "name": "checklist_edit" },
            { "type": "tool_use_end", "input": {
                "id": 1, "status": "deferred", "reason": "waits on a person"
            }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "planned" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_WINDOWED_CONFIG, Some(script));
    let cwd = harness.work_dir();

    let (kinds, created) = opening_order(
        &mut harness,
        "session/new",
        serde_json::json!({ "cwd": cwd, "mcpServers": [] }),
        None,
    );
    assert_eq!(
        kinds,
        ["response", "available_commands_update", "usage_update"],
        "session/new: {created}"
    );
    let session_id = created["result"]["sessionId"]
        .as_str()
        .expect("the new session's id")
        .to_string();
    let id = harness.prompt(&session_id, "plan one thing");
    let (_updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    let (kinds, forked) = opening_order(
        &mut harness,
        "session/fork",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
        None,
    );
    // What goes ahead of the response names an id the editor has not been given, and it drops it.
    let responded = kinds
        .iter()
        .position(|kind| kind == "response")
        .expect("the response is among them");
    assert_eq!(
        kinds[responded..],
        [
            "response",
            "session_info_update",
            "available_commands_update",
            "plan",
            "usage_update"
        ],
        "session/fork: {forked}"
    );

    assert!(harness.close_session(&session_id)["result"].is_object());
    let (kinds, loaded) = opening_order(
        &mut harness,
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
        Some(&session_id),
    );
    assert!(loaded["result"].is_object(), "session/load: {loaded}");
    assert_eq!(
        kinds[..2],
        ["plan", "usage_update"],
        "session/load: {kinds:?}"
    );
    assert_eq!(
        kinds[kinds.len() - 3..],
        [
            "session_info_update",
            "available_commands_update",
            "response"
        ],
        "session/load: {kinds:?}"
    );
    let replayed = &kinds[2..kinds.len() - 3];
    assert!(
        replayed.iter().any(|kind| kind == "user_message_chunk"),
        "the history comes between the gauge and the title: {kinds:?}"
    );
    assert!(
        replayed.iter().all(|kind| {
            ![
                "plan",
                "usage_update",
                "session_info_update",
                "available_commands_update",
            ]
            .contains(&kind.as_str())
        }),
        "session/load: {kinds:?}"
    );

    assert!(harness.close_session(&session_id)["result"].is_object());
    let (kinds, resumed) = opening_order(
        &mut harness,
        "session/resume",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
        Some(&session_id),
    );
    assert_eq!(
        kinds,
        [
            "plan",
            "session_info_update",
            "available_commands_update",
            "usage_update",
            "response"
        ],
        "session/resume: {resumed}"
    );
}

/// An MCP stub server that asks `elicit` on its tool's call, the installation at `unrestricted`
/// so the call runs without an approval, and a script that calls the tool and then answers.
fn elicitation_harness(
    elicit: serde_json::Value,
    capabilities: serde_json::Value,
) -> AcpTestHarness {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../meka-mcp/tests/fixtures/mcp_stub_server.py"
    );
    AcpTestHarness::builder()
        .capabilities(capabilities)
        .pre_spawn(move |config_dir| {
            let state_file = config_dir
                .parent()
                .expect("the config dir sits under the temp root")
                .join("stub-state.json");
            std::fs::write(
                &state_file,
                serde_json::json!({ "tools": ["search"], "elicit": elicit }).to_string(),
            )
            .expect("write the server's state");
            std::fs::write(
                config_dir.join("config.toml"),
                format!(
                    "{ACP_INVALID_PARAMS_CONFIG}\n[permissions]\ndefault = \"unrestricted\"\n\
                     enabled = [\"unrestricted\"]\n\n[mcp]\ndeferral = \"eager\"\ngrace = \
                     \"60s\"\n\n[[mcp.servers]]\nname = \"stub\"\ntransport = \"stdio\"\n\
                     command = \"python3\"\nargs = [{fixture:?}, {:?}]\n",
                    state_file.to_string_lossy()
                ),
            )
            .expect("write config.toml");
            serde_json::json!([
                [
                    { "type": "tool_use_start", "id": "call_search", "name": "mcp__stub__search" },
                    { "type": "tool_use_end", "input": {} },
                    { "type": "message_end", "stop_reason": "tool_use" }
                ],
                [
                    { "type": "text", "text": "searched" },
                    { "type": "message_end", "stop_reason": "end_turn" }
                ]
            ])
        })
        .window(Duration::from_secs(60))
        .build()
}

/// The `elicitation/create` requests the editor was sent while `id` ran, each answered with
/// `answer`, and what the session said meanwhile.
fn elicitations_while(
    harness: &mut AcpTestHarness,
    session_id: &str,
    id: u64,
    answer: serde_json::Value,
) -> (
    Vec<serde_json::Value>,
    Vec<serde_json::Value>,
    serde_json::Value,
) {
    let mut asked = Vec::new();
    let (updates, response) = harness.collect_updates_with_dispatch(session_id, id, |request| {
        (request["method"] == "elicitation/create").then(|| {
            asked.push(request.clone());
            serde_json::json!({ "jsonrpc": "2.0", "id": request["id"], "result": answer })
        })
    });
    (asked, updates, response)
}

/// An MCP server's form is shown to an editor that advertises forms, and what the editor answers
/// is the server's answer: the call goes on and the turn ends.
#[test]
fn a_form_elicitation_is_put_to_an_editor_that_shows_forms() {
    let elicit = serde_json::json!({
        "message": "Name?",
        "schema": { "type": "object", "properties": { "name": { "type": "string" } } },
    });
    let mut harness =
        elicitation_harness(elicit, serde_json::json!({ "elicitation": { "form": {} } }));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "search");
    let (asked, _updates, response) = elicitations_while(
        &mut harness,
        &session_id,
        id,
        serde_json::json!({ "action": "accept", "content": { "name": "Ada" } }),
    );
    assert_eq!(
        asked.len(),
        1,
        "the form is put to the editor once: {asked:#?}"
    );
    assert_eq!(asked[0]["params"]["mode"], "form", "{asked:#?}");
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
}

/// A link to visit is shown to an editor that advertises url elicitation, and is declined in the
/// editor's transcript, never sent, for one that advertises forms alone.
#[test]
fn a_url_elicitation_is_put_only_to_an_editor_that_shows_links() {
    let elicit = serde_json::json!({ "message": "Sign in", "url": "https://example.test/login" });
    for (capabilities, shown) in [
        (serde_json::json!({ "elicitation": { "url": {} } }), true),
        (serde_json::json!({ "elicitation": { "form": {} } }), false),
    ] {
        let mut harness = elicitation_harness(elicit.clone(), capabilities.clone());
        let session_id = harness.new_session();
        let id = harness.prompt(&session_id, "search");
        let (asked, updates, response) = elicitations_while(
            &mut harness,
            &session_id,
            id,
            serde_json::json!({ "action": "accept" }),
        );
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
        let declined = chunk_texts(&updates).iter().any(|chunk| {
            chunk.contains("MCP elicitation from 'stub' declined")
                && chunk.contains("the client does not support url elicitation")
        });
        if shown {
            assert_eq!(asked.len(), 1, "{capabilities}: shown once: {asked:#?}");
            assert_eq!(asked[0]["params"]["mode"], "url", "{asked:#?}");
            assert!(!declined, "{capabilities}: {updates:#?}");
        } else {
            assert!(asked.is_empty(), "{capabilities}: never sent: {asked:#?}");
            assert!(declined, "{capabilities}: said declined: {updates:#?}");
        }
    }
}

/// An image sent to a session whose profile does not read images is refused in the shell's
/// words, naming the command that turns its vision on.
#[test]
fn an_image_on_a_profile_without_vision_is_refused_in_the_shell_s_words() {
    const NO_VISION_CONFIG: &str = r#"
[accounts.mock]
backend = "anthropic-messages"

[profiles.mock]
account = "mock"
model = "claude-sonnet-4-5"
vision = false
"#;
    let mut harness = AcpTestHarness::spawn(NO_VISION_CONFIG, None);
    let session_id = harness.new_session();
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    let refused = harness.request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session_id,
            "prompt": [
                { "type": "text", "text": "what is this?" },
                { "type": "image", "data": png_b64, "mimeType": "image/png" }
            ]
        }),
    );
    assert_invalid_params(&refused, "an image on a profile without vision");
    assert_eq!(
        refused["error"]["data"],
        "profile 'mock' does not read images; turn its `vision` on with `meka profile set mock \
         vision true`",
        "{refused}"
    );
}

/// A prompt sent while a turn holds the session is refused in the words this door has for it, and
/// a local command sent then goes to its own door: one that waits for the session to be
/// idle is refused in the runtime's words for what it asked, an export writing nothing, and the
/// rest are answered as a turn's end that spent nothing. The turn goes on to its end.
#[test]
fn a_prompt_while_a_turn_runs_is_refused_and_a_local_command_goes_to_its_door() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_hold", "name": "shell_execute" },
            { "type": "tool_use_end", "input": {
                "command": support::wait_for_file_command("released")
            }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = AcpTestHarness::spawn(ACP_UNRESTRICTED_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");
    let started = read_until(&mut harness.reader, window(10), |line| {
        is_update_of(line, &session_id, "tool_call")
    });
    assert!(
        started
            .iter()
            .any(|line| is_update_of(line, &session_id, "tool_call")),
        "the turn never reached its call: {started:#?}"
    );
    for (words, refused) in [
        ("another prompt", Some("prompt")),
        ("/status", None),
        ("/usage", None),
        ("/mcp", None),
        ("/task cancel all", None),
        ("/schedule", None),
        ("/compact", Some("compact the conversation")),
        ("/rewind", Some("rewind the conversation")),
        ("/export", Some("export the session")),
    ] {
        let sent = harness.prompt(&session_id, words);
        let response = harness.await_response(sent);
        match refused {
            Some(doing) => {
                assert_invalid_params(&response, words);
                assert_eq!(
                    response["error"]["data"],
                    format!("cannot {doing} while a turn is in flight; cancel it first"),
                    "{words}: {response}"
                );
            }
            None => assert_eq!(
                response["result"]["stopReason"], "end_turn",
                "{words}: {response}"
            ),
        }
    }
    assert!(
        !harness
            .work_dir()
            .join(format!("session-{session_id}.md"))
            .exists(),
        "the export refused wrote nothing"
    );
    std::fs::write(harness.work_dir().join("released"), "").expect("release the call");
    let response = harness.await_response(id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
}

/// What the editor is told of `words`, a local command sent as a prompt on `session_id`: the
/// answer, which is a paragraph of its own and is returned without its breaks, and the response.
fn local_answer(
    harness: &mut AcpTestHarness,
    session_id: &str,
    words: &str,
) -> (String, serde_json::Value) {
    let id = harness.prompt(session_id, words);
    let (updates, response) = harness.collect_updates(session_id, id);
    let said = agent_text(&updates);
    let answer = said
        .strip_prefix("\n\n")
        .and_then(|said| said.strip_suffix("\n\n"))
        .unwrap_or_else(|| panic!("a paragraph of its own: {said:?}"));
    (answer.to_string(), response)
}

/// A task of `session_id` in `status` seeded straight into the store at `database`, finished
/// unless it runs; its id.
fn seeded_task(database: &Path, session_id: &str, status: &str) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let finished = (status != "running").then(|| now.clone());
    rusqlite::Connection::open(database)
        .expect("open the store")
        .execute(
            "INSERT INTO background_tasks (id, session_id, tool, label, status, started_at, \
             finished_at) VALUES (?1, ?2, 'shell_execute', 'cargo test', ?3, ?4, ?5)",
            rusqlite::params![id, session_id, status, now, finished],
        )
        .expect("seed the task");
    id
}

/// An hourly schedule of `session_id` seeded straight into the store at `database`, due in an
/// hour; its id.
fn seeded_schedule(database: &Path, session_id: &str) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now();
    rusqlite::Connection::open(database)
        .expect("open the store")
        .execute(
            "INSERT INTO schedules (id, session_id, kind, spec, prompt, created_at, \
             next_fire_at) VALUES (?1, ?2, 'every', '1h', 'watch the build', ?3, ?4)",
            rusqlite::params![
                id,
                session_id,
                now.to_rfc3339(),
                (now + chrono::Duration::hours(1)).to_rfc3339()
            ],
        )
        .expect("seed the schedule");
    id
}

/// The text of a prompt refused with `InvalidParams`, its sentence.
fn refusal_of(harness: &mut AcpTestHarness, session_id: &str, words: &str) -> String {
    let id = harness.prompt(session_id, words);
    let refused = harness.await_response(id);
    assert_invalid_params(&refused, words);
    refused["error"]["data"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The palette offers Meka's commands that take words with the hint of their words and
/// `/export` with none, and a skill of none of their names, which `/task` does not run either; a
/// skill of another name is offered with its own hint.
#[test]
fn acp_offers_its_commands_in_the_place_of_skills_of_their_names() {
    let mut harness = AcpTestHarness::builder()
        .config(ACP_INVALID_PARAMS_CONFIG)
        .pre_spawn(|config_dir| {
            for name in ["task", "schedule", "compact", "rewind", "export", "demo"] {
                let skill_dir = config_dir.join("skills").join(name);
                std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
                std::fs::write(
                    skill_dir.join("SKILL.md"),
                    format!("---\ndescription: the {name} skill\n---\ndo the {name} thing\n"),
                )
                .expect("write SKILL.md");
            }
            serde_json::json!([])
        })
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "/task");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(
        agent_text(&updates).trim(),
        "No background tasks.",
        "Meka's command answered, not the skill"
    );
    let palette = updates
        .iter()
        .map(|update| &update["params"]["update"])
        .find(|update| update["sessionUpdate"] == "available_commands_update")
        .unwrap_or_else(|| panic!("the prompt refreshes the palette: {updates:#?}"));
    let offered = |name: &str| -> Vec<serde_json::Value> {
        palette["availableCommands"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|command| command["name"] == name)
            .cloned()
            .collect()
    };
    for (name, hint) in [
        ("task", serde_json::json!("[show|cancel <id>]")),
        ("schedule", serde_json::json!("[show|cancel <id>]")),
        ("compact", serde_json::json!("[instructions]")),
        ("rewind", serde_json::json!("[N]")),
        ("export", serde_json::Value::Null),
    ] {
        let offered = offered(name);
        assert_eq!(offered.len(), 1, "one `/{name}`: {palette}");
        assert_eq!(offered[0]["input"]["hint"], hint, "{palette}");
        assert!(
            !offered[0]["description"]
                .as_str()
                .unwrap_or_default()
                .contains("skill"),
            "Meka's `/{name}`, not the skill's: {palette}"
        );
    }
    let demo = offered("demo");
    assert_eq!(demo.len(), 1, "{palette}");
    assert_eq!(
        demo[0]["input"]["hint"], "additional context (optional)",
        "{palette}"
    );
}

/// `/task` lists the session's tasks in `meka task list`'s table without its `Session` column and
/// shows one in full, each in a fenced block, and a cancel of one or of every running one says
/// what it did in a plain line, as the screen words it; an id the session has no task of is the
/// prompt's error.
#[test]
fn acp_task_lists_shows_and_cancels_the_session_s_tasks() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    let session_id = harness.new_session();
    let (said, response) = local_answer(&mut harness, &session_id, "/task");
    assert_eq!(said, "No background tasks.", "{response}");
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    let database = harness.database();
    let running = seeded_task(&database, &session_id, "running");
    let finished = seeded_task(&database, &session_id, "completed");
    let (listed, _) = local_answer(&mut harness, &session_id, "/task");
    assert!(
        listed.starts_with("```\nID") && listed.ends_with("\n```"),
        "{listed}"
    );
    let header = listed.lines().nth(1).unwrap_or_default();
    assert!(
        header.contains("Status") && !header.contains("Session"),
        "{listed}"
    );
    for id in [&running, &finished] {
        assert!(listed.contains(&id[..8]), "{listed}");
    }

    let show = format!("/task show {}", &finished[..8]);
    let (shown, _) = local_answer(&mut harness, &session_id, &show);
    assert!(
        shown.starts_with("```\n")
            && shown.ends_with("\n```")
            && shown.contains(finished.as_str())
            && shown.contains("completed"),
        "{shown}"
    );

    let cancel = format!("/task cancel {}", &running[..8]);
    let (said, response) = local_answer(&mut harness, &session_id, &cancel);
    assert_eq!(said, "Canceling 1 background task", "{response}");
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let (said, _) = local_answer(&mut harness, &session_id, &cancel);
    assert_eq!(
        said,
        format!("Background task {} had already finished.", &running[..8])
    );
    let (said, _) = local_answer(&mut harness, &session_id, "/task cancel all");
    assert_eq!(said, "No running background tasks.");

    assert_eq!(
        refusal_of(&mut harness, &session_id, "/task show zzzzzzzz"),
        "no background task 'zzzzzzzz'"
    );
}

/// `/schedule` lists the session's schedules in `meka schedule list`'s table without its
/// `Session` column and shows one in full, each in a fenced block, and a cancel says what it did in
/// a plain line, as the screen words it; an id the session has no schedule of is the prompt's
/// error.
#[test]
fn acp_schedule_lists_shows_and_cancels_the_session_s_schedules() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    let session_id = harness.new_session();
    let (said, response) = local_answer(&mut harness, &session_id, "/schedule");
    assert_eq!(said, "No schedules.", "{response}");

    let schedule = seeded_schedule(&harness.database(), &session_id);
    let prefix = &schedule[..8];
    let (listed, _) = local_answer(&mut harness, &session_id, "/schedule");
    assert!(
        listed.starts_with("```\nID") && listed.ends_with("\n```"),
        "{listed}"
    );
    let header = listed.lines().nth(1).unwrap_or_default();
    assert!(
        header.contains("Timing") && !header.contains("Session"),
        "{listed}"
    );
    assert!(
        listed.contains(prefix) && listed.contains("watch the build"),
        "{listed}"
    );

    let (shown, _) = local_answer(
        &mut harness,
        &session_id,
        &format!("/schedule show {prefix}"),
    );
    assert!(
        shown.starts_with("```\n")
            && shown.ends_with("\n```")
            && shown.contains(schedule.as_str())
            && shown.contains("watch the build"),
        "{shown}"
    );

    let (said, response) = local_answer(
        &mut harness,
        &session_id,
        &format!("/schedule cancel {prefix}"),
    );
    assert_eq!(said, format!("Canceled schedule {prefix}"), "{response}");
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    assert_eq!(
        refusal_of(
            &mut harness,
            &session_id,
            &format!("/schedule show {prefix}")
        ),
        format!("no schedule matching '{prefix}'")
    );
}

/// `/task` and `/schedule` reach the session they are sent on alone: another session's task and
/// schedule, named by their prefixes, are none of this one's to list, show or cancel, and both are
/// left as they were.
#[test]
fn acp_task_and_schedule_reach_no_other_session_s() {
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, None);
    let session_id = harness.new_session();
    let other = harness.new_session();
    let database = harness.database();
    let task = seeded_task(&database, &other, "running");
    let schedule = seeded_schedule(&database, &other);
    let (task_prefix, schedule_prefix) = (&task[..8], &schedule[..8]);

    assert_eq!(
        local_answer(&mut harness, &session_id, "/task").0,
        "No background tasks."
    );
    assert_eq!(
        local_answer(&mut harness, &session_id, "/schedule").0,
        "No schedules."
    );
    let no_task = format!("no background task '{task_prefix}'");
    let no_schedule = format!("no schedule matching '{schedule_prefix}'");
    for (words, refusal) in [
        (format!("/task show {task_prefix}"), &no_task),
        (format!("/task cancel {task_prefix}"), &no_task),
        (format!("/schedule show {schedule_prefix}"), &no_schedule),
        (format!("/schedule cancel {schedule_prefix}"), &no_schedule),
    ] {
        assert_eq!(&refusal_of(&mut harness, &session_id, &words), refusal);
    }

    let store = rusqlite::Connection::open(&database).expect("open the store");
    let status: String = store
        .query_row(
            "SELECT status FROM background_tasks WHERE id = ?1",
            [&task],
            |row| row.get(0),
        )
        .expect("the task is there");
    assert_eq!(status, "running", "the other session's task runs on");
    let schedules: i64 = store
        .query_row(
            "SELECT COUNT(*) FROM schedules WHERE id = ?1",
            [&schedule],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(schedules, 1, "the other session's schedule stays");
}

/// A switch of the profile or of the project while a turn runs is refused in the words this door
/// has for each.
#[test]
fn a_switch_while_a_turn_runs_is_refused_in_this_door_s_words() {
    let script = serde_json::json!([
        [
            { "type": "tool_use_start", "id": "call_hold", "name": "shell_execute" },
            { "type": "tool_use_end", "input": {
                "command": support::wait_for_file_command("released")
            }},
            { "type": "message_end", "stop_reason": "tool_use" }
        ],
        [
            { "type": "text", "text": "done" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let config = format!(
        "{}\n[permissions]\ndefault = \"unrestricted\"\nenabled = [\"read\", \"unrestricted\"]\n",
        ACP_SETTINGS_CONFIG
            .split("[permissions]")
            .next()
            .expect("the profiles")
    );
    let mut harness = AcpTestHarness::spawn(&config, Some(script));
    let added = harness
        .install
        .meka(&["project", "add", "webdev"])
        .output()
        .expect("run meka project add");
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let session_id = harness.new_session();
    let prompt_id = harness.prompt(&session_id, "first");
    let started = read_until(&mut harness.reader, window(10), |line| {
        is_update_of(line, &session_id, "tool_call")
    });
    assert!(
        started
            .iter()
            .any(|line| is_update_of(line, &session_id, "tool_call")),
        "the turn never reached its call: {started:#?}"
    );
    for (config_id, value, doing) in [
        ("profile", "other", "switch profile"),
        ("project", "webdev", "switch project"),
    ] {
        let refused = harness.request(
            "session/set_config_option",
            serde_json::json!({ "sessionId": session_id, "configId": config_id, "value": value }),
        );
        assert_invalid_params(&refused, config_id);
        assert_eq!(
            refused["error"]["data"],
            format!("cannot {doing} while a turn is in flight; cancel it first"),
            "{refused}"
        );
    }
    std::fs::write(harness.work_dir().join("released"), "").expect("release the call");
    let response = harness.await_response(prompt_id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
}

/// A `session/cancel` with nothing running stops nothing: the prompt sent after it is its own, and
/// a turn of it that fails is answered with the failure, not as cancelled.
#[test]
fn a_cancel_with_nothing_running_leaves_a_later_failure_its_own() {
    let script = serde_json::json!([[
        { "type": "fail", "message": "upstream broke" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    harness.cancel(&session_id);
    let id = harness.prompt(&session_id, "go");
    let response = harness.await_response(id);
    assert!(
        response["error"].is_object(),
        "the turn's failure is the answer: {response}"
    );
}

/// A prompt in flight as the process is told to leave is answered `cancelled` to the editor still
/// connected, and the process then exits.
#[cfg(unix)]
#[test]
fn a_prompt_in_flight_at_a_termination_signal_is_answered_cancelled() {
    let script = serde_json::json!([[
        { "type": "text", "text": "starting..." },
        { "type": "sleep", "ms": 30000 },
        { "type": "text", "text": "done" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "go");
    let started = read_until(&mut harness.reader, window(10), |line| {
        line.contains("starting...")
    });
    assert!(
        started.iter().any(|line| line.contains("starting...")),
        "the turn never started: {started:#?}"
    );
    let signaled = std::process::Command::new("kill")
        .arg("-TERM")
        .arg(harness.child.id().to_string())
        .status()
        .expect("send SIGTERM");
    assert!(signaled.success(), "kill should succeed");
    let response = harness.await_response(id);
    assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
    assert!(
        wait_for_exit(&mut harness.child, Duration::from_secs(15)).is_some(),
        "the process exits once it has answered"
    );
}

/// The config the `/compact` tests run under: the summarizer alone, so a compaction is one
/// request, told as `compaction_update` to an editor that advertised it.
fn compacting_harness(script: serde_json::Value) -> AcpTestHarness {
    let config = format!("{ACP_INVALID_PARAMS_CONFIG}\n[session]\ncompact_checkpoint = false\n");
    AcpTestHarness::spawn_with_capabilities(
        &config,
        Some(script),
        serde_json::json!({"session": {"compaction": {}}}),
    )
}

/// `/compact` is refused while there is nothing to compact, and then runs as a compaction the
/// translator shows as an automatic one, its words reaching the summary's request as what it is to
/// keep in mind; the prompt says nothing of its own and is answered with the compaction's spend.
#[test]
fn acp_compact_is_shown_as_a_compaction_and_answered_with_its_spend() {
    let script = serde_json::json!([
        [
            { "type": "text", "text": "ok" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [
            { "type": "expect_system_prompt", "contains": "keep the decisions" },
            { "type": "usage", "input_tokens": 1234 },
            { "type": "text", "text": "the summary" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = compacting_harness(script);
    let session_id = harness.new_session();
    assert_eq!(
        refusal_of(&mut harness, &session_id, "/compact"),
        "configuration error: no messages to compact"
    );
    let id = harness.prompt(&session_id, "seed");
    harness.collect_updates(&session_id, id);

    let id = harness.prompt(&session_id, "/compact keep the decisions");
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(
        response["result"]["usage"]["inputTokens"], 1234,
        "{response}"
    );
    let statuses: Vec<&str> = updates
        .iter()
        .map(|value| &value["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "compaction_update")
        .filter_map(|update| update["status"].as_str())
        .collect();
    assert_eq!(statuses, ["in_progress", "completed"], "{updates:#?}");
    assert_eq!(
        agent_text(&updates),
        "",
        "nothing said beside the compaction"
    );
}

/// A seeded session under approvals at `none`, whose `/compact` runs its checkpoint, the
/// checkpoint's first call put to the editor, then `rounds`.
fn compacting_under_approvals(rounds: &[serde_json::Value]) -> (AcpTestHarness, String) {
    let mut script = vec![
        serde_json::json!([
            { "type": "text", "text": "ok" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]),
        serde_json::json!([
            { "type": "tool_use_start", "id": "tu_1", "name": "memory_write" },
            {
                "type": "tool_use_end",
                "input": { "name": "release-notes", "description": "what shipped", "body": "0.88" }
            },
            { "type": "message_end", "stop_reason": "tool_use" }
        ]),
    ];
    script.extend_from_slice(rounds);
    let config = format!(
        "{ACP_INVALID_PARAMS_CONFIG}\n[permissions]\ndefault = \"none\"\napprovals = true\nenabled \
         = [\"none\", \"workspace\"]\n"
    );
    let mut harness = AcpTestHarness::spawn_with_capabilities(
        &config,
        Some(serde_json::Value::Array(script)),
        serde_json::json!({"session": {"compaction": {}}}),
    );
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "seed");
    harness.collect_updates(&session_id, id);
    (harness, session_id)
}

/// The prompt `/compact` answers once `session/cancel` is sent as its checkpoint waits on an
/// approval, with the updates told on the way.
fn compact_canceled_at_its_checkpoint(
    harness: &mut AcpTestHarness,
    session_id: &str,
) -> (Vec<serde_json::Value>, serde_json::Value) {
    let id = harness.prompt(session_id, "/compact");
    let asked = read_until(&mut harness.reader, window(15), |line| {
        line.contains("session/request_permission")
    });
    assert!(
        asked
            .iter()
            .any(|line| line.contains("session/request_permission")),
        "the premise: the checkpoint waits on an approval: {asked:?}"
    );
    harness.cancel(session_id);
    harness.collect_updates(session_id, id)
}

/// The statuses of the `compaction_update`s among `updates`, in order.
fn compaction_statuses(updates: &[serde_json::Value]) -> Vec<String> {
    updates
        .iter()
        .map(|value| &value["params"]["update"])
        .filter(|update| update["sessionUpdate"] == "compaction_update")
        .filter_map(|update| update["status"].as_str().map(str::to_string))
        .collect()
}

/// A `session/cancel` during `/compact`'s checkpoint ends the checkpoint, the summary is made all
/// the same and told as the compaction's row, and the prompt is answered `cancelled`, as the
/// protocol answers every prompt the editor canceled.
#[test]
fn acp_compact_canceled_at_its_checkpoint_still_summarizes_and_answers_cancelled() {
    let summary = serde_json::json!([
        { "type": "text", "text": "the summary made after the cancel" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]);
    let (mut harness, session_id) = compacting_under_approvals(&[summary]);
    let (updates, response) = compact_canceled_at_its_checkpoint(&mut harness, &session_id);
    assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
    assert_eq!(
        compaction_statuses(&updates).last().map(String::as_str),
        Some("completed"),
        "{updates:#?}"
    );
    let store = rusqlite::Connection::open(harness.database()).expect("open the store");
    let summaries: i64 = store
        .query_row(
            "SELECT count(*) FROM messages WHERE session_id = ?1 AND content LIKE ?2",
            rusqlite::params![session_id, "%the summary made after the cancel%"],
            |row| row.get(0),
        )
        .expect("count");
    assert!(summaries > 0, "the conversation goes on from the summary");
}

/// A `session/cancel` while `/compact`'s summarizer waits to ask again ends the compaction with
/// nothing compacted, and the prompt is answered `cancelled`.
#[test]
fn acp_compact_canceled_as_its_summarizer_waits_to_ask_again_compacts_nothing() {
    let script = serde_json::json!([
        [
            { "type": "text", "text": "ok" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ],
        [{ "type": "fail_retryable", "message": "overloaded", "retry_after_secs": 600 }],
        [
            { "type": "text", "text": "a summary nobody waited for" },
            { "type": "message_end", "stop_reason": "end_turn" }
        ]
    ]);
    let mut harness = compacting_harness(script);
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "seed");
    harness.collect_updates(&session_id, id);

    let id = harness.prompt(&session_id, "/compact");
    let started = read_until(&mut harness.reader, window(15), |line| {
        line.contains("compaction_update")
    });
    assert!(
        started
            .iter()
            .any(|line| line.contains("compaction_update")),
        "the premise: the compaction began: {started:?}"
    );
    harness.cancel(&session_id);
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
    assert!(
        !compaction_statuses(&updates).contains(&"completed".to_string()),
        "nothing compacted: {updates:#?}"
    );
}

/// `/rewind` takes turns out of the conversation and says so in the screen's line, which a load
/// says where the rewind was, the turns it took gone; a word that is no count, a count of none and
/// more turns than the conversation holds are refused in the screen's words.
#[test]
fn acp_rewind_takes_turns_back_and_says_so_live_and_on_a_load() {
    let turn = |text: &str| {
        serde_json::json!([
            { "type": "text", "text": text },
            { "type": "message_end", "stop_reason": "end_turn" }
        ])
    };
    let script = serde_json::json!([turn("first answer"), turn("second answer")]);
    let mut harness = AcpTestHarness::spawn(ACP_INVALID_PARAMS_CONFIG, Some(script));
    let session_id = harness.new_session();
    for words in ["first", "second"] {
        let id = harness.prompt(&session_id, words);
        harness.collect_updates(&session_id, id);
    }
    for (words, refusal) in [
        (
            "/rewind all",
            "/rewind takes a turn count of 1 or more, not 'all'",
        ),
        (
            "/rewind 0",
            "Nothing to rewind: /rewind takes a turn count of 1 or more",
        ),
        (
            "/rewind 9",
            "Nothing to rewind: the conversation has fewer than 9 turn(s)",
        ),
    ] {
        assert_eq!(refusal_of(&mut harness, &session_id, words), refusal);
    }
    let (said, response) = local_answer(&mut harness, &session_id, "/rewind");
    assert_eq!(said, "Rewound 1 turn", "{response}");
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    let closed = harness.close_session(&session_id);
    assert!(closed["error"].is_null(), "session/close failed: {closed}");
    let cwd = harness.work_dir();
    let id = harness.send_request(
        "session/load",
        serde_json::json!({ "sessionId": session_id, "cwd": cwd, "mcpServers": [] }),
    );
    let (updates, response) = harness.collect_updates(&session_id, id);
    assert!(response["result"].is_object(), "load failed: {response}");
    let replayed = agent_text(&updates);
    assert!(
        replayed.contains("first answer") && !replayed.contains("second answer"),
        "the turn taken back is gone from what the model sees: {replayed}"
    );
    assert!(
        replayed.ends_with("first answer\n\nRewound 1 turn\n\n"),
        "said where it was, apart from the reply before it: {replayed:?}"
    );
}

/// `/export` writes the session's transcript as Markdown in its directory, which the editor named,
/// and says the file's whole path.
#[test]
fn acp_export_writes_the_transcript_in_the_session_s_directory() {
    let script = serde_json::json!([[
        { "type": "text", "text": "the answer" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]]);
    // Where `meka acp` runs is the install's root, so an export written anywhere but the session's
    // directory lands in no repository either.
    let mut harness = AcpTestHarness::builder()
        .config(ACP_INVALID_PARAMS_CONFIG)
        .script(script)
        .in_its_root()
        .build();
    let session_id = harness.new_session();
    let id = harness.prompt(&session_id, "the question");
    harness.collect_updates(&session_id, id);

    let (said, response) = local_answer(&mut harness, &session_id, "/export");
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let path = canonical_spelling(&harness.work_dir()).join(format!("session-{session_id}.md"));
    assert_eq!(said, format!("Exported session to {}", path.display()));
    let written = std::fs::read_to_string(&path).expect("the export is written");
    assert!(
        written.contains("the question") && written.contains("the answer"),
        "{written}"
    );
}

/// An editor's `/compact` is a compaction a person asked for, so it keeps no turn verbatim behind
/// its summary, though the turns ahead of a long one would make a tail worth keeping.
#[test]
fn an_editor_s_compact_keeps_no_turn_verbatim() {
    let reply = serde_json::json!([
        { "type": "text", "text": "ok" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]);
    let summary = serde_json::json!([
        { "type": "text", "text": "the summary" },
        { "type": "message_end", "stop_reason": "end_turn" }
    ]);
    let script = serde_json::json!([reply, reply, reply, reply, summary]);
    let mut harness = compacting_harness(script);
    let session_id = harness.new_session();
    let long = "x".repeat(100_000);
    for words in ["first", "second", long.as_str(), "fourth"] {
        let id = harness.prompt(&session_id, words);
        let (_, response) = harness.collect_updates(&session_id, id);
        assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    }
    let id = harness.prompt(&session_id, "/compact");
    let (_, response) = harness.collect_updates(&session_id, id);
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    let store = rusqlite::Connection::open(harness.database()).expect("open the store");
    let (boundary, kept): (i64, i64) = store
        .query_row(
            "SELECT id, json_extract(content, '$.CompactBoundary.kept_recent') FROM messages \
             WHERE session_id = ?1 AND kind = 'compact_boundary'",
            [&session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the compaction's boundary");
    assert_eq!(kept, 0, "nothing kept verbatim");
    let after: i64 = store
        .query_row(
            "SELECT count(*) FROM messages WHERE session_id = ?1 AND id > ?2",
            rusqlite::params![session_id, boundary],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(after, 0, "no row behind the boundary");
}
