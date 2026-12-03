use super::*;

/// A quiet child that lives until it is killed, where a test spawns one.
#[cfg(any(target_os = "linux", windows))]
fn sleeping_command() -> tokio::process::Command {
    #[cfg(windows)]
    let mut command = {
        let mut command = tokio::process::Command::new("cmd");
        command.args(["/c", "ping", "-n", "30", "127.0.0.1"]);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = tokio::process::Command::new("sleep");
        command.arg("30");
        command
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    command
}

/// A process killed by its id alone is gone at once, on each system: the kill of a child another
/// crate holds, which Meka reaches by nothing but the id.
#[cfg(any(target_os = "linux", windows))]
#[tokio::test]
async fn a_process_killed_by_its_id_is_gone_at_once() {
    let mut child = sleeping_command().spawn().expect("spawn the child");
    let id = child.id().expect("a running child");
    kill_process_now(id).expect("killed");
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
        .await
        .expect("gone well inside the child's own thirty seconds")
        .expect("wait for the child");
    assert!(!status.success(), "{status:?}");
}

/// A child the door started reads the kernel's ceiling, so an OOM kill in its cgroup or on
/// the host takes it ahead of Meka whatever Meka's own score is.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_child_runs_at_the_highest_oom_score() {
    let mut command = sleeping_command();
    let mut tree = spawn_tree(&mut command).expect("spawn sleep");
    let id = tree.id().expect("a running child");
    let score =
        std::fs::read_to_string(format!("/proc/{id}/oom_score_adj")).expect("read the score");
    tree.kill().await;
    assert_eq!(score.trim(), "1000");
}

/// The door's own child-side step runs once the score is raised: the step here fails the
/// spawn unless it reads the ceiling, so a placement registered after it would fail this
/// spawn the way a Landlock domain would fail the placement.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_door_s_own_step_in_the_child_runs_after_the_score_is_raised() {
    let mut command = tokio::process::Command::new("true");
    // SAFETY: the closure reads one proc file through raw syscalls and allocates nothing.
    let spawned = unsafe {
        spawn_with_pre_exec(&mut command, || {
            let descriptor = libc::open(
                c"/proc/self/oom_score_adj".as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            );
            if descriptor < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut read = [0u8; 8];
            let count = libc::read(descriptor, read.as_mut_ptr().cast(), read.len());
            libc::close(descriptor);
            if count >= 4 && &read[..4] == b"1000" {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(libc::EPERM))
            }
        })
    };
    let mut child = spawned.expect("the step read the raised score");
    child.wait().await.expect("wait for the child");
}

/// A child the door started runs in a job that ends with the handle and whose committed
/// memory stops at the machine's.
#[cfg(windows)]
#[tokio::test]
async fn a_child_runs_in_a_job_that_ends_with_it_and_stops_at_the_machine_s_memory() {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::System::JobObjects::{
        IsProcessInJob, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        QueryInformationJobObject,
    };

    let mut command = sleeping_command();
    let mut child = spawn(&mut command).expect("spawn the child");
    let job = child.job.as_ref().expect("a job");
    let handle = child.raw_handle().expect("a running child");

    let mut inside = 0;
    // SAFETY: both handles are open; `inside` receives the answer.
    assert_ne!(
        unsafe { IsProcessInJob(handle, job.as_raw_handle(), &mut inside) },
        0
    );
    assert_ne!(inside, 0, "the child is in the job");

    // SAFETY: an all-zero block is a valid one to fill.
    let mut information: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `information` is a complete, correctly sized block that outlives the call.
    assert_ne!(
        unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw mut information).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        },
        0
    );
    let flags = information.BasicLimitInformation.LimitFlags;
    assert_ne!(flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0);
    assert_ne!(flags & JOB_OBJECT_LIMIT_JOB_MEMORY, 0);
    assert_eq!(
        information.JobMemoryLimit,
        physical_memory_bytes().expect("the machine's memory")
    );
    child.kill().await.expect("kill the child");
}

/// A child another crate spawned is capped through its id alone, in a job that is not tied
/// to the handle.
#[cfg(windows)]
#[tokio::test]
async fn a_child_another_crate_spawned_is_capped_by_its_id() {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::System::JobObjects::{
        IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, QueryInformationJobObject,
    };

    let mut command = sleeping_command();
    let mut child = command.spawn().expect("spawn the child");
    let job = cap_by_process_id(child.id().expect("a running child")).expect("a job");
    let handle = child.raw_handle().expect("a running child");

    let mut inside = 0;
    // SAFETY: both handles are open; `inside` receives the answer.
    assert_ne!(
        unsafe { IsProcessInJob(handle, job.as_raw_handle(), &mut inside) },
        0
    );
    assert_ne!(inside, 0, "the child is in the job");

    // SAFETY: an all-zero block is a valid one to fill.
    let mut information: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `information` is a complete, correctly sized block that outlives the call.
    assert_ne!(
        unsafe {
            QueryInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw mut information).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        },
        0
    );
    assert_eq!(
        information.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        0,
        "a job this door does not hold must not end with its handle"
    );
    drop(job);
    assert!(
        child.try_wait().expect("poll the child").is_none(),
        "the child outlives the dropped handle"
    );
    child.kill().await.expect("kill the child");
}

