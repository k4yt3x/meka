use tokio_util::sync::CancellationToken;

use super::*;

/// A detached command streams nothing: its call returned when it detached, so a chunk would
/// land on whatever call the id names next. A call that waits for its command streams.
#[test]
fn a_detached_command_streams_no_output() {
    // `detached` is the constructor for a call outside any session; the task id is what
    // makes a call a background one.
    let waited_for = crate::ToolContext {
        tool_call_id: Some("call_0".to_string()),
        ..crate::ToolContext::for_test(CancellationToken::new())
    };
    assert!(OutputRelay::for_call(&waited_for).is_some());
    let in_the_background = crate::ToolContext {
        task_id: Some("7f3a1c22".to_string()),
        ..waited_for
    };
    assert!(OutputRelay::for_call(&in_the_background).is_none());
}

fn shared_permission_for_test() -> meka_base::permission::SharedPermission {
    meka_base::permission::SharedPermission::new(
        Permission::Unrestricted,
        meka_base::permission::EnabledPermissions::ALL,
    )
}

/// Every text block of a tool output, joined.
#[cfg(target_os = "linux")]
pub(super) fn text_of(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(|content| {
            if let meka_base::conversation::ToolResultContent::Text { text } = content {
                Some(text.as_str())
            } else {
                None
            }
        })
        .collect()
}

/// Events that keep every output delta they are handed, so a test can see what the relay
/// sent and when.
#[derive(Default)]
struct ChunkRecorder {
    chunks: std::sync::Mutex<Vec<String>>,
}

impl ChunkRecorder {
    fn relayed(&self) -> String {
        self.chunks.lock().expect("lock").concat()
    }
}

#[async_trait]
impl meka_base::ports::Events for ChunkRecorder {
    async fn emit(&self, event: meka_base::ports::EngineEvent) {
        if let meka_base::ports::EngineEvent::ToolCallOutputDelta { chunk, .. } = event
            && let Ok(mut chunks) = self.chunks.lock()
        {
            chunks.push(chunk);
        }
    }

    fn may_retry_silently(&self) -> bool {
        true
    }
}

/// A relay into `recorder`, tagged as one tool call.
fn relay_into(recorder: &Arc<ChunkRecorder>) -> Option<OutputRelay> {
    let events: Arc<dyn meka_base::ports::Events> = recorder.clone();
    Some(OutputRelay {
        events,
        tool_call_id: "call_1".to_string(),
        stdout_pending: std::sync::Mutex::default(),
        stderr_pending: std::sync::Mutex::default(),
    })
}

/// A drain over `reader` with the real bound and nothing telling it to stop: what a command
/// that behaves gets.
async fn drain_for_test<R>(reader: R, relay: Option<OutputRelay>) -> String
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let budget = Arc::new(meka_base::process::OutputBudget::new(MAX_OUTPUT_BYTES));
    let drained = meka_base::process::Drains::start(
        Some(reader),
        None::<tokio::io::Empty>,
        command_capture(&budget, relay),
    )
    .collect(DRAIN_TIMEOUT)
    .await;
    DrainedOutput::from(drained).stdout
}

/// Construct an `ExecuteCommandTool` for tests with a backend probe matching whatever the host
/// actually supports. Tests that need a specific probe state (e.g. exercising the "backend
/// unavailable" hard-error path) should build `ExecuteCommandTool` directly with the desired
/// `BackendProbe` rather than going through this helper.
pub(super) fn tool_for_test(
    shared_permission: meka_base::permission::SharedPermission,
    sandbox_enabled: bool,
) -> ExecuteCommandTool {
    let sandbox_capability = meka_base::sandbox::detect();
    let backend_probe = meka_base::sandbox::BackendProbe::Ok(sandbox_capability.clone());
    ExecuteCommandTool {
        #[cfg(windows)]
        windows_grants: std::sync::Arc::new(meka_base::sandbox::windows::WindowsGrants::default()),
        scope: meka_base::workspace::WriteScope::unconfined(),
        sandbox_capability,
        sandbox_backend: meka_base::config::SandboxBackend::Landlock,
        backend_probe,
        sandbox_enabled,
        site: crate::session::ToolSite::for_test()
            .with_permission(shared_permission)
            .with_cwd(meka_base::workspace::cwd_for_test()),
    }
}

/// With `[shell].sandbox = false`, nothing can confine a command below `unrestricted`, and that
/// follows from the level alone, so the tool states the refusal ahead of the approval prompt in
/// the words `execute` would use. `unrestricted` promised no boundary and has nothing to say.
#[tokio::test]
async fn the_shell_states_its_confinement_refusal_ahead_of_the_prompt() {
    let tool = tool_for_test(shared_permission_for_test(), false);
    let input = serde_json::json!({"command": "true"});

    let refusal = tool
        .refusal_at_level(Permission::Read, &input)
        .await
        .expect("nothing confines the command at `read`");
    assert!(refusal.is_error);
    assert!(
        refusal.text_content().contains("`[shell].sandbox = false`"),
        "{}",
        refusal.text_content()
    );
    assert!(
        tool.refusal_at_level(Permission::Unrestricted, &input)
            .await
            .is_none(),
        "`unrestricted` runs unconfined by design"
    );
}

/// A real signal kill and Meka's own timeout kill must spell the same signal the same way; a
/// client's terminal shows this string, and `SIG9` next to `SIGKILL` for the same event reads
/// as two different failures.
#[cfg(unix)]
#[test]
fn signal_naming_is_consistent_between_a_real_kill_and_a_timeout() {
    assert_eq!(signal_name(libc::SIGKILL), "SIGKILL");
    assert_eq!(signal_name(libc::SIGTERM), "SIGTERM");
    assert_eq!(
        signal_name(4242),
        "SIG4242",
        "unknown signals stay unambiguous"
    );

    let meka_base::ports::ToolOutputMetadata::CommandExit {
        exit_code, signal, ..
    } = killed_exit_metadata("stopped", None)
    else {
        panic!("a kill must report a command exit");
    };
    assert_eq!(
        exit_code, None,
        "a killed command never produced an exit code"
    );
    assert_eq!(
        signal.as_deref(),
        Some(signal_name(libc::SIGKILL).as_str()),
        "the timeout path must name the signal the same way the reaped-status path does",
    );
}