/// A sink that hands every chunk it receives to a channel, so a test can wait for a drain to
/// have read something.
struct ChannelSink(tokio::sync::mpsc::UnboundedSender<Vec<u8>>);

#[async_trait]
impl Sink for ChannelSink {
    async fn receive(&self, _stream: Stream, chunk: &[u8]) {
        self.0.send(chunk.to_vec()).expect("the test still listens");
    }
}

/// A drain over `reader` keeping what `keep` says, with nothing telling it to stop; also
/// whether it reported its bound.
async fn drain_for_test<R>(reader: R, keep: Keep) -> (Captured, bool)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let bound = CancellationToken::new();
    let captured = drain(
        Some(reader),
        Stream::Stdout,
        keep,
        None,
        CancellationToken::new(),
        bound.clone(),
    )
    .await;
    (captured, bound.is_cancelled())
}

/// A drain stops reading once the budget is spent, keeps every byte it read including the
/// chunk that crossed the line, and raises the signal the run kills the command on. Nothing
/// is elided: what the caller gets is a prefix of what the command printed.
#[tokio::test]
async fn a_drain_stops_at_the_output_bound_and_keeps_what_it_read() {
    let bound = 100 * crate::text::KIB;
    let mut source = Vec::with_capacity(3 * bound);
    source.extend_from_slice(b"FIRST-LINE\n");
    source.resize(3 * bound, b'x');
    let budget = Arc::new(OutputBudget::new(bound));

    let (collected, reported) = drain_for_test(
        std::io::Cursor::new(source.clone()),
        Keep::Budgeted(Arc::clone(&budget)),
    )
    .await;

    assert!(
        budget.is_exhausted() && reported,
        "spending the budget must raise the signal"
    );
    let collected = collected.bytes;
    assert!(
        collected.len() >= bound && collected.len() < source.len(),
        "the drain stops at the bound, not before and not at EOF: {} bytes",
        collected.len()
    );
    assert_eq!(
        collected.as_slice(),
        &source[..collected.len()],
        "what was kept is a prefix of the stream"
    );
}

/// Both of a command's drains draw on one budget, so output split across stdout and stderr is
/// bounded as a whole rather than at twice the bound.
#[tokio::test]
async fn two_drains_share_one_budget() {
    let bound = 100 * crate::text::KIB;
    let budget = Arc::new(OutputBudget::new(bound));
    // Each stream alone fits; together they do not.
    let each = vec![b'y'; bound * 3 / 4];

    let ((stdout, _), (stderr, _)) = tokio::join!(
        drain_for_test(
            std::io::Cursor::new(each.clone()),
            Keep::Budgeted(Arc::clone(&budget))
        ),
        drain_for_test(
            std::io::Cursor::new(each.clone()),
            Keep::Budgeted(Arc::clone(&budget))
        ),
    );

    assert!(budget.is_exhausted(), "the pair spent the budget");
    let printed = stdout.bytes.len() + stderr.bytes.len();
    assert!(
        printed < 2 * each.len(),
        "one of the drains stopped short: {printed}"
    );
    assert!(
        printed >= bound,
        "and not before the bound was reached: {printed}"
    );
}

/// A drain told to stop returns what it has read so far rather than waiting for a pipe that
/// something else is holding open; that is what makes a grandchild cost only its later output.
#[tokio::test]
async fn a_drain_told_to_stop_returns_what_it_has() {
    use tokio::io::AsyncWriteExt;
    let (mut writer, reader) = tokio::io::duplex(4096);
    let stop = CancellationToken::new();
    let (sink, mut received) = tokio::sync::mpsc::unbounded_channel();
    let draining = tokio::spawn(drain(
        Some(reader),
        Stream::Stdout,
        Keep::Budgeted(Arc::new(OutputBudget::new(usize::MAX))),
        Some(Arc::new(ChannelSink(sink))),
        stop.clone(),
        CancellationToken::new(),
    ));

    writer.write_all(b"partial output\n").await.expect("write");
    writer.flush().await.expect("flush");
    // The writer stays open, so EOF never comes; only the signal ends the drain. Sent once the
    // sink shows the drain has taken the bytes, so the test never races the read.
    assert_eq!(
        received
            .recv()
            .await
            .expect("the drain reads what was written"),
        b"partial output\n"
    );
    stop.cancel();

    let collected = tokio::time::timeout(Duration::from_secs(2), draining)
        .await
        .expect("the drain returns promptly once told to stop")
        .expect("the drain task completes");
    assert_eq!(collected.bytes, b"partial output\n");
    drop(writer);
}

/// A stop is answered at once, with what was read: the run does not wait out its drain timeout
/// for a pipe that something outside the tree still holds.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_stop_does_not_wait_on_a_pipe_held_outside_the_tree() {
    let dir = tempfile::tempdir().expect("tempdir");
    let escaped = dir.path().join("escaped");
    // `setsid` takes its shell out of the tree, so the kill leaves it holding the pipes; it
    // says so once it is out, which is what the stop waits for.
    let mut command = tokio::process::Command::new("sh");
    command
        .arg("-c")
        .arg(format!(
            "setsid sh -c 'echo $$ > \"{}\"; echo escaped; exec sleep 30' & exec sleep 30",
            escaped.display()
        ))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let tree = spawn_tree(&mut command).expect("the command starts");
    let (sink, mut received) = tokio::sync::mpsc::unbounded_channel();
    let capture = Capture {
        stdout: Keep::Tail(crate::text::KIB),
        stderr: Keep::Tail(crate::text::KIB),
        sink: Some(Arc::new(ChannelSink(sink))),
    };
    let stop = CancellationToken::new();
    let running = tokio::spawn({
        let stop = stop.clone();
        async move {
            let stop = Stop::Graceful(&stop);
            run(tree, capture, None, Some(stop), Duration::from_secs(3600)).await
        }
    });
    assert_eq!(
        received.recv().await.expect("the command prints"),
        b"escaped\n"
    );
    stop.cancel();

    let finished = tokio::time::timeout(Duration::from_secs(10), running).await;
    // The escaped `sleep` is ended here, by the pid the command wrote, rather than left for
    // its 30 seconds.
    let pid: libc::pid_t = std::fs::read_to_string(&escaped)
        .expect("the command wrote the pid")
        .trim()
        .parse()
        .expect("a pid");
    // SAFETY: `kill(2)` has no preconditions.
    unsafe { libc::kill(pid, libc::SIGKILL) };

    let finished = finished
        .expect("a stop does not wait for the pipe to close")
        .expect("the run completes")
        .expect("the command ran");
    assert!(
        matches!(finished.ended, Ended::Stopped),
        "{:?}",
        finished.ended
    );
    assert_eq!(finished.drained.stdout.bytes, b"escaped\n");
}

/// A stop that kills at once sends no `SIGTERM` first: the command gets no moment to clean
/// up, and the run does not wait one out.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_at_once_gives_the_tree_no_grace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let termed = dir.path().join("termed");
    // The trap is set before the command says it is ready, so a `SIGTERM` after that would
    // leave the file behind.
    let mut command = tokio::process::Command::new("sh");
    command
        .arg("-c")
        .arg(format!(
            "trap 'echo termed > \"{}\"; exit 0' TERM; echo ready; sleep 30 & wait",
            termed.display()
        ))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let tree = spawn_tree(&mut command).expect("the command starts");
    let (sink, mut received) = tokio::sync::mpsc::unbounded_channel();
    let capture = Capture {
        stdout: Keep::Tail(crate::text::KIB),
        stderr: Keep::Tail(crate::text::KIB),
        sink: Some(Arc::new(ChannelSink(sink))),
    };
    let stop = CancellationToken::new();
    let running = tokio::spawn({
        let stop = stop.clone();
        async move {
            let stop = Stop::AtOnce(&stop);
            run(tree, capture, None, Some(stop), Duration::from_secs(10)).await
        }
    });
    assert_eq!(
        received.recv().await.expect("the command prints"),
        b"ready\n"
    );
    stop.cancel();

    let finished = running
        .await
        .expect("the run completes")
        .expect("the command ran");
    assert!(
        matches!(finished.ended, Ended::Stopped),
        "{:?}",
        finished.ended
    );
    assert!(
        !termed.exists(),
        "the command was killed outright, with no signal it could answer"
    );
}

/// A command that prints without end cannot grow its reader's memory with it: a tail keeps
/// the stream's last bytes and counts what it let go.
#[tokio::test]
async fn a_tail_keeps_the_last_bytes_and_counts_the_rest() {
    let limit = 64 * crate::text::KIB;
    let (mut writer, reader) = tokio::io::duplex(64 * 1024);
    let writing = tokio::spawn(async move {
        use tokio::io::AsyncWriteExt as _;
        for byte in *b"abc" {
            writer.write_all(&vec![byte; limit]).await.expect("write");
        }
    });
    let (kept, _) = drain_for_test(reader, Keep::Tail(limit)).await;
    writing.await.expect("the writer");
    assert_eq!(kept.bytes.len(), limit);
    assert_eq!(kept.dropped, 2 * limit as u64);
    assert!(kept.bytes.iter().all(|&byte| byte == b'c'));
}