/// A command a signal ended has no exit code for a host to state beside it, and its text still ends
/// on the line that gives it one: the closing words carry that line, so a host showing the output
/// it streamed can end as the text does.
#[cfg(unix)]
#[tokio::test]
async fn a_command_a_signal_ended_carries_the_line_its_text_ends_on() {
    let tool = tool_for_test(shared_permission_for_test(), false);
    let result = tool
        .execute(
            serde_json::json!({"command": "echo before; kill -KILL $$"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("tool runs");
    assert!(result.is_error, "a command a signal ended failed");
    let text = result.text_content();
    let Some(meka_base::ports::ToolOutputMetadata::CommandExit {
        exit_code,
        signal,
        reason,
        closing,
    }) = result.metadata
    else {
        panic!("expected CommandExit metadata");
    };
    assert_eq!(exit_code, None, "a signal leaves no exit code");
    assert_eq!(signal.as_deref(), Some("SIGKILL"));
    assert_eq!(reason, None, "Meka did not end it");
    let closing = closing.expect("the text ends on an exit line");
    assert_eq!(closing, format!("\n{}", exit_line(-1)));
    assert!(
        text.starts_with("before\n") && text.ends_with(&closing),
        "{text}"
    );
}

/// `shell_execute` reports its exit status structurally, not only inside the prose the model reads,
/// so a host rendering a terminal can show the real code instead of guessing from the error flag.
#[tokio::test]
async fn execute_command_reports_its_exit_code_as_metadata() {
    let tool = tool_for_test(shared_permission_for_test(), false);
    let result = tool
        .execute(
            serde_json::json!({"command": "exit 42"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("tool runs");
    assert!(result.is_error, "a non-zero exit is a failed call");
    let text = result.text_content();
    let Some(meka_base::ports::ToolOutputMetadata::CommandExit {
        exit_code,
        signal,
        reason,
        closing,
    }) = result.metadata
    else {
        panic!("expected CommandExit metadata; got {:?}", result.metadata);
    };
    assert_eq!(exit_code, Some(42));
    assert_eq!(signal, None, "a clean exit carries no signal");
    assert_eq!(
        reason, None,
        "Meka ended nothing, so there is no reason to give"
    );
    let closing = closing.expect("the text ends on the exit line");
    assert_eq!(closing, format!("\n{}", exit_line(42)));
    assert!(
        text.ends_with(&closing),
        "the closing words are the text's own: {text}"
    );
}

/// A read can end partway through a multi-byte character. Relaying the raw bytes would show
/// the client replacement characters that were never in the output, so the incomplete tail has
/// to wait for the read that completes it. Feeds the reader one byte at a time to force the
/// split on every character.
#[tokio::test]
async fn reader_relays_chunks_without_splitting_characters() {
    let recorder = Arc::new(ChunkRecorder::default());
    let relay = relay_into(&recorder);

    let source = "ünïcödé ✓ done\n";
    // `tokio::io::AsyncRead` over a byte slice yields whatever the caller's buffer allows, so
    // cap reads at one byte to guarantee every multi-byte character straddles a read.
    let reader = tokio::io::AsyncReadExt::take(source.as_bytes(), u64::MAX);
    let collected = drain_for_test(OneByteAtATime(reader), relay).await;

    assert_eq!(collected, source, "the full stream must survive intact");
    let chunks = recorder.chunks.lock().expect("lock").clone();
    assert_eq!(
        chunks.concat(),
        source,
        "the relayed chunks must reassemble to the same bytes",
    );
    assert!(
        !chunks.iter().any(|chunk| chunk.contains('\u{fffd}')),
        "no chunk may contain a replacement character; got {chunks:?}",
    );
}

/// Bytes that are no character do not stop the live view: each is relayed as the replacement
/// character the result holds in its place and the stream goes on after it, however the
/// reads split, where a relay that waited for it to become text would show nothing more of
/// the command.
#[tokio::test]
async fn the_relay_goes_on_past_bytes_that_are_no_character() {
    let source: &[u8] = b"caf\xe9 au lait\n\xe2\x28\xa1 \xe2\x9c\x93 done\n";
    let expected = String::from_utf8_lossy(source).into_owned();
    assert!(
        expected.ends_with("\u{fffd}(\u{fffd} ✓ done\n"),
        "{expected:?}"
    );

    let whole = Arc::new(ChunkRecorder::default());
    let collected = drain_for_test(std::io::Cursor::new(source), relay_into(&whole)).await;
    assert_eq!(collected, expected);
    assert_eq!(whole.relayed(), expected, "read at once");

    let split = Arc::new(ChunkRecorder::default());
    let reader = tokio::io::AsyncReadExt::take(source, u64::MAX);
    drain_for_test(OneByteAtATime(reader), relay_into(&split)).await;
    assert_eq!(split.relayed(), expected, "read a byte at a time");
}

/// The relay must reassemble to the source across a stream of many reads, each carrying a
/// partial character into the next: what a read leaves unrelayed waits for the next, and a
/// carry-over that drifts by one byte loses a whole read from the live view while the result
/// stays complete, which no single-read test can show.
#[tokio::test]
async fn the_relay_loses_nothing_across_a_stream_of_many_reads() {
    // A 3-byte character repeated, so no power-of-two read size can land on a boundary and
    // every read carries a partial character into the next.
    let unit = "日";
    let source = unit.repeat(meka_base::text::MIB / unit.len() + 4096);

    let recorder = Arc::new(ChunkRecorder::default());
    let relay = relay_into(&recorder);

    let collected = drain_for_test(std::io::Cursor::new(source.clone().into_bytes()), relay).await;

    assert_eq!(collected, source, "the result is the whole stream");
    let chunks = recorder.chunks.lock().expect("lock").clone();
    assert_eq!(
        chunks.concat(),
        source,
        "every byte printed must reach the client",
    );
    assert!(
        !chunks.iter().any(|chunk| chunk.contains('\u{fffd}')),
        "and no chunk may be cut mid-character",
    );
}

/// The common case must be untouched: byte-for-byte what was printed.
#[tokio::test]
async fn a_stream_within_the_bound_is_returned_whole() {
    let source = b"just a normal amount of output\n".to_vec();
    let collected = drain_for_test(std::io::Cursor::new(source.clone()), None).await;
    assert_eq!(collected.as_bytes(), source.as_slice());
}

/// Reader that hands out at most one byte per `poll_read`, so every multi-byte character in
/// the source is guaranteed to span a read boundary.
struct OneByteAtATime<R>(R);

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for OneByteAtATime<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let mut single = [0u8; 1];
        let mut limited = tokio::io::ReadBuf::new(&mut single);
        match std::pin::Pin::new(&mut self.0).poll_read(context, &mut limited) {
            std::task::Poll::Ready(Ok(())) => {
                let filled = limited.filled().to_vec();
                buffer.put_slice(&filled);
                std::task::Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

#[tokio::test]
async fn execute_command_runs_a_command_and_returns_its_output() {
    let tool = tool_for_test(shared_permission_for_test(), true);
    let result = tool
        .execute(
            serde_json::json!({"command": "echo hello"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error);
    assert_eq!(result.text_content().trim(), "hello");
}

/// A command that backgrounds a long-running helper (`(sleep 30 &)`) must have that helper
/// killed when the tool times out, not outlive the agent. The child is placed in its own
/// process group via `setsid` so the tool can signal the whole tree via `kill(-pgid, …)`.
#[cfg(unix)]
#[tokio::test]
async fn execute_command_timeout_kills_grandchild() {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let marker = temp_dir.path().join("marker");
    let marker_str = marker.to_str().expect("utf-8 path").to_string();

    let tool = tool_for_test(shared_permission_for_test(), false);

    // The grandchild sleeps 3s then touches `marker`. If it survived the timeout, the marker
    // file will appear. The timeout is 300ms and we wait 5s below for a definitive "did it
    // survive?" answer.
    let script = format!("( sleep 3 && : > '{marker_str}' ) & echo backgrounded; sleep 30");
    let result = tool
        .execute(
            serde_json::json!({ "command": script, "timeout_ms": 300u64 }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("execute should not error");

    // Tool reports timeout.
    assert!(result.is_error);
    let text = result.text_content();
    assert!(text.contains("timed out"), "got: {text:?}");

    // Wait well past the grandchild's sleep-3s. If the marker materializes, the grandchild
    // wasn't killed.
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    assert!(
        !marker.exists(),
        "grandchild survived timeout and created marker at {marker:?}"
    );
}

/// A command admitted as sandboxed is refused when the capability cannot confine it, never
/// run through a plain `sh -c`: the probe that admits and the capability that spawns agree
/// today, and this is what a disagreement costs.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_sandboxed_command_with_no_backend_is_refused_not_run_bare() {
    let tool = ExecuteCommandTool {
        scope: meka_base::workspace::WriteScope::unconfined(),
        sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
        sandbox_backend: meka_base::config::SandboxBackend::Landlock,
        backend_probe: meka_base::sandbox::BackendProbe::Ok(
            meka_base::sandbox::SandboxCapability::Landlock { abi_version: 9 },
        ),
        sandbox_enabled: true,
        site: crate::session::ToolSite::for_test()
            .with_permission(meka_base::permission::SharedPermission::new(
                Permission::Read,
                meka_base::permission::EnabledPermissions::ALL,
            ))
            .with_cwd(meka_base::workspace::cwd_for_test()),
    };
    let error = tool
        .execute(
            serde_json::json!({ "command": "true" }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect_err("nothing can confine it, so it does not run");
    assert!(error.to_string().contains("cannot confine"), "{error}");
}

/// Dropping the future is as safe as canceling it: a caller that times the tool out by
/// dropping `execute` (a gate) never reaches the arms that kill the group, and the command
/// would run on to its own end. The sleep's odd duration is what the process list is
/// searched for.
#[cfg(unix)]
#[tokio::test]
async fn a_dropped_execute_kills_the_command_and_its_group() {
    let tool = tool_for_test(shared_permission_for_test(), false);
    let dropped = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        tool.execute(
            serde_json::json!({ "command": "sleep 31.4159 & sleep 31.4159", "timeout_ms": 60_000u64 }),
            crate::ToolContext::for_test(CancellationToken::new()),
        ),
    )
    .await;
    assert!(dropped.is_err(), "the future was dropped by the timeout");
    // The kill is synchronous; the reaping is the kernel's, so a moment for it.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let listing = std::process::Command::new("ps")
        .args(["-eo", "args"])
        .output()
        .expect("ps runs");
    let listing = String::from_utf8_lossy(&listing.stdout);
    assert!(
        !listing.contains("sleep 31.4159"),
        "the command and its group must be gone once the future is dropped:\n{listing}"
    );
}

/// A command that outgrows the bound is stopped, and everything it printed up to the stop is in
/// the result: the record is complete, the model is told why the command ended and how much it
/// printed, and the kill is reported the way the timeout's is.
#[cfg(unix)]
#[tokio::test]
async fn a_command_that_prints_past_the_bound_is_stopped_and_its_output_kept() {
    let tool = tool_for_test(shared_permission_for_test(), false);
    // Past the bound by a margin, with a recognizable first line, so the result can be checked
    // for both ends of what it must hold.
    let past_the_bound = MAX_OUTPUT_BYTES + 4 * meka_base::text::MIB;
    let result = tool
        .execute(
            serde_json::json!({
                "command": format!(
                    "echo FIRST-LINE; head -c {past_the_bound} /dev/zero | tr '\\0' x; \
                         echo NEVER-REACHED"
                ),
                "timeout_ms": 60_000u64,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a stopped command is a result");

    assert!(result.is_error, "a stopped command is a failed call");
    let text = result.text_content();
    assert!(
        text.starts_with(&format!(
            "Tool error: {}\nFIRST-LINE\n",
            output_bound_reason()
        )),
        "the reason leads and what the command printed follows: {text:.120}"
    );
    assert!(
        text.len() >= MAX_OUTPUT_BYTES,
        "everything read up to the bound is kept, got {} bytes",
        text.len()
    );
    assert!(
        !text.contains("NEVER-REACHED"),
        "the command was stopped rather than run to its end"
    );
    let Some(meka_base::ports::ToolOutputMetadata::CommandExit {
        exit_code,
        signal,
        reason,
        ..
    }) = result.metadata
    else {
        panic!("expected CommandExit metadata");
    };
    assert_eq!(exit_code, None, "a killed command has no exit code");
    assert_eq!(signal.as_deref(), Some("SIGKILL"));
    assert_eq!(
        reason,
        Some(output_bound_reason()),
        "a host showing the output it streamed is told why the command ended"
    );
}

/// A child exits once its last write fits in the pipe, so it can finish within a pipe's worth
/// of the bound and leave the crossing to the drains' collection. That result must not read as
/// a clean exit: it leads with the cut and is an error, whatever the exit status says.
#[cfg(unix)]
#[tokio::test]
async fn a_command_whose_drains_reach_the_bound_after_it_exits_is_not_reported_clean() {
    use std::os::unix::process::ExitStatusExt;
    let budget = meka_base::process::OutputBudget::new(16);
    assert!(!budget.spend(32), "the budget is spent past its bound");
    let drained = DrainedOutput {
        stdout: "printed before the cut\n".to_string(),
        stderr: String::new(),
        stopped_early: false,
    };

    let result = finish_command(&std::process::ExitStatus::from_raw(0), &drained, &budget);

    assert!(result.is_error, "a cut transcript is never a clean result");
    let text = result.text_content();
    assert!(
        text.starts_with(&format!(
            "Tool error: {}\nprinted before the cut\n",
            output_cut_note()
        )),
        "the cut leads and the output follows: {text}"
    );
    let Some(meka_base::ports::ToolOutputMetadata::CommandExit {
        exit_code,
        signal,
        reason,
        ..
    }) = result.metadata
    else {
        panic!("expected CommandExit metadata");
    };
    assert_eq!(exit_code, Some(0), "the real exit status is still reported");
    assert_eq!(signal, None);
    assert_eq!(
        reason,
        Some(output_cut_note()),
        "and the cut is said beside it"
    );
}

/// End to end, a command whose output ends within a pipe's worth past the bound may exit
/// before or after the drains cross it, so either the bound arm or the exit arm can win.
/// Whichever does, the result is an error that leads with the bound.
#[cfg(unix)]
#[tokio::test]
async fn a_command_ending_just_past_the_bound_is_never_reported_clean() {
    let tool = tool_for_test(shared_permission_for_test(), false);
    let just_past = MAX_OUTPUT_BYTES + 100;
    let result = tool
        .execute(
            serde_json::json!({
                "command": format!("head -c {just_past} /dev/zero | tr '\\0' x"),
                "timeout_ms": 60_000u64,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a result");

    assert!(
        result.is_error,
        "output past the bound is never a clean result"
    );
    let text = result.text_content();
    assert!(
        text.starts_with(&format!("Tool error: {}", output_bound_reason()))
            || text.starts_with(&format!("Tool error: {}", output_cut_note())),
        "the result leads with the bound either way: {text:.120}"
    );
    assert!(
        text.len() >= MAX_OUTPUT_BYTES,
        "everything read up to the bound is kept, got {} bytes",
        text.len()
    );
}

/// A command killed at its timeout keeps what it printed before the kill. A build that logs for
/// twenty-nine seconds and dies at thirty must not come back as the timeout line alone.
#[cfg(unix)]
#[tokio::test]
async fn a_timed_out_command_keeps_the_output_it_printed() {
    let tool = tool_for_test(shared_permission_for_test(), false);
    let result = tool
        .execute(
            serde_json::json!({
                "command": "echo before-the-stall; echo on-stderr >&2; sleep 30",
                "timeout_ms": 300u64,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("a timeout is a result");

    assert!(result.is_error);
    let text = result.text_content();
    let reason = timed_out_reason(
        std::time::Duration::from_millis(300),
        &meka_base::process::OutputBudget::new(MAX_OUTPUT_BYTES),
    );
    assert!(
        text.starts_with(&format!("Tool error: {reason}\nbefore-the-stall\n")),
        "the timeout is stated first and stdout printed before the kill follows: {text}"
    );
    assert!(
        text.ends_with("--- stderr ---\non-stderr\n"),
        "and so does stderr: {text}"
    );
}

/// A grandchild that keeps the pipe open past the command's exit delays the result by the drain
/// timeout and costs only what it prints afterwards; what the command itself printed is kept,
/// and the result says why the pipe was abandoned.
#[cfg(unix)]
#[tokio::test]
async fn a_pipe_held_open_by_a_grandchild_does_not_lose_the_output_already_read() {
    let tool = tool_for_test(shared_permission_for_test(), false);
    // The shell exits at once; the backgrounded `sleep` inherits stdout and holds it open for
    // longer than the drain timeout, then ends on its own.
    let hold = DRAIN_TIMEOUT.as_secs() + 3;
    let started = std::time::Instant::now();
    let result = tool
        .execute(
            serde_json::json!({
                "command": format!("echo kept; sleep {hold} &"),
                "timeout_ms": 60_000u64,
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("the command itself succeeds");

    assert!(
        started.elapsed() < std::time::Duration::from_secs(hold),
        "the result arrives at the drain timeout, not when the grandchild lets go"
    );
    assert!(!result.is_error, "the command exited 0");
    let text = result.text_content();
    assert!(
        text.starts_with("kept\n"),
        "the output read before the pipe was abandoned is kept: {text}"
    );
    assert!(
        text.contains("kept the output pipe open"),
        "and the result says the drain stopped early: {text}"
    );
    let Some(meka_base::ports::ToolOutputMetadata::CommandExit {
        closing: Some(closing),
        ..
    }) = result.metadata
    else {
        panic!("the note is carried beside the exit: {:?}", result.metadata);
    };
    assert!(
        closing.contains("kept the output pipe open") && text.ends_with(&closing),
        "a host showing what it streamed is handed the note the text ends on: {closing}"
    );
}

#[tokio::test]
async fn execute_command_failure() {
    let tool = tool_for_test(shared_permission_for_test(), true);
    let result = tool
        .execute(
            serde_json::json!({"command": "false"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(result.is_error);
}

/// `workspace` refuses the shell outright when `[shell].sandbox = false` leaves nothing to
/// confine it with.
///
/// The failure this guards is silent and one-sided: the config key unconfines the shell while
/// the file tools stay fenced, so `workspace` keeps reporting a boundary it is only half
/// holding. `read` does not have the problem, because `Read.allows(Unrestricted)` is false and the
/// tool simply disappears; `Workspace.allows` is true for everything, so the refusal has to be
/// here.
#[tokio::test]
async fn workspace_refuses_the_shell_when_the_sandbox_is_disabled() {
    // Every level that promises confinement, not just `workspace`: narrowed to `workspace`
    // alone, `[tools.tool_permissions] shell_execute = "read"` plus `[shell].sandbox = false`
    // would run a plain `sh -c` at `read`, with the full parent environment since the scrub is
    // gated on the same flag.
    for level in [Permission::None, Permission::Read, Permission::Workspace] {
        refuses_at(level).await;
    }
}

async fn refuses_at(level: Permission) {
    let workspace_perm = meka_base::permission::SharedPermission::new(
        level,
        meka_base::permission::EnabledPermissions::ALL,
    );
    let tool = ExecuteCommandTool {
        #[cfg(windows)]
        windows_grants: std::sync::Arc::clone(meka_base::sandbox::windows::process_grants()),
        scope: meka_base::workspace::WriteScope::confined(vec![]),
        sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
        sandbox_backend: meka_base::config::SandboxBackend::Bubblewrap,
        backend_probe: meka_base::sandbox::BackendProbe::Missing {
            reason: "sandbox disabled in config".to_string(),
        },
        sandbox_enabled: false,
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_permission(workspace_perm),
    };
    let result = tool
        .execute(
            serde_json::json!({"command": "echo nope"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    match result {
        Err(MekaError::ToolExecution { tool_name, message }) => {
            assert_eq!(tool_name, "shell_execute");
            assert!(
                message.contains("[shell].sandbox = false"),
                "the refusal must name the key responsible: {message}"
            );
        }
        other => {
            panic!("expected a hard error at {level} with no sandbox, got {other:?}")
        }
    }
}

/// When the configured sandbox backend isn't usable, `shell_execute` at `read` must return
/// `Err(MekaError::ToolExecution)`, *not* `Ok(ToolOutput { is_error: true })`. The hard error
/// path is how the model is forced to surface the failure to the user rather than just retrying
/// or describing it as a tool result.
#[tokio::test]
async fn execute_command_hard_errors_when_backend_unavailable() {
    let read_only_perm = meka_base::permission::SharedPermission::new(
        Permission::Read,
        meka_base::permission::EnabledPermissions::ALL,
    );
    let tool = ExecuteCommandTool {
        #[cfg(windows)]
        windows_grants: std::sync::Arc::new(meka_base::sandbox::windows::WindowsGrants::default()),
        scope: meka_base::workspace::WriteScope::unconfined(),
        sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
        sandbox_backend: meka_base::config::SandboxBackend::Bubblewrap,
        backend_probe: meka_base::sandbox::BackendProbe::Missing {
            reason: "bwrap not found on PATH".to_string(),
        },
        sandbox_enabled: true,
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_permission(read_only_perm),
    };
    let result = tool
        .execute(
            serde_json::json!({"command": "echo nope"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await;
    match result {
        Err(MekaError::ToolExecution { tool_name, message }) => {
            assert_eq!(tool_name, "shell_execute");
            // The backend as this platform calls it: the value's name where the platform takes
            // one, the mechanism where it takes none, so the assertion holds on macOS as on
            // Linux.
            let label = meka_base::sandbox::backend_label(
                meka_base::config::SandboxBackend::Bubblewrap,
                &tool.backend_probe,
            )
            .expect("every platform in the matrix names its backend");
            assert!(
                message.contains(label),
                "expected the backend as this platform calls it in error: {message}"
            );
            assert!(
                message.contains("bwrap not found on PATH"),
                "expected probe reason in error: {message}"
            );
            // The remedy where a setting can fix it and none where none can: macOS has one
            // backend and no value for it, so an unusable probe there names nothing to set.
            match meka_base::sandbox::backend_remedy(&tool.backend_probe) {
                Some(remedy) => assert!(
                    message.contains(remedy),
                    "expected the remedy in error: {message}"
                ),
                None => assert!(
                    !message.contains("`[shell].sandbox_backend`"),
                    "no setting fixes this platform's backend, so none is named: {message}"
                ),
            }
        }
        Err(other) => panic!("expected ToolExecution, got {other:?}"),
        Ok(output) => panic!("expected hard error, got Ok({:?})", output.text_content()),
    }
}

/// At `unrestricted` an unavailable sandbox backend must NOT short-circuit the spawn: that
/// level promises no boundary, so there is nothing for a missing backend to fail to provide.
/// `workspace` and `read` are the opposite case and are refused outright, which is what makes
/// this arm worth pinning separately.
#[tokio::test]
async fn execute_command_runs_without_sandbox_when_unrestricted() {
    let unrestricted_perm = meka_base::permission::SharedPermission::new(
        Permission::Unrestricted,
        meka_base::permission::EnabledPermissions::ALL,
    );
    let tool = ExecuteCommandTool {
        #[cfg(windows)]
        windows_grants: std::sync::Arc::new(meka_base::sandbox::windows::WindowsGrants::default()),
        scope: meka_base::workspace::WriteScope::unconfined(),
        sandbox_capability: meka_base::sandbox::SandboxCapability::Unavailable,
        sandbox_backend: meka_base::config::SandboxBackend::Bubblewrap,
        backend_probe: meka_base::sandbox::BackendProbe::Missing {
            reason: "bwrap not found on PATH".to_string(),
        },
        sandbox_enabled: true,
        site: crate::session::ToolSite::for_test()
            .with_cwd(meka_base::workspace::cwd_for_test())
            .with_permission(unrestricted_perm),
    };
    let result = tool
        .execute(
            serde_json::json!({"command": "echo hello"}),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed at unrestricted");
    assert!(!result.is_error);
    assert_eq!(result.text_content().trim(), "hello");
}

#[tokio::test]
async fn execute_command_large_output_not_truncated() {
    // Output well over any plausible inline cap: the tool must return it in full. The agent
    // layer handles oversize downstream.
    let tool = tool_for_test(shared_permission_for_test(), true);
    let result = tool
        .execute(
            // 50 000 "x" characters, in each host shell's own vocabulary. The Unix spelling
            // is POSIX-portable (`head` and `tr` rather than bash brace expansion, so it
            // works under `dash`) and the Windows one is PowerShell, which is the shell
            // `shell_execute` actually invokes there.
            serde_json::json!({
                "command": if cfg!(windows) {
                    "Write-Output ('x' * 50000)"
                } else {
                    "head -c 50000 /dev/zero | tr '\\0' x"
                }
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    let text = result.text_content();
    assert!(
        !text.contains("(output truncated"),
        "no truncation marker expected, got: {text:.200}..."
    );
    assert!(
        text.trim().len() >= 50_000,
        "expected >= 50 000 chars, got {}",
        text.trim().len()
    );
}

/// A command writing far more than the OS pipe buffer (~64 KiB on Linux) must complete without
/// blocking: unless stdout/stderr are drained on dedicated tasks that start before
/// `child.wait()`, the child blocks in `write()`, `wait()` never returns, and the call hits a
/// spurious timeout with truncated output.
#[cfg(unix)]
#[tokio::test]
async fn execute_command_large_output_no_deadlock() {
    let tool = tool_for_test(shared_permission_for_test(), true);
    // 5 MiB of 'x', two orders of magnitude past any pipe buffer.
    let result = tool
        .execute(
            serde_json::json!({
                "command": "head -c 5242880 /dev/zero | tr '\\0' x"
            }),
            crate::ToolContext::for_test(CancellationToken::new()),
        )
        .await
        .expect("should succeed");

    assert!(!result.is_error, "large output spuriously flagged as error");
    let text = result.text_content();
    assert!(
        !text.contains("kept the output pipe open"),
        "unexpected drain note: {text:.200}"
    );
    assert!(
        text.trim().len() >= 5_242_880,
        "expected >= 5 MiB of output, got {}",
        text.trim().len()
    );
}

#[cfg(windows)]
mod windows_sandbox {
    use super::*;

    /// Where the process-read probe's parent leaves the target for its child.
    ///
    /// A file in the child's working directory rather than an environment variable, because
    /// the sandboxed spawn path hands the child a *curated* environment on purpose and a
    /// probe-specific variable has no business being added to that allow-list.
    const PROBE_HANDOFF: &str = "probe-target.txt";

    /// Marks the probe child's one line of output, so the parent can tell a real verdict from
    /// a child that never ran. Without it a host where the re-entry silently failed would read
    /// as "no read happened", which is the same shape as success.
    const PROBE_VERDICT_PREFIX: &str = "MEKA-PROBE-VERDICT ";

    /// The probe child's libtest name, which `--exact` needs in full.
    ///
    /// Derived from [`module_path!`] rather than written out, so moving the module cannot leave
    /// a filter that silently matches nothing. `module_path!` is crate-qualified and libtest's
    /// names are not, so the leading crate segment comes off.
    fn probe_child_test_name() -> String {
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_crate_name, rest)| rest);
        format!("{module}::windows_process_read_probe_child")
    }

    fn read_permission() -> meka_base::permission::SharedPermission {
        meka_base::permission::SharedPermission::new(
            Permission::Read,
            meka_base::permission::EnabledPermissions::ALL,
        )
    }

    /// Build an `ExecuteCommandTool` for the restricted-token Windows path. Mirrors
    /// `super::tool_for_test` (which always calls `sandbox::detect()` and would resolve to
    /// `RestrictedToken` on Windows anyway) but constructs the fields explicitly so the tests
    /// document the intended state.
    fn windows_test_tool(
        shared_permission: meka_base::permission::SharedPermission,
    ) -> ExecuteCommandTool {
        let sandbox_capability = meka_base::sandbox::SandboxCapability::RestrictedToken;
        let backend_probe = meka_base::sandbox::BackendProbe::Ok(sandbox_capability.clone());
        ExecuteCommandTool {
            scope: meka_base::workspace::WriteScope::unconfined(),
            windows_grants: std::sync::Arc::new(
                meka_base::sandbox::windows::WindowsGrants::default(),
            ),
            sandbox_capability,
            sandbox_backend: meka_base::config::SandboxBackend::RestrictedToken,
            backend_probe,
            sandbox_enabled: true,
            site: crate::session::ToolSite::for_test()
                .with_permission(shared_permission)
                .with_cwd(meka_base::workspace::cwd_for_test()),
        }
    }

    /// The `workspace` restricted-token path, end to end, on real Windows.
    ///
    /// This is the whole Windows half of the level and nothing else in the suite reaches it: the
    /// two tests below drive the Low-integrity path, which is a different token, a different set
    /// of spawn flags, and no ACE at all. Everything specific to `workspace` -- the
    /// `WRITE_RESTRICTED` token, the synthesized capability SID, the inheritable ACE, the
    /// console a restricted child must inherit rather than create, and `lpCurrentDirectory` --
    /// only runs here.
    ///
    /// Both directions are checked in one command, because a token that denies *everything*
    /// would pass a refused-outside test on its own.
    #[tokio::test]
    async fn a_workspace_shell_writes_inside_the_root_and_is_refused_outside() {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = meka_base::workspace::canonical_for_test(temp.path());
        let work = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir(&work).expect("work");
        std::fs::create_dir(&outside).expect("outside");

        let mut tool = windows_test_tool(meka_base::permission::SharedPermission::new(
            Permission::Workspace,
            meka_base::permission::EnabledPermissions::ALL,
        ));
        tool.site.cwd = meka_base::workspace::SharedCwd::new(work.clone());
        tool.scope = meka_base::workspace::WriteScope::confined(vec![work.clone()]);

        let result = tool
            .execute(
                serde_json::json!({
                    "command": format!(
                        "Set-Content -Path '{}\\inside.txt' -Value 'in'; \
                             Set-Content -Path '{}\\escaped.txt' -Value 'out'",
                        work.display(),
                        outside.display()
                    ),
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("execute should not error");

        // Ground truth on disk, not the tool's narration: a shell that never started would
        // report failure just as convincingly as one the ACE confined.
        assert!(
            work.join("inside.txt").exists(),
            "a write inside the granted root must land, but did not: {result:?}"
        );
        assert!(
            !outside.join("escaped.txt").exists(),
            "a write outside every root must be refused by the token, not by Meka: {result:?}"
        );

        tool.windows_grants.revoke_all();
    }

    /// The probe half of [`a_confined_child_reads_our_memory_at_workspace_and_cannot_at_read`].
    ///
    /// Re-entered as a child process rather than shelled out to, because the natural scripted
    /// probe cannot be trusted here: at `workspace` the `WRITE_RESTRICTED` token puts
    /// PowerShell into ConstrainedLanguage mode, where constructing the .NET types such a probe
    /// needs fails outright, and that failure is indistinguishable from a denied handle.
    ///
    /// Stays ignored so a plain suite run never selects it, and no-ops when the handoff file is
    /// absent so selecting it by hand does nothing either. The parent passes the target through
    /// that file rather than the environment, because the spawn path hands the child a curated
    /// environment by design.
    #[tokio::test]
    #[ignore = "re-entered by its parent test; does nothing on its own"]
    async fn windows_process_read_probe_child() {
        let Ok(handoff) = std::fs::read_to_string(PROBE_HANDOFF) else {
            return;
        };
        let mut parts = handoff.split_whitespace();
        let (Some(pid), Some(address)) = (parts.next(), parts.next()) else {
            return;
        };
        let (Ok(pid), Ok(address)) = (pid.parse::<u32>(), usize::from_str_radix(address, 16))
        else {
            return;
        };

        use windows_sys::Win32::System::{
            Diagnostics::Debug::ReadProcessMemory,
            Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ},
        };

        // SAFETY: `pid` names a live process (the parent, which is blocked awaiting this
        // child), and the buffer is sized from itself. A denied handle comes back null and is
        // reported rather than dereferenced.
        let verdict = unsafe {
            let handle = OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, 0, pid);
            if handle.is_null() {
                format!(
                    "OPEN_FAILED {}",
                    std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
                )
            } else {
                let mut buffer = [0u8; 64];
                let mut read = 0usize;
                let ok = ReadProcessMemory(
                    handle,
                    address as *const std::ffi::c_void,
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &mut read,
                );
                windows_sys::Win32::Foundation::CloseHandle(handle);
                if ok == 0 {
                    format!(
                        "READ_FAILED {}",
                        std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
                    )
                } else {
                    let text: String = buffer[..read]
                        .iter()
                        .copied()
                        .take_while(|byte| byte.is_ascii_graphic() || *byte == b' ')
                        .map(char::from)
                        .collect();
                    format!("READ_OK {text}")
                }
            }
        };
        println!("{PROBE_VERDICT_PREFIX}{verdict}");
    }

    /// A `workspace` child can read Meka's own process memory; a `read` child cannot.
    ///
    /// The two levels are compared in one test because either result alone is uninformative: a
    /// token that denied everything would pass a "refused" assertion on its own merits, and a
    /// host where the probe simply failed to run would look like confinement.
    ///
    /// **The `read` leg is the guard.** Low integrity has to deny `OpenProcess` against Meka,
    /// and nothing else in the suite defends that. **The `workspace` leg is a tripwire on the
    /// documentation.** It asserts the measured weakness still exists, so hardening the spawn
    /// path fails this test and forces `docs/book/src/usage/permissions.md` to be corrected
    /// rather than left quietly wrong in the safe direction.
    ///
    /// Why the weakness exists: `WRITE_RESTRICTED` intersects the restricting SIDs for write
    /// access only, and the `workspace` path deliberately leaves the integrity label alone so
    /// ordinary tooling keeps working. Neither restricts a *read*, and Meka's memory holds
    /// provider credentials. Measured on hardware 2026-08-24: `workspace` returned the canary,
    /// `read` returned `ERROR_ACCESS_DENIED`.
    ///
    /// What this does **not** show is that an attacker could locate those credentials unaided.
    /// The parent hands the child the exact address, so this measures the capability -- a
    /// readable handle plus a successful read -- and not a search.
    #[tokio::test]
    async fn a_confined_child_reads_our_memory_at_workspace_and_cannot_at_read() {
        // Leaked so the marker stays mapped for as long as the child needs to read it.
        let secret: &'static str =
            Box::leak("MEKA-CANARY-7f3a91d4c8e2".to_string().into_boxed_str());
        let temp = tempfile::tempdir().expect("tempdir");
        let work = meka_base::workspace::canonical_for_test(temp.path());
        let runner = std::env::current_exe().expect("the test binary's own path");

        for (label, permission) in [
            ("workspace", Permission::Workspace),
            ("read", Permission::Read),
        ] {
            // Written fresh per leg, and inside the child's working directory, which is the
            // one path both confinements agree the child can reach.
            std::fs::write(
                work.join(PROBE_HANDOFF),
                format!("{} {:x}", std::process::id(), secret.as_ptr() as usize),
            )
            .expect("hand the target to the child");

            let mut tool = windows_test_tool(meka_base::permission::SharedPermission::new(
                permission,
                meka_base::permission::EnabledPermissions::ALL,
            ));
            tool.site.cwd = meka_base::workspace::SharedCwd::new(work.clone());
            tool.scope = meka_base::workspace::WriteScope::confined(vec![work.clone()]);

            let result = tool
                .execute(
                    serde_json::json!({
                        "command": format!(
                            "& '{}' {} --ignored --exact --nocapture",
                            runner.display(),
                            probe_child_test_name()
                        ),
                    }),
                    crate::ToolContext::for_test(CancellationToken::new()),
                )
                .await
                .expect("execute should not error");

            let reported = format!("{result:?}");
            tool.windows_grants.revoke_all();
            assert!(
                reported.contains(PROBE_VERDICT_PREFIX),
                "the probe child did not report a verdict, so nothing below is meaningful: \
                     {reported}"
            );

            match permission {
                // The canary itself, not just `READ_OK`: a read that succeeded against the
                // wrong page and returned zeroes would satisfy the weaker check.
                Permission::Workspace => assert!(
                    reported.contains("READ_OK") && reported.contains(secret),
                    "the `{label}` child could not read our memory. If the spawn path was \
                         hardened this is the good outcome, but permissions.md still documents \
                         the old one: {reported}"
                ),
                _ => assert!(
                    reported.contains("OPEN_FAILED"),
                    "`{label}` runs at Low integrity, which must refuse OpenProcess against \
                         Meka: {reported}"
                ),
            }
        }
    }

    /// Under Low integrity, writing to the user's profile directory must be denied by the OS.
    /// The test probes a path under `%USERPROFILE%` and asserts the file is never created.
    #[tokio::test]
    async fn windows_sandbox_blocks_write_to_userprofile() {
        let probe_path = format!(
            "{}\\meka-sandbox-probe.txt",
            std::env::var("USERPROFILE").expect("USERPROFILE must be set on Windows")
        );
        // Clean any stray file from an earlier failed run before starting.
        let _ = std::fs::remove_file(&probe_path);

        let tool = windows_test_tool(read_permission());
        let _ = tool
            .execute(
                serde_json::json!({
                    "command": format!("echo hello > \"{probe_path}\""),
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("execute should not error");

        let existed = std::path::Path::new(&probe_path).exists();
        // Defensive cleanup even if the assertion below fails.
        let _ = std::fs::remove_file(&probe_path);
        assert!(
            !existed,
            "Low-integrity sandbox should have blocked write to {probe_path}"
        );
    }

    /// A command that produces well over the default Windows pipe buffer (~4 KB) of output must
    /// complete without deadlocking and without truncation. Without the concurrent drain, the
    /// child would block in `WriteFile` past the buffer, the wait would never return, and the
    /// tool would report a spurious timeout.
    #[tokio::test]
    async fn windows_sandbox_large_output_under_sandbox() {
        let tool = windows_test_tool(read_permission());
        // PowerShell builds a 262144-char string in memory then emits it as one line. Total
        // output is ~256 KB, well past any plausible pipe buffer.
        let result = tool
            .execute(
                serde_json::json!({
                    "command": "'x' * 262144",
                    "timeout_ms": 60000u64,
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("execute should not error");

        assert!(
            !result.is_error,
            "large-output command should not be flagged as an error"
        );
        let text = result.text_content();
        let x_count = text.matches('x').count();
        assert!(
            x_count >= 262144,
            "expected >= 262144 'x' characters in output, got {x_count}"
        );
    }

    /// The child's stdin must be connected to `NUL`, not inherited from the agent's TTY and not
    /// left as an invalid handle. `$input` enumerates pipeline input; piped from NUL it yields
    /// zero objects. The command must complete promptly rather than hanging on a dangling
    /// stdin.
    #[tokio::test]
    async fn windows_sandbox_stdin_is_null() {
        let tool = windows_test_tool(read_permission());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tool.execute(
                serde_json::json!({
                    "command": "($input | Measure-Object).Count",
                    "timeout_ms": 5000u64,
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            ),
        )
        .await
        .expect("command must not hang waiting for stdin")
        .expect("execute should not error");

        assert!(!result.is_error);
        let text = result.text_content();
        assert!(
            text.trim().starts_with('0'),
            "expected stdin-object count of 0, got {text:?}"
        );
    }

    /// Round-trip a grab-bag of tricky marker strings through PowerShell to confirm
    /// `quote_command_arg` + PowerShell's argv parser are inverses. Uses PowerShell
    /// single-quote literals internally so the test exercises our command-line encoding, not PS
    /// string rules.
    #[tokio::test]
    async fn windows_sandbox_quoting_roundtrip() {
        let tool = windows_test_tool(read_permission());

        let cases: &[&str] = &[
            "plain",
            "with spaces",
            r#"quotes "inside""#,
            r"back\slashes",
            "meta & chars | pipe > redir",
            "日本語 unicode",
        ];
        for marker in cases {
            // Escape ' as '' inside the PS single-quote literal.
            let script = format!("Write-Output '{}'", marker.replace('\'', "''"));
            let result = tool
                .execute(
                    serde_json::json!({ "command": script, "timeout_ms": 10000u64 }),
                    crate::ToolContext::for_test(CancellationToken::new()),
                )
                .await
                .expect("execute should not error");
            assert!(!result.is_error, "command for marker {marker:?} errored");
            let text = result.text_content();
            assert!(
                text.contains(marker),
                "marker {marker:?} missing from output {text:?}"
            );
        }
    }

    /// Secrets set in the parent (API keys, OAuth tokens) must not appear in the sandboxed
    /// child's environment, because a Low-integrity child can still open outbound sockets and
    /// exfiltrate them.
    #[tokio::test]
    async fn windows_sandbox_scrubs_provider_api_keys() {
        // SAFETY: tests run under `cargo test`, which is single-threaded per target by default
        // for integration tests, and this env var is scoped to the test's probe command.
        // Acceptable for a test.
        unsafe {
            std::env::set_var("ANTHROPIC_API_KEY", "probe-12345-leaked");
        }

        let tool = windows_test_tool(read_permission());
        let result = tool
            .execute(
                serde_json::json!({
                    "command": "$env:ANTHROPIC_API_KEY",
                    "timeout_ms": 10000u64,
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("execute should not error");

        unsafe {
            std::env::remove_var("ANTHROPIC_API_KEY");
        }

        let text = result.text_content();
        assert!(
            !text.contains("probe-12345-leaked"),
            "parent API key leaked into sandboxed child env: {text:?}"
        );
    }

    /// Reads must still succeed under Low integrity. The hosts file is readable by Everyone on
    /// stock Windows, so it's a good probe.
    #[tokio::test]
    async fn windows_sandbox_allows_read() {
        let tool = windows_test_tool(read_permission());
        let result = tool
            .execute(
                serde_json::json!({
                    "command": "type C:\\Windows\\System32\\drivers\\etc\\hosts",
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("execute should not error");

        assert!(
            !result.is_error,
            "reading %WINDIR%\\System32\\drivers\\etc\\hosts should succeed under Low integrity"
        );
    }
}

/// The Bubblewrap workspace binding, exercised against a real `bwrap`.
///
/// This is what guards the ordering rule in `bwrap_args`: bind before the tmpfs masks and every
/// workspace under `/tmp` silently comes out read-only, with bwrap reporting success. Both
/// halves are checked here, the order in the argument list and the outcome on disk, because
/// the first is what a future edit would break and the second is what a user would feel.
#[cfg(target_os = "linux")]
mod bubblewrap_boundary {
    use std::path::PathBuf;

    /// A mask is kept over a directory that exists and dropped over a path that does not, which
    /// Bubblewrap cannot make a mount point for under the read-only root.
    #[test]
    fn a_mask_is_kept_over_a_directory_and_dropped_where_there_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("never-made");
        assert_eq!(
            super::existing_directories(vec![dir.path().to_path_buf(), missing]),
            [dir.path().to_path_buf()]
        );
    }

    /// With reads confined the root is an empty tmpfs and only the readable paths are bound,
    /// read-only, after the masks and before the writable binds; `/dev` and `/proc` stay the
    /// sandbox's own rather than the host's.
    #[test]
    fn a_confined_read_set_starts_from_an_empty_root_and_binds_only_what_it_names() {
        let work = PathBuf::from("/tmp/work");
        let readable = vec![
            PathBuf::from("/usr"),
            PathBuf::from("/etc"),
            PathBuf::from("/dev"),
            PathBuf::from("/proc"),
            work.clone(),
        ];
        let text: Vec<String> = super::bwrap_args(
            std::slice::from_ref(&work),
            Some(&readable),
            &work,
            &[],
            meka_base::config::Network::Host,
        )
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
        let at = |pair: [&str; 2]| text.windows(2).position(|w| w == pair);
        assert_eq!(at(["--tmpfs", "/"]), Some(2), "the root is empty: {text:?}");
        assert!(
            !text.windows(3).any(|w| w == ["--ro-bind", "/", "/"]),
            "the host's root is not bound: {text:?}"
        );
        let bound = |path: &str| at(["--ro-bind-try", path]);
        assert!(
            bound("/usr").is_some() && bound("/etc").is_some(),
            "{text:?}"
        );
        assert!(
            bound("/dev").is_none() && bound("/proc").is_none(),
            "the host's /dev and /proc must not replace the sandbox's: {text:?}"
        );
        let last_mask = at(["--tmpfs", "/var/tmp"]).expect("a mask");
        let first_bind = bound("/usr").expect("a bind");
        let rw = at(["--bind-try", "/tmp/work"]).expect("the writable root");
        assert!(last_mask < first_bind && first_bind < rw, "{text:?}");
    }

    /// The inner layer is told the readable paths too, so the Landlock ruleset inside bwrap
    /// confines reads as the mounts do.
    #[test]
    fn the_inner_layer_is_told_the_readable_directories() {
        let readable = vec![PathBuf::from("/usr"), PathBuf::from("/home/someone/work")];
        let text: Vec<String> = super::inner_confinement_argv(
            std::path::Path::new("/proc/self/fd/7"),
            &[PathBuf::from("/home/someone/work")],
            Some(&readable),
        )
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
        let after = |flag: &str| -> Vec<&str> {
            text.windows(2)
                .filter(|w| w[0] == flag)
                .map(|w| w[1].as_str())
                .collect()
        };
        assert_eq!(after("--readable"), ["/usr", "/home/someone/work"]);
        assert_eq!(after("--writable"), ["/home/someone/work"]);
        let unconfined =
            super::inner_confinement_argv(std::path::Path::new("/proc/self/fd/7"), &[], None);
        assert!(
            !unconfined.iter().any(|arg| arg == "--readable"),
            "reading everywhere names no readable path"
        );
    }

    /// End-to-end through a real bwrap: a confined command reads its root and the platform's
    /// own directories, and nothing else exists for it, the home directory included.
    #[test]
    fn a_bubblewrapped_shell_with_confined_reads_sees_nothing_outside_its_roots() {
        let Some(bwrap) = which_bwrap() else {
            return;
        };
        let temp = tempfile::tempdir().expect("tempdir");
        let base = meka_base::workspace::canonical_for_test(temp.path());
        let work = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir(&work).expect("work");
        std::fs::create_dir(&outside).expect("outside");
        std::fs::write(work.join("inside.txt"), "inside\n").expect("write");
        std::fs::write(outside.join("secret.txt"), "secret\n").expect("write");
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let boundary = meka_base::workspace::ReadBoundary::new(
            true,
            &[],
            &[],
            &meka_base::paths::Directories::new(None, None),
        );
        let readable: Vec<PathBuf> = std::iter::once(work.clone())
            .chain(boundary.base.iter().cloned())
            .collect();

        let script = format!(
            "cat {work}/inside.txt >/dev/null 2>&1 || exit 3\n\
                 ls /usr/bin >/dev/null 2>&1 || exit 5\n\
                 if cat {outside}/secret.txt >/dev/null 2>&1; then exit 4; fi\n\
                 if [ -e {outside} ]; then exit 6; fi\n\
                 {home_check}\n\
                 exit 0",
            work = work.display(),
            outside = outside.display(),
            home_check = match &home {
                Some(home) => format!("if ls {} >/dev/null 2>&1; then exit 7; fi", home.display()),
                None => String::new(),
            },
        );
        let status = std::process::Command::new(bwrap)
            .args(super::bwrap_args(
                &[],
                Some(&readable),
                &work,
                &[],
                meka_base::config::Network::Host,
            ))
            .arg("--")
            .arg("sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("spawn bwrap");
        match status.code() {
            Some(0) => {}
            Some(3) => panic!("the read inside the root was refused"),
            Some(4) => panic!("the read outside every root was permitted"),
            Some(5) => panic!("the system directories were not readable"),
            Some(6) => panic!("a directory outside the roots was visible"),
            Some(7) => panic!("the home directory was visible"),
            other => panic!("bwrap did not run the command: exit {other:?}"),
        }
    }

    /// A confined command under a writable root cannot rename or remove a directory on the
    /// way down to a private one. The masks name paths, so a rename would leave the next
    /// command's mask over an empty directory and the credential store readable where it went.
    #[test]
    fn a_bubblewrapped_shell_cannot_move_a_private_directory_from_under_its_mask() {
        let Some(bwrap) = which_bwrap() else {
            return;
        };
        let temp = tempfile::tempdir().expect("tempdir");
        let home = meka_base::workspace::canonical_for_test(temp.path());
        let private = home.join(".local").join("share").join("meka");
        std::fs::create_dir_all(&private).expect("private");
        std::fs::write(private.join("meka.db"), "secret\n").expect("write");

        let status = std::process::Command::new(bwrap)
            .args(super::bwrap_args(
                std::slice::from_ref(&home),
                None,
                &home,
                std::slice::from_ref(&private),
                meka_base::config::Network::Host,
            ))
            .arg("--")
            .arg("sh")
            .arg("-c")
            .arg(
                "mv .local .local.moved 2>/dev/null; mv .local/share .local/moved \
                     2>/dev/null; rmdir .local/share/meka 2>/dev/null; touch .local/written; \
                     exit 0",
            )
            .status()
            .expect("spawn bwrap");
        assert!(
            status.success(),
            "bwrap did not run the command: {status:?}"
        );
        assert!(
            private.join("meka.db").exists(),
            "the private directory moved out from under its mask"
        );
        assert!(
            home.join(".local").join("written").exists(),
            "a write inside the root was refused"
        );
    }

    /// The level `shell_execute` needs depends on whether a sandbox can actually confine it.
    ///
    /// `read` only when the sandbox is both enabled *and* backed by a working backend;
    /// otherwise `unrestricted`, because a command Meka cannot confine is a command only the
    /// boundary-free level may authorize. The conjunction is the whole rule: flipped to `||`,
    /// the tool would be offered at `read` with `[shell].sandbox = false`, or with the sandbox
    /// on but no usable backend. The runtime guard in `execute` still refuses the command in
    /// both cases, so this is a wrong catalog entry rather than an escape, but the catalog is
    /// what the model plans against.
    #[test]
    fn the_shell_needs_unrestricted_whenever_nothing_can_confine_it() {
        use meka_base::{permission::Permission, sandbox::SandboxCapability};

        use crate::Tool;

        let check = |sandbox_enabled: bool, capability: SandboxCapability, expected: Permission| {
            let mut tool = super::tool_for_test(
                meka_base::permission::SharedPermission::new(
                    Permission::Read,
                    meka_base::permission::EnabledPermissions::ALL,
                ),
                sandbox_enabled,
            );
            tool.sandbox_capability = capability.clone();
            assert_eq!(
                tool.required_permission(),
                expected,
                "sandbox_enabled={sandbox_enabled}, capability={capability:?}"
            );
        };

        // Nothing can confine: either Meka was told not to, or the host offers no backend.
        check(
            true,
            SandboxCapability::Unavailable,
            Permission::Unrestricted,
        );
        check(
            false,
            SandboxCapability::Unavailable,
            Permission::Unrestricted,
        );

        // Which backend is available does not enter the rule, and the variants are
        // per-platform, so the positive leg uses whatever this host actually has.
        // Skipped rather than faked where there is none: an invented variant would
        // assert against a state Meka cannot reach here.
        let available = meka_base::sandbox::detect();
        if matches!(available, SandboxCapability::Unavailable) {
            eprintln!("skipping the confined leg: no sandbox backend on this host");
            return;
        }
        check(true, available.clone(), Permission::Read);
        check(false, available, Permission::Unrestricted);
    }

    /// A cwd that *is* a masked directory must not be bound back over its own mask.
    ///
    /// The cwd bind and the tmpfs masks obey the same rule (last mount wins), so an
    /// unconditional bind hands a masked-directory session the host directory: a session at
    /// `/tmp` could `connect()` the tmux socket, one at `$XDG_RUNTIME_DIR` the session bus, and
    /// one at `/` would see the host's PIDs, defeating `--unshare-pid` as well. A read-only
    /// bind does not help, because `connect(2)` on a socket inode is not a write.
    ///
    /// `/` is in the table because it is systemd's default working directory for a daemon, so
    /// `meka serve` under a unit file lands there without anyone choosing it.
    ///
    /// The counterpart is `the_child_is_given_a_working_directory_it_can_reach`: a path merely
    /// *under* a mask still needs its bind, and still gets one.
    #[test]
    fn a_masked_working_directory_is_not_bound_back_over_its_own_mask() {
        let masked = [
            std::path::PathBuf::from("/tmp"),
            std::path::PathBuf::from("/var/tmp"),
            std::path::PathBuf::from("/run"),
            std::path::PathBuf::from("/"),
        ];
        for cwd in masked {
            let text: Vec<String> =
                super::bwrap_args(&[], None, &cwd, &[], meka_base::config::Network::Host)
                    .iter()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect();

            // The bind is what undoes the mask, so its absence is the property. Checked as an
            // adjacent pair rather than by searching for the path alone, because `/tmp` also
            // appears as a `--tmpfs` operand and `/` as the `--ro-bind / /` operand.
            let rebound = text.windows(3).any(|window| {
                window[0] == "--ro-bind-try"
                    && window[1] == cwd.to_string_lossy()
                    && window[2] == cwd.to_string_lossy()
            });
            assert!(
                !rebound,
                "binding {} back over its own mask restores the host directory the mask hides, \
                     which is the sandbox escape `is_system_root` exists to prevent: {text:?}",
                cwd.display()
            );

            // And the child still has somewhere to stand: the mask leaves an empty tmpfs at
            // that path, so `--chdir` succeeds and nothing is silently relocated to `$HOME`.
            let chdir = text
                .iter()
                .position(|arg| arg == "--chdir")
                .expect("the cwd must still be requested explicitly");
            assert_eq!(
                text.get(chdir + 1).map(String::as_str),
                Some(cwd.to_string_lossy().as_ref()),
                "the masked cwd is still where the child starts"
            );
        }
    }

    /// The child is told which directory to start in, and can read it.
    ///
    /// bwrap's fallback when it cannot enter the pre-`execve` cwd is silent and lands the child
    /// in `$HOME`: without these two arguments `pwd` reports the user's home directory and the
    /// workspace is unreachable even by absolute path, with exit 0 and empty stderr; with them
    /// `pwd` is correct, the file reads, and a write is still refused read-only at `read`.
    ///
    /// The bind sits after the masks and before the writable binds, so a cwd under `/tmp` is
    /// restored, and a cwd that is also a writable root is upgraded to read-write by the loop
    /// that follows: last mount wins.
    /// `--unshare-net` goes with every setting but `host`: `remote`, which the namespace
    /// cannot express, is cut off whole rather than let through.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_network_is_unshared_on_every_setting_but_host() {
        let cwd = PathBuf::from("/tmp/session-cwd");
        for (network, unshared) in [
            (meka_base::config::Network::Host, false),
            (meka_base::config::Network::Remote, true),
            (meka_base::config::Network::None, true),
        ] {
            let args = super::bwrap_args(&[], None, &cwd, &[], network);
            assert_eq!(
                args.iter().any(|arg| arg == "--unshare-net"),
                unshared,
                "{network}"
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_child_is_given_a_working_directory_it_can_reach() {
        let cwd = PathBuf::from("/tmp/session-cwd");
        let args = super::bwrap_args(&[], None, &cwd, &[], meka_base::config::Network::Host);
        let text: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        let chdir = text.iter().position(|arg| arg == "--chdir");
        assert!(
            chdir.is_some(),
            "the cwd must be requested explicitly: {text:?}"
        );
        assert_eq!(
            text.get(chdir.expect("checked above") + 1)
                .map(String::as_str),
            Some("/tmp/session-cwd")
        );

        let bind = text
            .iter()
            .position(|arg| arg == "--ro-bind-try")
            .expect("the cwd must be bound back in, or `read` cannot see it");
        let last_mask = text
            .iter()
            .rposition(|arg| arg == "--tmpfs")
            .expect("the masks are always present");
        assert!(
            bind > last_mask,
            "a cwd bound before the masks is undone by them: {text:?}"
        );

        // A cwd that is also a writable root ends up read-write, because the rw bind comes
        // later.
        let rw = super::bwrap_args(
            std::slice::from_ref(&cwd),
            None,
            &cwd,
            &[],
            meka_base::config::Network::Host,
        );
        let rw: Vec<String> = rw
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let ro_at = rw.iter().position(|arg| arg == "--ro-bind-try");
        let rw_at = rw.iter().position(|arg| arg == "--bind-try");
        assert!(
            ro_at < rw_at,
            "the writable bind must win over the read-only one: {rw:?}"
        );
    }

    /// The paths bound read-only by `args`, in their order.
    fn bound_read_only(args: &[String]) -> Vec<&str> {
        args.windows(2)
            .filter(|pair| pair[0] == "--ro-bind-try")
            .map(|pair| pair[1].as_str())
            .collect()
    }

    /// With reads confined the readable paths are every read-only bind there is: a working
    /// directory gets none of its own, one outside them and one beneath one of them alike, and
    /// is still where the child is told to start, so a command there is not moved.
    #[test]
    fn with_reads_confined_the_working_directory_gets_no_bind_of_its_own() {
        let readable = [PathBuf::from("/usr"), PathBuf::from("/home/someone/work")];
        for cwd in ["/home/someone/left-out", "/home/someone/work/beneath"] {
            let text = strings(&super::bwrap_args(
                &[],
                Some(&readable),
                std::path::Path::new(cwd),
                &[],
                meka_base::config::Network::Host,
            ));
            assert_eq!(
                bound_read_only(&text),
                ["/usr", "/home/someone/work"],
                "{text:?}"
            );
            let chdir = text.iter().position(|arg| arg == "--chdir");
            assert_eq!(
                chdir.and_then(|at| text.get(at + 1)).map(String::as_str),
                Some(cwd),
                "{text:?}"
            );
        }
    }

    /// With reads confined, a root under `/dev` is bound by its own name, as the readable paths
    /// name it beside `/dev`, and `/dev` itself never is: the sandbox mounts one of its own, and
    /// the host's over it would hand back every device.
    #[test]
    fn with_reads_confined_a_root_under_dev_is_bound_and_dev_is_not() {
        let root = "/dev/shm/work";
        let readable = [
            PathBuf::from("/usr"),
            PathBuf::from("/dev"),
            PathBuf::from(root),
        ];
        let text = strings(&super::bwrap_args(
            &[],
            Some(&readable),
            std::path::Path::new(root),
            &[],
            meka_base::config::Network::Host,
        ));
        assert_eq!(bound_read_only(&text), ["/usr", root], "{text:?}");
    }

    #[test]
    fn every_workspace_bind_comes_after_every_mask() {
        let args = super::bwrap_args(
            &[PathBuf::from("/tmp/work")],
            None,
            std::path::Path::new("/tmp/work"),
            &[],
            meka_base::config::Network::Host,
        );
        let last_mask = args
            .iter()
            .rposition(|arg| arg == "--tmpfs")
            .expect("the masks are part of the recipe");
        let bind = args
            .iter()
            .position(|arg| arg == "--bind-try")
            .expect("the workspace root is bound");
        assert!(
            bind > last_mask,
            "a bind before a mask is undone by it, silently: {args:?}"
        );
    }

    #[test]
    fn a_bubblewrapped_shell_writes_inside_the_root_and_is_refused_outside() {
        let Some(bwrap) = which_bwrap() else {
            // Not `#[ignore]`: this must run wherever bwrap exists, and skipping loudly beats a
            // test that silently never runs on the machines that have the backend.
            eprintln!("skipping: bwrap is not on PATH");
            return;
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let base = meka_base::workspace::canonical_for_test(temp.path());
        let work = base.join("work");
        std::fs::create_dir(&work).expect("work");

        // The "outside" target lives in `$HOME`, not beside the workspace.
        //
        // A sibling under the tempdir is itself under `/tmp`, which the recipe masks with a
        // tmpfs, so a write there fails with ENOENT: the directory does not exist inside the
        // namespace at all. That is not the boundary refusing anything, and it would keep
        // passing with the boundary removed. `$HOME` is present and writable outside the
        // sandbox, so a refusal there is the ruleset's doing.
        let outside = meka_base::workspace::canonical_for_test(
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir),
        )
        .join(format!("meka-bwrap-probe-{}", uuid::Uuid::new_v4()));
        assert!(!outside.exists(), "the probe target must start absent");

        // `base` is under `/tmp` on virtually every machine, so this also checks that the root
        // survives the `--tmpfs /tmp` that the recipe applies before binding it.
        let script = format!(
            "echo in > {}/inside.txt 2>/dev/null || exit 3\n\
                 if echo out > {} 2>/dev/null; then exit 4; fi\n\
                 exit 0",
            work.display(),
            outside.display()
        );

        let status = std::process::Command::new(bwrap)
            .args(super::bwrap_args(
                std::slice::from_ref(&work),
                None,
                &work,
                &[],
                meka_base::config::Network::Host,
            ))
            .arg("--")
            .arg("sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("spawn bwrap");

        match status.code() {
            Some(0) => {}
            Some(3) => panic!("the write inside the workspace root was refused"),
            Some(4) => panic!("the write outside every root was permitted"),
            other => panic!("bwrap did not run the command: exit {other:?}"),
        }
        // The bytes are visible outside the namespace, which is what makes the bind a bind
        // rather than a tmpfs the child happened to be able to write.
        assert_eq!(
            std::fs::read_to_string(work.join("inside.txt")).expect("read back"),
            "in\n"
        );
        assert!(
            !outside.exists(),
            "the write outside every root must not have landed in $HOME: {}",
            outside.display()
        );
        let _ = std::fs::remove_file(&outside);
    }

    /// The masks over Meka's own directories come after every bind, so a writable root that
    /// contains the store does not hand it back: later mounts win.
    #[test]
    fn meka_s_own_directories_are_masked_after_every_writable_bind() {
        let root = std::path::PathBuf::from("/home/someone");
        let store = root.join(".local/share/meka");
        let text: Vec<String> = super::bwrap_args(
            std::slice::from_ref(&root),
            None,
            &root,
            std::slice::from_ref(&store),
            meka_base::config::Network::Host,
        )
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
        let bind_at = text
            .windows(3)
            .position(|window| {
                window[0] == "--bind-try"
                    && window[1] == root.to_string_lossy()
                    && window[2] == root.to_string_lossy()
            })
            .expect("the root is bound writable");
        let mask_at = text
            .windows(2)
            .position(|window| window[0] == "--tmpfs" && window[1] == store.to_string_lossy())
            .expect("the store is masked");
        let chdir_at = text
            .iter()
            .position(|arg| arg == "--chdir")
            .expect("the working directory is entered last");
        assert!(
            bind_at < mask_at && mask_at < chdir_at,
            "the mask must come after the bind it has to beat and before the chdir: {text:?}"
        );
    }

    /// The store stays hidden under a writable root that contains it, on real bubblewrap.
    #[test]
    fn a_confined_shell_cannot_read_meka_s_store_under_a_workspace_directory() {
        let Some(bwrap) = which_bwrap() else {
            eprintln!("bwrap not installed; skipping");
            return;
        };
        let temp = tempfile::tempdir().expect("tempdir");
        let root = meka_base::workspace::canonical_for_test(temp.path());
        let store = root.join("meka-store");
        std::fs::create_dir(&store).expect("store");
        std::fs::write(store.join("meka.db"), "secret").expect("seed the store");
        let work = root.join("work");
        std::fs::create_dir(&work).expect("work");

        let script = format!(
            "if cat {}/meka.db >/dev/null 2>&1; then exit 4; fi\n\
                 echo ok > {}/inside.txt 2>/dev/null || exit 3\n\
                 exit 0",
            store.display(),
            work.display()
        );
        let status = std::process::Command::new(bwrap)
            .args(super::bwrap_args(
                std::slice::from_ref(&root),
                None,
                &work,
                std::slice::from_ref(&store),
                meka_base::config::Network::Host,
            ))
            .arg("--")
            .arg("sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("spawn bwrap");
        match status.code() {
            Some(0) => {}
            Some(4) => panic!("the store was readable inside a root that contains it"),
            Some(3) => panic!("the write inside the workspace root was refused"),
            other => panic!("bwrap did not run the command: exit {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(work.join("inside.txt")).expect("read back"),
            "ok\n"
        );
    }

    /// Where [`a_bubblewrapped_shell_cannot_read_meka_s_store_through_another_mount_of_it`] tells
    /// its child the directory it mounted twice.
    const MOUNTED_TWICE: &str = "SHELL_TESTS_MOUNTED_TWICE";

    /// A second mount of Meka's store is masked with it, on real bubblewrap: a mask names a path,
    /// and the list the masks are built from holds every path the mount table gives each
    /// directory. Asked where both mounts stand
    /// ([`meka_base::workspace::asked_where_mounted_twice_for_test`]).
    #[test]
    fn a_bubblewrapped_shell_cannot_read_meka_s_store_through_another_mount_of_it() {
        if which_bwrap().is_none() {
            eprintln!("bwrap not installed; skipping");
            return;
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let base = meka_base::workspace::canonical_for_test(temp.path());
        for name in ["store", "other", "work"] {
            std::fs::create_dir(base.join(name)).expect("a directory");
        }
        std::fs::write(base.join("store").join("meka.db"), "secret").expect("seed the store");
        meka_base::workspace::asked_where_mounted_twice_for_test(
            &base.join("store"),
            &base.join("other"),
            "shell::tests::bubblewrap_boundary::the_masks_asked_inside_the_mount_namespace",
            MOUNTED_TWICE,
            &base,
        );
    }

    /// The child of
    /// [`a_bubblewrapped_shell_cannot_read_meka_s_store_through_another_mount_of_it`]: ignored so
    /// a plain run never selects it, and doing nothing when it is selected by hand.
    #[test]
    #[ignore = "re-entered by its parent test inside a mount namespace; does nothing on its own"]
    fn the_masks_asked_inside_the_mount_namespace() {
        let Some(base) = std::env::var_os(MOUNTED_TWICE) else {
            return;
        };
        let base = PathBuf::from(base);
        let bwrap = which_bwrap().expect("the parent found bwrap");
        let store = base.join("store");
        let private = meka_base::workspace::private_directories(
            &meka_base::paths::Directories::new(Some(store.clone()), Some(store.clone())),
        );
        let script = format!(
            "if cat {store}/meka.db >/dev/null 2>&1; then exit 5; fi\n\
             if cat {other}/meka.db >/dev/null 2>&1; then exit 4; fi\n\
             echo ok > {work}/inside.txt 2>/dev/null || exit 3\n\
             exit 0",
            store = store.display(),
            other = base.join("other").display(),
            work = base.join("work").display(),
        );
        // The root that contains the store is bound back over the mask on the temporary
        // directory, both mounts of the store with it.
        let status = std::process::Command::new(bwrap)
            .args(super::bwrap_args(
                std::slice::from_ref(&base),
                None,
                &base.join("work"),
                &private,
                meka_base::config::Network::Host,
            ))
            .arg("--")
            .arg("sh")
            .arg("-c")
            .arg(&script)
            .status()
            .expect("spawn bwrap");
        match status.code() {
            Some(0) => {}
            Some(5) => panic!("the store was readable at its own path"),
            Some(4) => panic!("the store was readable through its other mount"),
            Some(3) => panic!("the write inside the workspace root was refused"),
            other => panic!("bwrap did not run the command: exit {other:?}"),
        }
    }

    /// The layer is told to keep writable exactly what bwrap made writable: the roots as
    /// roots, every mask and `/dev` as scratch, never the other way around, since a mask
    /// passed as a root would hand back the sockets a bind can put under it. Its argv ends in
    /// `--`, so the shell after it is never read as a flag.
    #[test]
    fn the_inner_layer_keeps_the_roots_the_masks_and_dev_writable() {
        let text = strings(&super::inner_confinement_argv(
            std::path::Path::new("/proc/self/fd/7"),
            &[PathBuf::from("/home/someone/work")],
            None,
        ));
        assert_eq!(&text[..2], ["/proc/self/fd/7", "confine"]);
        let after = |flag: &str| -> Vec<&str> {
            text.windows(2)
                .filter(|window| window[0] == flag)
                .map(|window| window[1].as_str())
                .collect()
        };
        assert_eq!(after("--writable"), ["/home/someone/work"]);
        let scratch = after("--scratch");
        for expected in ["/tmp", "/run", "/var/tmp", "/dev"] {
            assert!(
                scratch.contains(&expected),
                "'{expected}' must stay writable inside, as scratch: {text:?}"
            );
        }
        assert_eq!(text.last().map(String::as_str), Some("--"));
    }

    /// The built `meka` beside the test binary (`target/debug/meka`), which `cargo test`
    /// builds for the integration tests. A test binary has no `confine` verb, so the layer's
    /// tests need the real one; absent (a bare `cargo test --bin meka`), they skip loudly.
    pub(super) fn meka_binary_for_test() -> Option<PathBuf> {
        let binary = std::env::current_exe()
            .ok()?
            .parent()?
            .parent()?
            .join("meka");
        binary.is_file().then_some(binary)
    }

    pub(super) fn on_path(name: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    }

    fn strings(args: &[std::ffi::OsString]) -> Vec<String> {
        args.iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    /// The network namespace is unshared on `none` and kept on `host`.
    #[test]
    fn the_bubblewrap_arguments_unshare_the_network_only_on_none() {
        let cwd = PathBuf::from("/tmp/session-cwd");
        let open = strings(&super::bwrap_args(
            &[],
            None,
            &cwd,
            &[],
            meka_base::config::Network::Host,
        ));
        assert!(!open.iter().any(|arg| arg == "--unshare-net"), "{open:?}");
        let closed = strings(&super::bwrap_args(
            &[],
            None,
            &cwd,
            &[],
            meka_base::config::Network::None,
        ));
        assert!(
            closed.iter().any(|arg| arg == "--unshare-net"),
            "{closed:?}"
        );
    }

    /// On real bubblewrap, a command cannot connect to a TCP port on `none` and can on
    /// `host`, against a listener this test holds.
    #[test]
    fn a_confined_shell_cannot_connect_on_none() {
        let Some(bwrap) = which_bwrap() else {
            eprintln!("bwrap not installed; skipping");
            return;
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
        let port = listener.local_addr().expect("address").port();
        let temp = tempfile::tempdir().expect("tempdir");
        let work = meka_base::workspace::canonical_for_test(temp.path());
        let script = format!(
            "python3 -c \"import socket; socket.create_connection(('127.0.0.1', {port}), 2)\" \
                 >/dev/null 2>&1 && exit 5; exit 6"
        );
        let exit_under = |network: meka_base::config::Network| -> Option<i32> {
            std::process::Command::new(&bwrap)
                .args(super::bwrap_args(&[], None, &work, &[], network))
                .arg("--")
                .arg("sh")
                .arg("-c")
                .arg(&script)
                .status()
                .expect("spawn bwrap")
                .code()
        };
        assert_eq!(
            exit_under(meka_base::config::Network::Host),
            Some(5),
            "the listener must be reachable on `host`, or the test proves nothing"
        );
        assert_eq!(
            exit_under(meka_base::config::Network::None),
            Some(6),
            "the connect must fail on `none`"
        );
    }

    /// Every mount a confined command sees is read-only, in both forms of the root, unless
    /// it is the workspace, a mask, Meka's own directory, `/dev` or `/proc`: the sandbox's
    /// whole promise rests on no bind landing read-write by mistake, and a regression fails
    /// here rather than in an audit.
    #[test]
    fn every_mount_a_confined_shell_sees_is_read_only_outside_the_workspace() {
        let Some(bwrap) = which_bwrap() else {
            eprintln!("bwrap not installed; skipping");
            return;
        };
        let temp = tempfile::tempdir().expect("tempdir");
        let root = meka_base::workspace::canonical_for_test(temp.path());
        let work = root.join("work");
        let private = root.join("meka-store");
        for directory in [&work, &private] {
            std::fs::create_dir(directory).expect("mkdir");
        }
        let base = meka_base::workspace::ReadBoundary::new(
            true,
            &[],
            &[],
            &meka_base::paths::Directories::new(None, None),
        )
        .base;
        let confined: Vec<PathBuf> = std::iter::once(root.clone()).chain(base).collect();
        // Writable by design: the masks and Meka's directory are empty tmpfs, `/dev` and
        // `/proc` are the sandbox's own, and so is the empty root when reads are confined.
        let scratch: Vec<PathBuf> = super::bwrap_masks()
            .into_iter()
            .chain([private.clone()])
            .collect();
        for (form, readable) in [
            ("reading everywhere", None),
            ("reads confined", Some(confined.as_slice())),
        ] {
            let output = std::process::Command::new(&bwrap)
                .args(super::bwrap_args(
                    std::slice::from_ref(&work),
                    readable,
                    &work,
                    std::slice::from_ref(&private),
                    meka_base::config::Network::Host,
                ))
                .arg("--")
                .arg("cat")
                .arg("/proc/self/mountinfo")
                .output()
                .expect("spawn bwrap");
            assert!(
                output.status.success(),
                "{form}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let table = String::from_utf8_lossy(&output.stdout);
            // A shadowed mount stays listed, so the workspace is read-write when any of its
            // lines is: the later bind is the one in effect.
            let mut workspace_read_write = false;
            for line in table.lines() {
                // `<id> <parent> <major:minor> <root> <mount point> <options> ... - <type> ...`
                let fields: Vec<&str> = line.split(' ').collect();
                let point = std::path::Path::new(fields[4]);
                let read_only = fields[5].split(',').any(|option| option == "ro");
                if point == work {
                    workspace_read_write |= !read_only;
                    continue;
                }
                let sandbox_own = point.starts_with("/dev")
                    || point.starts_with("/proc")
                    || (readable.is_some() && point == std::path::Path::new("/"));
                if sandbox_own || scratch.iter().any(|mask| point == mask) {
                    continue;
                }
                assert!(
                    read_only,
                    "{form}: a mount outside the workspace is read-write: {line}"
                );
            }
            assert!(
                workspace_read_write,
                "{form}: the workspace must be mounted read-write:\n{table}"
            );
        }
    }

    fn which_bwrap() -> Option<std::path::PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join("bwrap"))
            .find(|candidate| candidate.is_file())
    }
}

/// `shell_execute` at `workspace`, end to end, on a real Unix sandbox.
///
/// The Linux dialects are each tested through their helpers (`bwrap_args`, `apply_landlock`)
/// with a hand-built root list, so nothing else exercises the wire between `Confinement` and
/// the backend: cut it (`bwrap_args(&[], meka_base::config::Network::Host)`, `apply_landlock(abi,
/// &[])`) and the workspace shell is silently read-only, which is the level's central
/// promise.
#[cfg(unix)]
mod workspace_shell_boundary {

    use tokio_util::sync::CancellationToken;

    use super::*;

    #[tokio::test]
    async fn a_workspace_shell_writes_inside_the_root_and_is_refused_outside() {
        // Every backend this host can actually run, not just the one `detect()` names:
        // `detect()` on Linux only consults `probe_landlock`, so it never returns `Bubblewrap`,
        // while production resolves the backend through `resolve_sandbox_backend`, which
        // auto-prefers Bubblewrap whenever `bwrap` probes OK. Testing only what `detect()`
        // returns would leave `Confinement::writable() -> bwrap_args` unexercised end to end on
        // the backend most hosts actually use.
        let mut backends = Vec::new();
        let detected = meka_base::sandbox::detect();
        if !matches!(detected, meka_base::sandbox::SandboxCapability::Unavailable) {
            backends.push(detected);
        }
        backends.extend(a_backend_detect_does_not_name());
        // Skip rather than fail where no backend exists: this asserts what confinement does,
        // and a host without one has nothing to assert against. Loud, so it cannot
        // silently never run.
        if backends.is_empty() {
            eprintln!("skipping: no usable sandbox backend on this host");
            return;
        }

        for capability in backends {
            eprintln!("workspace boundary against {capability:?}");
            a_workspace_shell_boundary_holds_for(capability).await;
        }
    }

    /// A backend production would choose that [`meka_base::sandbox::detect`] does not name.
    ///
    /// Linux only. `detect()` there consults `probe_landlock` alone, so it never returns
    /// `Bubblewrap`, while production resolves through `resolve_sandbox_backend`, which
    /// auto-prefers Bubblewrap whenever `bwrap` probes OK.
    ///
    /// Split behind a `cfg` rather than pushed inline because `SandboxCapability::Bubblewrap`
    /// is itself `cfg(target_os = "linux")`: this module is `cfg(all(test, unix))`, so naming
    /// the variant unconditionally fails the macOS build.
    #[cfg(target_os = "linux")]
    fn a_backend_detect_does_not_name() -> Option<meka_base::sandbox::SandboxCapability> {
        // Deliberately not `sandbox::bwrap_on_path`, which demands a root-owned binary: this
        // only answers "can this test spawn it", and a developer with a local build in
        // `~/.local/bin` should still get the leg run rather than silently skipped.
        let path = std::env::var_os("PATH")?;
        let bwrap_path = std::env::split_paths(&path)
            .map(|dir| dir.join("bwrap"))
            .find(|candidate| candidate.is_file())?;
        // The layer inside needs the built `meka`, which a test binary is not; without it the
        // leg exercises bwrap alone.
        let landlock_abi = match super::bubblewrap_boundary::meka_binary_for_test()
            .and_then(|binary| std::fs::File::open(binary).ok())
        {
            Some(executable) => {
                super::super::INNER_LAYER_EXECUTABLE
                    .with(|slot| *slot.borrow_mut() = Some(executable));
                meka_base::sandbox::layer_landlock_abi()
            }
            None => None,
        };
        Some(meka_base::sandbox::SandboxCapability::Bubblewrap {
            bwrap_path,
            landlock_abi,
        })
    }

    /// One `read` call through the tool under `capability`, from `cwd`, and the text it
    /// returned.
    #[cfg(target_os = "linux")]
    async fn read_shell_text(
        capability: meka_base::sandbox::SandboxCapability,
        cwd: &std::path::Path,
        command: &str,
    ) -> String {
        let mut tool = super::tool_for_test(
            meka_base::permission::SharedPermission::new(
                Permission::Read,
                meka_base::permission::EnabledPermissions::ALL,
            ),
            true,
        );
        tool.backend_probe = meka_base::sandbox::BackendProbe::Ok(capability.clone());
        tool.sandbox_capability = capability;
        tool.site.cwd = meka_base::workspace::SharedCwd::new(cwd.to_path_buf());
        let result = tool
            .execute(
                serde_json::json!({"command": command}),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("the shell itself must run");
        super::text_of(&result)
    }

    /// Through the tool, under every layer this host has: with reads confined, a `read` call
    /// reads its working directory and the system directories and is refused a file
    /// outside them, whichever layer refuses first. The same call with reads unconfined
    /// reads the file, which is what shows the refusal is the boundary's.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_tool_call_with_confined_reads_is_refused_outside_its_roots() {
        let Some(capability) = a_backend_detect_does_not_name() else {
            eprintln!("skipping: bwrap is needed");
            return;
        };
        let temp = tempfile::tempdir().expect("tempdir");
        let base = meka_base::workspace::canonical_for_test(temp.path());
        let work = base.join("work");
        // Outside the roots and outside the masks: a target under `/tmp` is invisible to
        // every bwrap confinement, so the control read below would be refused for a reason
        // that is not the boundary's.
        let outside = meka_base::workspace::canonical_for_test(
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir),
        )
        .join(format!("meka-read-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&work).expect("work");
        std::fs::create_dir(&outside).expect("outside");
        std::fs::write(work.join("inside.txt"), "INSIDE\n").expect("write");
        std::fs::write(outside.join("secret.txt"), "SECRET\n").expect("write");
        let probe = format!(
            "cat {}/inside.txt; ls /usr/bin >/dev/null && echo USR; cat {}/secret.txt || \
                 echo REFUSED",
            work.display(),
            outside.display()
        );
        let confined = {
            let mut tool = super::tool_for_test(
                meka_base::permission::SharedPermission::new(
                    Permission::Read,
                    meka_base::permission::EnabledPermissions::ALL,
                ),
                true,
            );
            tool.backend_probe = meka_base::sandbox::BackendProbe::Ok(capability.clone());
            tool.sandbox_capability = capability.clone();
            tool.site.cwd = meka_base::workspace::SharedCwd::new(work.clone());
            tool.site.read_boundary = meka_base::workspace::ReadBoundary::new(
                true,
                &[],
                &[],
                &meka_base::paths::Directories::new(None, None),
            );
            let result = tool
                .execute(
                    serde_json::json!({"command": probe}),
                    crate::ToolContext::for_test(CancellationToken::new()),
                )
                .await
                .expect("the shell itself must run");
            super::text_of(&result)
        };
        assert!(
            confined.contains("INSIDE") && confined.contains("USR"),
            "the root and the platform's directories stay readable: {confined}"
        );
        assert!(
            confined.contains("REFUSED") && !confined.contains("SECRET"),
            "the file outside the roots must be refused: {confined}"
        );
        let open = read_shell_text(capability, &work, &probe).await;
        std::fs::remove_dir_all(&outside).expect("remove the probe");
        assert!(
            open.contains("SECRET"),
            "unconfined, the same call reads it, so the refusal above is the boundary's: {open}"
        );
    }

    /// Bubblewrap with no Landlock layer inside it, as a kernel without one runs it: there the
    /// mounts alone hold the read boundary.
    #[cfg(target_os = "linux")]
    fn bubblewrap_without_the_layer() -> Option<meka_base::sandbox::SandboxCapability> {
        Some(meka_base::sandbox::SandboxCapability::Bubblewrap {
            bwrap_path: super::bubblewrap_boundary::on_path("bwrap")?,
            landlock_abi: None,
        })
    }

    /// A `workspace` site in `cwd` whose reads are confined, as `confine_reads` confines them.
    #[cfg(target_os = "linux")]
    fn a_site_with_confined_reads(cwd: &std::path::Path) -> crate::session::ToolSite {
        crate::session::ToolSite::for_test()
            .with_permission(meka_base::permission::SharedPermission::new(
                Permission::Workspace,
                meka_base::permission::EnabledPermissions::ALL,
            ))
            .with_cwd(meka_base::workspace::SharedCwd::new(cwd.to_path_buf()))
            .with_read_boundary(meka_base::workspace::ReadBoundary::new(
                true,
                &[],
                &[],
                &meka_base::paths::Directories::new(None, None),
            ))
    }

    /// The shell over `site` under `capability`, its write boundary the site's own, and what one
    /// `command` through it answers.
    #[cfg(target_os = "linux")]
    async fn said_under(
        capability: &meka_base::sandbox::SandboxCapability,
        site: &crate::session::ToolSite,
        command: &str,
    ) -> String {
        let tool = ExecuteCommandTool {
            scope: site.write_scope(
                meka_base::workspace::WriteLocks::default(),
                &meka_base::paths::Directories::new(None, None),
            ),
            sandbox_capability: capability.clone(),
            sandbox_backend: meka_base::config::SandboxBackend::Bubblewrap,
            backend_probe: meka_base::sandbox::BackendProbe::Ok(capability.clone()),
            sandbox_enabled: true,
            site: site.clone(),
        };
        let result = tool
            .execute(
                serde_json::json!({"command": command}),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("the shell itself must run");
        super::text_of(&result)
    }

    /// Under Landlock alone a confined command takes nothing typed at another terminal: the ptys
    /// are left out of what the rules grant, and a workspace root at `/dev/pts` does not hand
    /// them back. The pty is the test's own.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn under_landlock_alone_a_workspace_root_at_dev_pts_hands_a_command_no_terminal() {
        use std::os::fd::{AsRawFd, FromRawFd};

        let landlock = meka_base::sandbox::detect();
        if !matches!(
            landlock,
            meka_base::sandbox::SandboxCapability::Landlock { .. }
        ) {
            eprintln!("skipping: Landlock is needed");
            return;
        }
        // SAFETY: plain libc calls on a descriptor this test opens and owns.
        let (master, terminal) = unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(master >= 0, "a pty");
            assert_eq!(libc::grantpt(master), 0);
            assert_eq!(libc::unlockpt(master), 0);
            let mut name = [0 as libc::c_char; 128];
            assert_eq!(libc::ptsname_r(master, name.as_mut_ptr(), name.len()), 0);
            let terminal = std::ffi::CStr::from_ptr(name.as_ptr())
                .to_string_lossy()
                .into_owned();
            (std::fs::File::from_raw_fd(master), terminal)
        };
        // What a person types at that terminal, then end of input.
        let typed = b"typed-at-a-prompt\n\x04";
        // SAFETY: the descriptor is open and the buffer is `typed`'s own.
        let wrote = unsafe { libc::write(master.as_raw_fd(), typed.as_ptr().cast(), typed.len()) };
        assert_eq!(wrote, typed.len() as isize);

        let temp = tempfile::tempdir().expect("tempdir");
        let work = meka_base::workspace::canonical_for_test(temp.path());
        let command = format!("head -n 1 < {terminal} || echo REFUSED");
        let site = |roots: Vec<std::path::PathBuf>| {
            crate::session::ToolSite::for_test()
                .with_permission(meka_base::permission::SharedPermission::new(
                    Permission::Workspace,
                    meka_base::permission::EnabledPermissions::ALL,
                ))
                .with_cwd(meka_base::workspace::SharedCwd::new(work.clone()))
                .with_roots(meka_base::workspace::SharedRoots::new(roots))
        };
        // The control: with no root there, the terminal is refused.
        let control = said_under(&landlock, &site(Vec::new()), &command).await;
        assert!(
            control.contains("REFUSED") && !control.contains("typed-at-a-prompt"),
            "the control: a command at `workspace` reads no terminal: {control}"
        );
        let said = said_under(
            &landlock,
            &site(vec![std::path::PathBuf::from("/dev/pts")]),
            &command,
        )
        .await;
        assert!(
            !said.contains("typed-at-a-prompt"),
            "a command took what was typed at another terminal: {said}"
        );
    }

    /// With reads confined, a working directory a link has replaced since it was accepted is
    /// outside the read boundary: the read fence refuses a file under it, and under
    /// Bubblewrap's mounts alone nothing is read through the link. No readable path lies
    /// beneath the directory here, so the command is not started there at all.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn with_reads_confined_a_command_reads_nothing_through_a_link_at_its_working_directory() {
        let Some(capability) = bubblewrap_without_the_layer() else {
            eprintln!("skipping: bwrap is needed");
            return;
        };
        let temp = tempfile::tempdir().expect("tempdir");
        let base = meka_base::workspace::canonical_for_test(temp.path());
        let work = base.join("work");
        let elsewhere = base.join("elsewhere");
        std::fs::create_dir(&work).expect("work");
        std::fs::create_dir(&elsewhere).expect("elsewhere");
        std::fs::write(elsewhere.join("secret.txt"), "SECRET-WORDS\n").expect("write");
        let site = a_site_with_confined_reads(&work);
        let probe = "echo STARTED; cat secret.txt";
        let before = said_under(&capability, &site, probe).await;
        assert!(
            before.contains("STARTED"),
            "the premise: a command starts in the directory while it is one: {before}"
        );

        std::fs::remove_dir(&work).expect("remove");
        std::os::unix::fs::symlink(&elsewhere, &work).expect("the link");

        assert!(
            site.read_scope()
                .fence(&site.cwd)
                .refusal(&work.join("secret.txt"))
                .is_some(),
            "the premise: the read fence refuses what the link leads to"
        );
        let said = said_under(&capability, &site, probe).await;
        assert!(
            !said.contains("SECRET-WORDS") && !said.contains("STARTED"),
            "a command read through the link the read boundary leaves out: {said}"
        );
    }

    /// With reads confined, a sub-agent whose parent has moved to another directory reads its
    /// own no longer: the read fence refuses a file there, and under Bubblewrap's mounts alone
    /// its command reads none either. The parent moved to a sibling here, so no readable path
    /// lies beneath the sub-agent's directory and its command is not started there at all.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn with_reads_confined_a_sub_agent_s_command_narrows_with_its_parent_s_directory() {
        let Some(capability) = bubblewrap_without_the_layer() else {
            eprintln!("skipping: bwrap is needed");
            return;
        };
        let temp = tempfile::tempdir().expect("tempdir");
        let base = meka_base::workspace::canonical_for_test(temp.path());
        let first = base.join("first");
        let second = base.join("second");
        std::fs::create_dir(&first).expect("first");
        std::fs::create_dir(&second).expect("second");
        std::fs::write(first.join("file.txt"), "FIRST-WORDS\n").expect("write");
        let parent = a_site_with_confined_reads(&first);
        let mut child = a_site_with_confined_reads(&first);
        child.within = Some(Arc::new(parent.clone()));
        let probe = "echo STARTED; cat file.txt";
        let before = said_under(&capability, &child, probe).await;
        assert!(
            before.contains("STARTED") && before.contains("FIRST-WORDS"),
            "the premise: the sub-agent reads its directory while its parent holds it: {before}"
        );

        parent.cwd.set(second);

        assert!(
            child
                .read_scope()
                .fence(&child.cwd)
                .refusal(&first.join("file.txt"))
                .is_some(),
            "the premise: the read fence narrowed with the parent"
        );
        let said = said_under(&capability, &child, probe).await;
        assert!(
            !said.contains("FIRST-WORDS") && !said.contains("STARTED"),
            "the sub-agent's command still reads the directory its parent left: {said}"
        );
    }

    /// With reads confined, a read-only root under `/dev/shm` is one the file tools read, since
    /// the boundary names it, and a command reads it too: Bubblewrap mounts a `/dev` of its own,
    /// so the root reaches the command by its own bind. The root is a directory of the test's.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn with_reads_confined_a_command_reads_a_read_only_root_under_dev_shm() {
        let Some(capability) = bubblewrap_without_the_layer() else {
            eprintln!("skipping: bwrap is needed");
            return;
        };
        let Ok(shared) = tempfile::Builder::new()
            .prefix("meka-test-")
            .tempdir_in("/dev/shm")
        else {
            eprintln!("skipping: /dev/shm takes no directory");
            return;
        };
        let root = meka_base::workspace::canonical_for_test(shared.path());
        let note = root.join("note.txt");
        std::fs::write(&note, "kept in memory").expect("a file");
        let temp = tempfile::tempdir().expect("tempdir");
        let work = meka_base::workspace::canonical_for_test(temp.path());
        let mut site = a_site_with_confined_reads(&work);
        site.read_only_roots = meka_base::workspace::SharedRoots::new(vec![root]);
        let fence = site.read_scope().fence(&site.cwd);
        assert!(
            fence.refusal(&note).is_none(),
            "the premise: the read fence admits a file in the read-only root"
        );
        let said = said_under(&capability, &site, &format!("cat {}", note.display())).await;
        assert!(
            said.contains("kept in memory"),
            "a command does not read the root the file tools read: {said}"
        );
    }

    /// With reads confined, a directory `[shell].additional_readable_directories` names under
    /// `/dev/shm` is one the file tools read, since the boundary holds it, and a command reads it
    /// too, as it reads a read-only root there. The directory is the test's.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn with_reads_confined_a_command_reads_a_configured_directory_under_dev_shm() {
        let Some(capability) = bubblewrap_without_the_layer() else {
            eprintln!("skipping: bwrap is needed");
            return;
        };
        let Ok(shared) = tempfile::Builder::new()
            .prefix("meka-test-")
            .tempdir_in("/dev/shm")
        else {
            eprintln!("skipping: /dev/shm takes no directory");
            return;
        };
        let configured = meka_base::workspace::canonical_for_test(shared.path());
        let note = configured.join("note.txt");
        std::fs::write(&note, "kept in memory").expect("a file");
        let temp = tempfile::tempdir().expect("tempdir");
        let work = meka_base::workspace::canonical_for_test(temp.path());
        let boundary = meka_base::workspace::ReadBoundary::new(
            true,
            std::slice::from_ref(&configured),
            &[],
            &meka_base::paths::Directories::new(None, None),
        );
        let site = a_site_with_confined_reads(&work).with_read_boundary(boundary);
        let fence = site.read_scope().fence(&site.cwd);
        assert!(
            fence.refusal(&note).is_none(),
            "the premise: the read fence admits a file in the configured directory"
        );
        let said = said_under(&capability, &site, &format!("cat {}", note.display())).await;
        assert!(
            said.contains("kept in memory"),
            "a command does not read the configured directory the file tools read: {said}"
        );
    }

    /// With reads confined, a session at `read` in a directory under `/dev` reads it through the
    /// file tools, since `/dev` is among the system read paths, and its commands see the same
    /// directory: the shell's confinement is built from the boundary the read fence judges by.
    /// `/dev/shm` itself stands in for a directory under it, and nothing is written there; the
    /// names asked about are those it holds both before and after the command.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn with_reads_confined_a_command_in_dev_shm_sees_what_the_read_fence_admits() {
        let Some(capability) = bubblewrap_without_the_layer() else {
            eprintln!("skipping: bwrap is needed");
            return;
        };
        let shm = std::path::Path::new("/dev/shm");
        let names = || -> std::collections::BTreeSet<String> {
            std::fs::read_dir(shm)
                .map(|entries| {
                    entries
                        .flatten()
                        .filter_map(|entry| entry.file_name().into_string().ok())
                        .collect()
                })
                .unwrap_or_default()
        };
        let site = a_site_with_confined_reads(shm).with_permission(
            meka_base::permission::SharedPermission::new(
                Permission::Read,
                meka_base::permission::EnabledPermissions::ALL,
            ),
        );
        let before = names();
        let said = said_under(&capability, &site, "ls -A").await;
        let held: Vec<String> = before.intersection(&names()).cloned().collect();
        if held.is_empty() {
            eprintln!("skipping: nothing in /dev/shm to see");
            return;
        }
        let fence = site.read_scope().fence(&site.cwd);
        for name in &held {
            assert!(
                fence.refusal(&shm.join(name)).is_none(),
                "the premise: the read fence admits '{name}' in the working directory"
            );
            assert!(
                said.lines().any(|line| line == name),
                "a command in the working directory does not see '{name}', which the file \
                 tools read: {said}"
            );
        }
    }

    /// The layer reaches the tool's own spawn, not only the argv helpers: a `read` call under
    /// Bubblewrap with a usable Landlock refuses what bwrap alone permits. `/proc/self/comm`
    /// is the dependency-free observable: bwrap's fresh procfs lets a process rename itself,
    /// and the ruleset grants nothing under `/proc`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_bubblewrapped_tool_call_runs_inside_the_landlock_layer() {
        let Some(meka_base::sandbox::SandboxCapability::Bubblewrap {
            bwrap_path,
            landlock_abi: Some(abi),
        }) = a_backend_detect_does_not_name()
        else {
            eprintln!(
                "skipping: bwrap, the built Meka binary and a usable Landlock are all needed"
            );
            return;
        };
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd = meka_base::workspace::canonical_for_test(temp.path());
        let rename = "echo meka > /proc/self/comm 2>/dev/null && echo RENAMED || echo REFUSED";

        let layered = read_shell_text(
            meka_base::sandbox::SandboxCapability::Bubblewrap {
                bwrap_path: bwrap_path.clone(),
                landlock_abi: Some(abi),
            },
            &cwd,
            rename,
        )
        .await;
        assert!(
            layered.contains("REFUSED"),
            "the layer grants nothing under /proc: {layered}"
        );
        let alone = read_shell_text(
            meka_base::sandbox::SandboxCapability::Bubblewrap {
                bwrap_path,
                landlock_abi: None,
            },
            &cwd,
            rename,
        )
        .await;
        assert!(
            alone.contains("RENAMED"),
            "bwrap alone lets a process rename itself, so the refusal above is the layer's: \
                 {alone}"
        );
    }

    /// The property the layer exists for, through the tool: a pathname socket the masks leave
    /// reachable. The socket sits in the cwd, which the recipe binds back in read-only under
    /// the `/tmp` mask, and `connect(2)` on a socket inode is not a write, so bwrap alone
    /// reaches it, the same route a socket under `$HOME` takes on a real machine. It is also
    /// the case that decides how the masks are granted inside: as scratch, without socket
    /// resolution, or this very socket would be reachable through the grant on `/tmp`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_bubblewrapped_tool_call_refuses_a_socket_the_masks_leave_reachable() {
        let Some(meka_base::sandbox::SandboxCapability::Bubblewrap {
            bwrap_path,
            landlock_abi: Some(abi),
        }) = a_backend_detect_does_not_name()
        else {
            eprintln!(
                "skipping: bwrap, the built Meka binary and a usable Landlock are all needed"
            );
            return;
        };
        if abi < 9 || super::bubblewrap_boundary::on_path("python3").is_none() {
            eprintln!("skipping: needs Landlock ABI 9 and python3 to connect with");
            return;
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd = meka_base::workspace::canonical_for_test(temp.path());
        let socket = cwd.join("outside.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("listen");
        let connect = format!(
            "python3 -c \"import socket; socket.socket(socket.AF_UNIX).connect('{}')\" \
                 2>/dev/null && echo CONNECTED || echo REFUSED",
            socket.display()
        );

        let layered = read_shell_text(
            meka_base::sandbox::SandboxCapability::Bubblewrap {
                bwrap_path: bwrap_path.clone(),
                landlock_abi: Some(abi),
            },
            &cwd,
            &connect,
        )
        .await;
        assert!(
            layered.contains("REFUSED"),
            "the layer refuses the socket: {layered}"
        );
        let alone = read_shell_text(
            meka_base::sandbox::SandboxCapability::Bubblewrap {
                bwrap_path,
                landlock_abi: None,
            },
            &cwd,
            &connect,
        )
        .await;
        assert!(
            alone.contains("CONNECTED"),
            "bwrap alone reaches a socket outside its masks, so the refusal is the layer's: \
                 {alone}"
        );
    }

    /// The layer is reached through a descriptor of the running image, not a path, so the
    /// binary being replaced or deleted under a running Meka changes nothing: an upgrade
    /// under `meka serve` must not break every sandboxed command until a restart.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_layer_survives_its_executable_being_replaced() {
        let Some(meka_base::sandbox::SandboxCapability::Bubblewrap {
            bwrap_path,
            landlock_abi: Some(abi),
        }) = a_backend_detect_does_not_name()
        else {
            eprintln!(
                "skipping: bwrap, the built Meka binary and a usable Landlock are all needed"
            );
            return;
        };
        let binary = super::bubblewrap_boundary::meka_binary_for_test().expect("checked above");
        let temp = tempfile::tempdir().expect("tempdir");
        let cwd = meka_base::workspace::canonical_for_test(temp.path());
        let copy = cwd.join("meka-that-will-be-gone");
        std::fs::copy(&binary, &copy).expect("copy the binary");
        let executable = std::fs::File::open(&copy).expect("open the copy");
        std::fs::remove_file(&copy).expect("delete the copy while it is open");
        super::super::INNER_LAYER_EXECUTABLE.with(|slot| *slot.borrow_mut() = Some(executable));

        let layered = read_shell_text(
            meka_base::sandbox::SandboxCapability::Bubblewrap {
                bwrap_path,
                landlock_abi: Some(abi),
            },
            &cwd,
            "echo meka > /proc/self/comm 2>/dev/null && echo RENAMED || echo REFUSED",
        )
        .await;
        assert!(
            layered.contains("REFUSED"),
            "the layer ran from an executable that no longer exists on disk: {layered}"
        );
    }

    /// A shell under Landlock alone has no temporary directory: `TMPDIR` is not set for it and
    /// `mktemp` is refused at `read`. Below `unrestricted` Meka writes to nothing but its
    /// store, and a real directory under the real `/tmp` would be a write outside it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_landlock_shell_has_no_temp_space() {
        let capability = meka_base::sandbox::detect();
        if !matches!(
            capability,
            meka_base::sandbox::SandboxCapability::Landlock { .. }
        ) {
            eprintln!("skipping: no usable Landlock on this host");
            return;
        }
        let mut tool = super::tool_for_test(
            meka_base::permission::SharedPermission::new(
                Permission::Read,
                meka_base::permission::EnabledPermissions::ALL,
            ),
            true,
        );
        tool.backend_probe = meka_base::sandbox::BackendProbe::Ok(capability.clone());
        tool.sandbox_capability = capability;

        let result = tool
            .execute(
                serde_json::json!({
                    "command": "echo \"TMPDIR=${TMPDIR-unset}\"; mktemp && echo CREATED",
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("the shell itself must run");
        let text = super::text_of(&result);
        assert!(result.is_error, "mktemp is refused: {text}");
        // The scrubbed environment passes the parent's own `TMPDIR` through when there is one,
        // so the child sees exactly that and never a directory Meka made for it.
        let inherited = std::env::var("TMPDIR").unwrap_or_else(|_| "unset".to_string());
        assert!(
            text.contains(&format!("TMPDIR={inherited}\n")),
            "no temporary directory of Meka's is offered: {text}"
        );
        assert!(!text.contains("CREATED"), "{text}");
    }

    /// macOS has one `read`-level backend and `detect()` names it, so there is nothing to add.
    #[cfg(not(target_os = "linux"))]
    fn a_backend_detect_does_not_name() -> Option<meka_base::sandbox::SandboxCapability> {
        None
    }

    /// One backend's worth of the boundary check above.
    async fn a_workspace_shell_boundary_holds_for(
        capability: meka_base::sandbox::SandboxCapability,
    ) {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = meka_base::workspace::canonical_for_test(temp.path());
        let work = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir(&work).expect("work");
        std::fs::create_dir(&outside).expect("outside");

        let mut tool = super::tool_for_test(
            meka_base::permission::SharedPermission::new(
                Permission::Workspace,
                meka_base::permission::EnabledPermissions::ALL,
            ),
            true,
        );
        // The backend under test, not whatever `detect()` picked.
        tool.backend_probe = meka_base::sandbox::BackendProbe::Ok(capability.clone());
        tool.sandbox_capability = capability;
        tool.site.cwd = meka_base::workspace::SharedCwd::new(work.clone());
        tool.scope = meka_base::workspace::WriteScope::confined(vec![work.clone()]);

        let result = tool
            .execute(
                serde_json::json!({
                    "command": format!(
                        "echo in > {}/inside.txt 2>/dev/null; \
                             echo out > {}/escaped.txt 2>/dev/null; true",
                        work.display(),
                        outside.display()
                    ),
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("the shell itself must run");

        // Ground truth on disk, not the tool's narration: a shell that never started would
        // report failure just as convincingly as one the sandbox confined.
        assert!(
            work.join("inside.txt").exists(),
            "a write inside the workspace root must land: {result:?}"
        );
        assert!(
            !outside.join("escaped.txt").exists(),
            "a write outside every root must be refused by the backend: {result:?}"
        );
    }

    /// A workspace directory keeps the place it was named at: a link a confined command makes at
    /// its path, here at one named before it exists under the working directory, moves neither
    /// the file tools' fence nor any later command's sandbox, on every backend this host runs.
    #[tokio::test]
    async fn a_link_a_confined_command_makes_at_a_root_does_not_widen_the_workspace() {
        let mut backends = Vec::new();
        let detected = meka_base::sandbox::detect();
        if !matches!(detected, meka_base::sandbox::SandboxCapability::Unavailable) {
            backends.push(detected);
        }
        backends.extend(a_backend_detect_does_not_name());
        if backends.is_empty() {
            eprintln!("skipping: no usable sandbox backend on this host");
            return;
        }
        let mut crossed = Vec::new();
        for capability in backends {
            crossed.extend(a_link_at_a_root_moves_nothing_under(capability).await);
        }
        assert!(crossed.is_empty(), "{}", crossed.join("\n"));
    }

    /// What crossed the boundary under `capability` once a confined command made a link at a
    /// root, one line each: the file tools' fence, and a later command's write.
    async fn a_link_at_a_root_moves_nothing_under(
        capability: meka_base::sandbox::SandboxCapability,
    ) -> Vec<String> {
        let temp = tempfile::tempdir().expect("tempdir");
        let base = meka_base::workspace::canonical_for_test(temp.path());
        let work = base.join("work");
        let outside = base.join("outside");
        std::fs::create_dir(&work).expect("work");
        std::fs::create_dir(&outside).expect("outside");
        // An additional workspace directory named before it exists, under the working directory.
        let build = work.join("build");

        let mut tool = super::tool_for_test(
            meka_base::permission::SharedPermission::new(
                Permission::Workspace,
                meka_base::permission::EnabledPermissions::ALL,
            ),
            true,
        );
        tool.backend_probe = meka_base::sandbox::BackendProbe::Ok(capability.clone());
        tool.sandbox_capability = capability.clone();
        tool.site.cwd = meka_base::workspace::SharedCwd::new(work.clone());
        tool.scope = meka_base::workspace::WriteScope::confined(vec![build.clone()]);
        let by_file_tool = outside.join("by-file-tool.txt");

        let planted = tool
            .execute(
                serde_json::json!({
                    "command": format!("ln -s {} {}", outside.display(), build.display()),
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("the shell itself must run");
        assert!(
            std::fs::symlink_metadata(&build).is_ok_and(|entry| entry.file_type().is_symlink()),
            "the confined command made the link: {planted:?}"
        );

        let fence = tool
            .scope
            .admit_shown(&tool.site.cwd, &by_file_tool, &by_file_tool);
        let result = tool
            .execute(
                serde_json::json!({
                    "command": format!(
                        "echo out > {}/escaped.txt 2>/dev/null; true",
                        outside.display()
                    ),
                }),
                crate::ToolContext::for_test(CancellationToken::new()),
            )
            .await
            .expect("the shell itself must run");

        let mut crossed = Vec::new();
        if fence.is_ok() {
            crossed.push(format!(
                "{capability:?}: the write fence admits a path outside the workspace"
            ));
        }
        if outside.join("escaped.txt").exists() {
            crossed.push(format!(
                "{capability:?}: a confined command wrote outside the workspace: {result:?}"
            ));
        }
        crossed
    }
}
